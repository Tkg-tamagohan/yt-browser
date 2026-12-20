use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};

use crate::clock::AudioClock;
use crate::error::YtbError;
use crate::model::{
    AudioSpec, AudioTrack, OutputSampleFormat, PlaybackControl, StreamFailure, StreamingPcmBuffer,
};

type StreamWakeNotify = Arc<dyn Fn() + Send + Sync>;

/// 一時停止・EOF・デタッチ通知後に `stream.pause()` を遅延させる無音ドレイン猶予。
/// 67ms 程度の連続動画切替ではストリームを止めずに温存しつつ、EOF 末尾 10〜20ms の
/// 音切れと WASAPI バッファ内旧音声残留を同時に防ぐ。
const CPAL_SILENCE_DRAIN_GRACE: Duration = Duration::from_millis(80);
/// コールバック周期が長い環境でも確実に `stream.pause()` へ移行するための猶予上限。
const CPAL_SILENCE_DRAIN_MAX_GRACE: Duration = Duration::from_millis(100);
/// 無音出力完了確認に必要な連続完全無音コールバック回数（3〜5 回）。
const CPAL_SILENCE_DRAIN_CALLBACKS: u32 = 4;
/// ポーズ／デタッチ遷移先頭 1 コールバックに適用する線形フェードアウト時間（2〜5ms）。
const CPAL_PAUSE_FADEOUT_MS: usize = 3;

/// 倍速リサンプル用 scratch の事前確保フレーム数。
const SPEED_SCRATCH_PREALLOC_FRAMES: usize = 4096;

/// 再生制御状態のロックレス共有コンテナ（6 フィールド Atomic 群）。
/// 音声 RT コールバックからの読み取りと IPC 制御からの更新を Mutex なしで行う。
struct AtomicPlaybackControl {
    paused: AtomicBool,
    volume_bits: AtomicU64,
    muted: AtomicBool,
    stop: AtomicBool,
    speed_bits: AtomicU64,
    output_epoch: AtomicU64,
}

impl AtomicPlaybackControl {
    fn new(control: PlaybackControl) -> Self {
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
    fn snapshot(&self) -> PlaybackControl {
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
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    #[inline]
    fn set_volume(&self, volume: f64) {
        self.volume_bits.store(volume.to_bits(), Ordering::Release);
    }

    #[inline]
    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    #[inline]
    fn set_speed(&self, speed: f64) {
        self.speed_bits.store(speed.to_bits(), Ordering::Release);
    }

    #[inline]
    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    #[inline]
    fn bump_output_epoch(&self) -> u64 {
        self.output_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    #[inline]
    fn output_epoch(&self) -> u64 {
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
    fn read_pos(&self) -> usize {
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
    fn extend_from_stream(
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
    stream: Option<Arc<StreamingPcmBuffer>>,
    pub clock: AudioClock,
    control: AtomicPlaybackControl,
    ready: AtomicBool,
    eof_notified: AtomicBool,
    seek_epoch: AtomicU64,
    seek_in_progress: AtomicBool,
    speed_state: Mutex<SpeedResampleState>,
    /// `speed_state.scratch` に未消費フレームが残っているかをロックレス参照する同期フラグ。
    scratch_non_empty: AtomicBool,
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
    fn new(channels: usize) -> Self {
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

    fn set_state_notify(&self, notify: Option<StreamWakeNotify>) {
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

/// 音声出力バックエンドの共通境界。
pub trait AudioSink: Send + Sync {
    fn spec(&self) -> AudioSpec;
    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError>;

    /// 出力先名がこのシンクで解釈できるかを返す。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto"
    }

    /// 実行時の出力先指定でストリームを開始する。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        if device_name == "auto" {
            self.start(playback, on_eof)
        } else {
            Err(YtbError::InvalidInput(format!(
                "この音声シンクでは出力デバイスを選択できません: {device_name}"
            )))
        }
    }

    /// 連続遷移向けに温存している未バインドの出力ストリームがあれば解放する。
    /// 無メディア停止（`fail_load` / `quit` / 破棄）でデバイスを拘束し続けないために呼ぶ。
    fn release_idle_stream(&self) {}
}

/// 音声出力シンクの再生ハンドル。
/// 温存可能なバックエンドでは `detach_for_transition()` でストリームを破棄せずに無音化し、
/// 通常の停止・終了時は `stop_and_join()` と `AudioSink::release_idle_stream()` で確実に解放する。
pub struct AudioSinkHandle {
    join: Option<JoinHandle<()>>,
    detach: Option<Box<dyn FnOnce() + Send>>,
}

impl AudioSinkHandle {
    /// 連続遷移（`loadfile` / `load-manifest` 差し替え）向けにバインディングだけを解除する。
    /// 温存ストリームを持たないシンクでは何もしない（後続の `stop_and_join()` で回収される）。
    pub fn detach_for_transition(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
    }

    pub fn stop_and_join(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for AudioSinkHandle {
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
    }
}

/// 実デバイスを使わず、時間経過で音声消費を進めるヘッドレス検証用シンク。
pub struct NullAudioSink {
    spec: AudioSpec,
}

impl NullAudioSink {
    pub fn new() -> Self {
        Self {
            spec: AudioSpec::null_default(),
        }
    }
}

impl Default for NullAudioSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSink for NullAudioSink {
    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        let output_epoch = playback.output_epoch();
        let join = thread::spawn(move || run_null_sink(playback, output_epoch, on_eof));
        Ok(AudioSinkHandle {
            join: Some(join),
            detach: None,
        })
    }

    fn supports_output_device(&self, _device_name: &str) -> bool {
        true
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        _device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        // NullAudioSink はヘッドレス検証用の仮想デバイスなので、任意の名前を受理して
        // ストリーム再構築と AudioClock 連続性の検証に使えるようにする。
        self.start(playback, on_eof)
    }
}

fn run_null_sink(
    playback: Arc<PlaybackShared>,
    output_epoch: u64,
    on_eof: Box<dyn Fn(u64) + Send>,
) {
    let mut last = Instant::now();
    let mut fractional_frames = 0.0;
    loop {
        thread::sleep(Duration::from_millis(5));
        let control = playback.control();
        if control.stop || control.output_epoch != output_epoch {
            return;
        }
        if !playback.is_ready() {
            continue;
        }
        let elapsed = last.elapsed();
        if elapsed < Duration::from_millis(5) {
            continue;
        }
        last = Instant::now();
        if control.paused || playback.is_seeking() {
            continue;
        }
        fractional_frames += elapsed.as_secs_f64()
            * f64::from(playback.track.spec.sample_rate)
            * control.speed.max(0.0);
        let frames = fractional_frames.floor() as u64;
        fractional_frames -= frames as f64;
        if frames == 0 {
            continue;
        }
        if let Some(stream) = playback.streaming_buffer() {
            let requested = usize::try_from(frames).unwrap_or(usize::MAX);
            let consumed = stream.discard_frames(requested as u64);
            playback.clock.advance(consumed);
        } else {
            playback
                .clock
                .advance_up_to(frames, playback.total_frames());
        }
        if playback.is_eof() {
            if let Some(epoch) = playback.claim_eof_notification() {
                on_eof(epoch);
            }
        }
    }
}

type SharedEofCallback = Arc<Mutex<Box<dyn Fn(u64) + Send>>>;

/// 温存中の CPAL 出力ストリームへ差し替え可能に接続される再生バインディング。
struct ActiveAudioBinding {
    binding_id: u64,
    playback: Arc<PlaybackShared>,
    output_epoch: u64,
    on_eof: SharedEofCallback,
}

fn notify_cpal_wake(wake: &(Mutex<bool>, Condvar)) {
    let mut signaled = crate::sync::lock_or_recover(&wake.0);
    *signaled = true;
    drop(signaled);
    wake.1.notify_all();
}

fn make_wake_notifier(wake: &Arc<(Mutex<bool>, Condvar)>) -> StreamWakeNotify {
    let wake = Arc::clone(wake);
    Arc::new(move || notify_cpal_wake(&wake))
}

/// RT コールバックから `run_cpal_sink` 制御スレッドへ EOF 通知を受け渡すスロット。
/// RT 側ではヒープ確保・追加ロック取得を行わず、`binding.try_lock()` 保持下で Atomic 更新と
/// wake 通知のみで完結させる。`post` / `clear` / `take` はすべて `binding` ロック保持下で
/// 排他し、`(eof_binding_id, eof_epoch)` の torn read を構造的に防止する。
struct PendingEofSlot {
    eof_pending: AtomicBool,
    eof_epoch: AtomicU64,
    eof_binding_id: AtomicU64,
}

impl PendingEofSlot {
    fn new() -> Self {
        Self {
            eof_pending: AtomicBool::new(false),
            eof_epoch: AtomicU64::new(0),
            eof_binding_id: AtomicU64::new(0),
        }
    }

    fn post(&self, binding_id: u64, epoch: u64) {
        self.eof_binding_id.store(binding_id, Ordering::Relaxed);
        self.eof_epoch.store(epoch, Ordering::Release);
        self.eof_pending.store(true, Ordering::Release);
    }

    fn clear(&self) {
        self.eof_pending.store(false, Ordering::Release);
    }

    fn is_pending(&self) -> bool {
        self.eof_pending.load(Ordering::Acquire)
    }

    fn take(&self) -> Option<(u64, u64)> {
        if !self.eof_pending.swap(false, Ordering::AcqRel) {
            return None;
        }
        let epoch = self.eof_epoch.load(Ordering::Acquire);
        let binding_id = self.eof_binding_id.load(Ordering::Acquire);
        Some((binding_id, epoch))
    }
}

/// 同一デバイス・同一 `AudioSpec` の連続遷移で再利用する CPAL 出力スロット。
struct PersistentCpalSlot {
    device_name: String,
    spec: AudioSpec,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stop_stream: Arc<AtomicBool>,
    stream_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl PersistentCpalSlot {
    fn is_reusable_for(&self, device_name: &str, spec: AudioSpec) -> bool {
        self.device_name == device_name
            && self.spec == spec
            && !self.stop_stream.load(Ordering::Acquire)
            && !self.stream_failed.load(Ordering::Acquire)
    }

    fn bind(
        &self,
        binding_id: u64,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> AudioSinkHandle {
        let output_epoch = playback.output_epoch();
        playback.set_state_notify(Some(make_wake_notifier(&self.wake)));
        self.silent_callbacks.store(0, Ordering::Release);
        {
            let mut guard = crate::sync::lock_or_recover(&self.binding);
            self.pending_eof.clear();
            if let Some(previous) = guard.replace(ActiveAudioBinding {
                binding_id,
                playback,
                output_epoch,
                on_eof: Arc::new(Mutex::new(on_eof)),
            }) {
                previous.playback.set_state_notify(None);
            }
        }
        notify_cpal_wake(&self.wake);
        let binding = Arc::clone(&self.binding);
        let detach_pending_eof = Arc::clone(&self.pending_eof);
        let detach_wake = Arc::clone(&self.wake);
        AudioSinkHandle {
            join: None,
            detach: Some(Box::new(move || {
                let detached = {
                    let mut guard = crate::sync::lock_or_recover(&binding);
                    if guard.as_ref().is_some_and(|b| b.binding_id == binding_id) {
                        detach_pending_eof.clear();
                        if let Some(prev) = guard.take() {
                            prev.playback.set_state_notify(None);
                        }
                        true
                    } else {
                        false
                    }
                };
                if detached {
                    notify_cpal_wake(&detach_wake);
                }
            })),
        }
    }

    fn is_idle(&self) -> bool {
        crate::sync::lock_or_recover(&self.binding).is_none()
    }

    fn shutdown(&mut self) {
        {
            let mut guard = crate::sync::lock_or_recover(&self.binding);
            self.pending_eof.clear();
            if let Some(prev) = guard.take() {
                prev.playback.set_state_notify(None);
            }
        }
        self.stop_stream.store(true, Ordering::Release);
        notify_cpal_wake(&self.wake);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for PersistentCpalSlot {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// cpal の既定出力デバイスを使うシンク。
/// 同一出力デバイスかつ同一 `AudioSpec` の連続遷移では `cpal::Stream` を温存し、
/// コールバック参照先のみを差し替えることで WASAPI 再初期化遅延を抑える。
pub struct CpalAudioSink {
    spec: AudioSpec,
    active_slot: Mutex<Option<PersistentCpalSlot>>,
    next_binding_id: AtomicU64,
}

fn supported_output_sample_format(format: SampleFormat) -> Option<OutputSampleFormat> {
    match format {
        SampleFormat::F32 => Some(OutputSampleFormat::F32),
        SampleFormat::I16 => Some(OutputSampleFormat::I16),
        SampleFormat::U16 => Some(OutputSampleFormat::U16),
        SampleFormat::I32 => Some(OutputSampleFormat::I32),
        _ => None,
    }
}

fn output_config_for_device(
    device: &cpal::Device,
) -> Result<(AudioSpec, OutputSampleFormat), YtbError> {
    let default = device.default_output_config().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力形式を取得できません: {error}"))
    })?;
    if let Some(sample_format) = supported_output_sample_format(default.sample_format()) {
        return Ok((
            AudioSpec {
                sample_rate: default.sample_rate(),
                channels: default.channels(),
            },
            sample_format,
        ));
    }
    let configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|error| {
            YtbError::InvalidInput(format!("対応音声出力形式を列挙できません: {error}"))
        })?
        .filter_map(|range| {
            supported_output_sample_format(range.sample_format()).map(|fmt| (range, fmt))
        })
        .collect();
    // 48 kHz / 2ch に互換な構成を優先し、高レート DAC での 192〜384 kHz 強制アップサンプルを回避する。
    let preferred_rate = 48_000_u32;
    configs
        .iter()
        .find(|(range, _)| {
            range.channels() == 2
                && range.min_sample_rate() <= preferred_rate
                && preferred_rate <= range.max_sample_rate()
        })
        .or_else(|| configs.iter().find(|(range, _)| range.channels() == 2))
        .or_else(|| configs.first())
        .map(|(range, sample_format)| {
            let clamped = preferred_rate.clamp(range.min_sample_rate(), range.max_sample_rate());
            let config = range.with_sample_rate(clamped);
            (
                AudioSpec {
                    sample_rate: config.sample_rate(),
                    channels: config.channels(),
                },
                *sample_format,
            )
        })
        .ok_or_else(|| {
            YtbError::InvalidInput("対応している音声出力 sample format がありません".to_string())
        })
}

impl CpalAudioSink {
    pub fn new() -> Result<Self, YtbError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
        })?;
        let (spec, _) = output_config_for_device(&device)?;
        Ok(Self {
            spec,
            active_slot: Mutex::new(None),
            next_binding_id: AtomicU64::new(1),
        })
    }
}

impl Drop for CpalAudioSink {
    fn drop(&mut self) {
        let mut slot = crate::sync::lock_or_recover(&self.active_slot);
        if let Some(mut active) = slot.take() {
            active.shutdown();
        }
    }
}

impl AudioSink for CpalAudioSink {
    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.start_on_device(playback, "auto", on_eof)
    }

    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto" || find_output_device(device_name).is_ok()
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        let binding_id = self.next_binding_id.fetch_add(1, Ordering::Relaxed);
        let mut active_guard = crate::sync::lock_or_recover(&self.active_slot);
        if let Some(slot) = active_guard.as_ref() {
            if slot.is_reusable_for(device_name, playback.track.spec) {
                return Ok(slot.bind(binding_id, playback, on_eof));
            }
        }
        if let Some(mut previous) = active_guard.take() {
            previous.shutdown();
        }
        let device = if device_name == "auto" {
            cpal::default_host()
                .default_output_device()
                .ok_or_else(|| {
                    YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
                })?
        } else {
            find_output_device(device_name)?
        };
        let (spec, sample_format) = output_config_for_device(&device)?;
        let (slot, handle) = start_persistent_cpal_output(
            device_name.to_string(),
            device,
            spec,
            sample_format,
            binding_id,
            playback,
            on_eof,
        )?;
        *active_guard = Some(slot);
        Ok(handle)
    }

    fn release_idle_stream(&self) {
        let mut active_guard = crate::sync::lock_or_recover(&self.active_slot);
        if active_guard
            .as_ref()
            .is_some_and(PersistentCpalSlot::is_idle)
        {
            if let Some(mut slot) = active_guard.take() {
                slot.shutdown();
            }
        }
    }
}

#[cfg(any(windows, test))]
fn strip_wasapi_endpoint_prefix(endpoint_id: &str) -> &str {
    endpoint_id
        .strip_prefix("{0.0.0.00000000}.")
        .unwrap_or(endpoint_id)
}

#[cfg(test)]
fn wasapi_mpv_device_name(endpoint_id: &str) -> String {
    format!("wasapi/{}", strip_wasapi_endpoint_prefix(endpoint_id))
}

fn sanitize_audio_device_text(value: &str) -> String {
    value
        .replace('\'', "_")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

fn device_identity_parts(device: &cpal::Device) -> Option<(String, String)> {
    let id = device.id().ok()?;
    let raw = id.id();
    #[cfg(windows)]
    let raw = if id.host() == cpal::HostId::Wasapi {
        strip_wasapi_endpoint_prefix(raw)
    } else {
        raw
    };
    if raw.is_empty() {
        None
    } else {
        Some((id.host().to_string(), raw.to_string()))
    }
}

fn backend_device_name(host: &str, raw: &str) -> String {
    sanitize_audio_device_text(&format!("{host}/{raw}"))
}

/// mpv の `audio-device` 値に合わせた一意なデバイス名。
/// WASAPI では `wasapi/{guid}`、ALSA 等では `<host>/<device-id>` を使う。
fn output_device_name(device: &cpal::Device) -> String {
    if let Some((host, raw)) = device_identity_parts(device) {
        return backend_device_name(&host, &raw);
    }
    sanitize_audio_device_text(&device.to_string())
}

fn output_device_matches(device: &cpal::Device, device_name: &str) -> bool {
    let canonical = output_device_name(device);
    if device_name == canonical
        || device_name == device.to_string()
        || device_name == sanitize_audio_device_text(&device.to_string())
    {
        return true;
    }
    if let Some((host, raw)) = device_identity_parts(device) {
        let prefixed = format!("{host}/{raw}");
        if device_name.eq_ignore_ascii_case(&prefixed) || device_name.eq_ignore_ascii_case(&raw) {
            return true;
        }
        if let Some((requested_host, requested_raw)) = device_name.split_once('/') {
            return requested_host.eq_ignore_ascii_case(&host)
                && requested_raw.eq_ignore_ascii_case(&raw);
        }
    }
    false
}

fn output_device_description(device: &cpal::Device) -> String {
    let description = device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| device.to_string());
    sanitize_audio_device_text(&description)
}

fn find_output_device(device_name: &str) -> Result<cpal::Device, YtbError> {
    let host = cpal::default_host();
    let mut devices = host.output_devices().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力デバイスを列挙できません: {error}"))
    })?;
    devices
        .find(|device| output_device_matches(device, device_name))
        .ok_or_else(|| {
            YtbError::InvalidInput(format!("音声出力デバイスが見つかりません: {device_name}"))
        })
}

fn start_persistent_cpal_output(
    device_name: String,
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding_id: u64,
    playback: Arc<PlaybackShared>,
    on_eof: Box<dyn Fn(u64) + Send>,
) -> Result<(PersistentCpalSlot, AudioSinkHandle), YtbError> {
    let output_epoch = playback.output_epoch();
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stream_failed = Arc::new(AtomicBool::new(false));
    let silent_callbacks = Arc::new(AtomicU32::new(0));
    let pending_eof = Arc::new(PendingEofSlot::new());
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    playback.set_state_notify(Some(make_wake_notifier(&wake)));
    let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
        binding_id,
        playback,
        output_epoch,
        on_eof: Arc::new(Mutex::new(on_eof)),
    })));
    let (startup_tx, startup_rx) = sync_channel(1);
    let join = thread::spawn({
        let device_name = device_name.clone();
        let binding = Arc::clone(&binding);
        let stop_stream = Arc::clone(&stop_stream);
        let stream_failed = Arc::clone(&stream_failed);
        let silent_callbacks = Arc::clone(&silent_callbacks);
        let pending_eof = Arc::clone(&pending_eof);
        let wake = Arc::clone(&wake);
        move || {
            run_cpal_sink(
                device_name,
                device,
                spec,
                sample_format,
                binding,
                stop_stream,
                stream_failed,
                silent_callbacks,
                pending_eof,
                wake,
                startup_tx,
            );
        }
    });
    match startup_rx.recv() {
        Ok(Ok(())) => {
            let detach_binding = Arc::clone(&binding);
            let detach_pending_eof = Arc::clone(&pending_eof);
            let detach_wake = Arc::clone(&wake);
            let handle = AudioSinkHandle {
                join: None,
                detach: Some(Box::new(move || {
                    let detached = {
                        let mut guard = crate::sync::lock_or_recover(&detach_binding);
                        if guard.as_ref().is_some_and(|b| b.binding_id == binding_id) {
                            detach_pending_eof.clear();
                            if let Some(prev) = guard.take() {
                                prev.playback.set_state_notify(None);
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if detached {
                        notify_cpal_wake(&detach_wake);
                    }
                })),
            };
            let slot = PersistentCpalSlot {
                device_name,
                spec,
                binding,
                stop_stream,
                stream_failed,
                silent_callbacks,
                pending_eof,
                wake,
                join: Some(join),
            };
            Ok((slot, handle))
        }
        Ok(Err(error)) => {
            if let Some(prev) = crate::sync::lock_or_recover(&binding).take() {
                prev.playback.set_state_notify(None);
            }
            let _ = join.join();
            Err(error)
        }
        Err(_) => {
            if let Some(prev) = crate::sync::lock_or_recover(&binding).take() {
                prev.playback.set_state_notify(None);
            }
            let _ = join.join();
            Err(YtbError::InvalidInput(
                "音声出力スレッドが開始前に終了しました".to_string(),
            ))
        }
    }
}

fn should_stream_be_inactive(binding: &Mutex<Option<ActiveAudioBinding>>) -> bool {
    let guard = crate::sync::lock_or_recover(binding);
    let Some(active) = guard.as_ref() else {
        return true;
    };
    let control = active.playback.control();
    control.stop
        || control.output_epoch != active.output_epoch
        || control.paused
        || active.playback.is_eof()
}

#[allow(clippy::too_many_arguments)]
fn build_cpal_stream_for_format(
    device: &cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
) -> Result<cpal::Stream, YtbError> {
    let config = cpal::StreamConfig {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    match sample_format {
        OutputSampleFormat::F32 => build_cpal_stream::<f32>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::I16 => build_cpal_stream::<i16>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::U16 => build_cpal_stream::<u16>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::I32 => build_cpal_stream::<i32>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_cpal_stream_with_auto_fallback(
    device_name: &str,
    binding: &Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: &Arc<AtomicBool>,
    callback_failed: &Arc<AtomicBool>,
    silent_callbacks: &Arc<AtomicU32>,
    pending_eof: &Arc<PendingEofSlot>,
    wake: &Arc<(Mutex<bool>, Condvar)>,
) -> Result<cpal::Stream, YtbError> {
    let mut candidates: Vec<(&str, cpal::Device)> = Vec::new();
    if device_name != "auto" {
        if let Ok(device) = find_output_device(device_name) {
            candidates.push((device_name, device));
        }
    }
    if let Some(default_device) = cpal::default_host().default_output_device() {
        candidates.push(("auto", default_device));
    }
    let mut last_error = None;
    for (candidate_name, device) in candidates {
        match output_config_for_device(&device).and_then(|(spec, sample_format)| {
            let stream = build_cpal_stream_for_format(
                &device,
                spec,
                sample_format,
                Arc::clone(binding),
                Arc::clone(stream_failed),
                Arc::clone(callback_failed),
                Arc::clone(silent_callbacks),
                Arc::clone(pending_eof),
                Arc::clone(wake),
            )?;
            stream.play().map_err(|error| {
                YtbError::InvalidInput(format!("音声出力を再開できません: {error}"))
            })?;
            Ok(stream)
        }) {
            Ok(stream) => {
                if candidate_name != device_name {
                    tracing::warn!(
                        %device_name,
                        "再開時の stream.play() 失敗後に auto 既定音声出力へ退避して再構築しました"
                    );
                }
                return Ok(stream);
            }
            Err(error) => {
                last_error = Some(error);
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())))
}

trait CpalStreamControl {
    fn pause_stream(&mut self) -> Result<(), String>;
    fn play_stream(&mut self) -> Result<(), String>;
    fn rebuild_after_play_failure(&mut self) -> Result<(), String>;
}

struct LiveCpalStreamControl {
    device_name: String,
    stream: Option<cpal::Stream>,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl CpalStreamControl for LiveCpalStreamControl {
    fn pause_stream(&mut self) -> Result<(), String> {
        let Some(stream) = self.stream.as_ref() else {
            return Err("stream already dropped".to_string());
        };
        stream.pause().map_err(|error| error.to_string())
    }

    fn play_stream(&mut self) -> Result<(), String> {
        let Some(stream) = self.stream.as_ref() else {
            return Err("stream already dropped".to_string());
        };
        stream.play().map_err(|error| error.to_string())
    }

    fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
        // 旧ストリームを必ず解放してから再構築（必要なら auto 退避）を試みる。
        self.stream.take();
        self.callback_failed.store(false, Ordering::Release);
        let rebuilt = rebuild_cpal_stream_with_auto_fallback(
            &self.device_name,
            &self.binding,
            &self.stream_failed,
            &self.callback_failed,
            &self.silent_callbacks,
            &self.pending_eof,
            &self.wake,
        )
        .map_err(|error| error.to_string())?;
        self.stream = Some(rebuilt);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cpal_control_loop(
    controller: &mut impl CpalStreamControl,
    binding: &Mutex<Option<ActiveAudioBinding>>,
    stop_stream: &AtomicBool,
    stream_failed: &AtomicBool,
    callback_failed: &AtomicBool,
    silent_callbacks: &AtomicU32,
    pending_eof: &PendingEofSlot,
    wake: &(Mutex<bool>, Condvar),
    drain_grace: Duration,
    drain_max_grace: Duration,
    drain_callbacks: u32,
) {
    let mut stream_paused = false;
    let mut inactive_since: Option<Instant> = None;
    let mut last_dispatched_eof: Option<(u64, u64)> = None;
    let (lock, cvar) = wake;

    loop {
        // RT コールバックからオフロードされた EOF 通知を制御スレッド側で実行する。
        // post / clear / take をすべて binding ロック保持下で排他して torn read を防ぎ、
        // binding / wake ロックを解放した状態でコールバックを呼び出す。
        if pending_eof.is_pending() {
            let pending_callback = {
                let guard = crate::sync::lock_or_recover(binding);
                pending_eof.take().and_then(|(pending_binding_id, epoch)| {
                    if last_dispatched_eof == Some((pending_binding_id, epoch)) {
                        return None;
                    }
                    guard
                        .as_ref()
                        .filter(|active| active.binding_id == pending_binding_id)
                        .map(|active| (pending_binding_id, epoch, Arc::clone(&active.on_eof)))
                })
            };
            if let Some((pending_binding_id, epoch, on_eof)) = pending_callback {
                last_dispatched_eof = Some((pending_binding_id, epoch));
                (crate::sync::lock_or_recover(&on_eof))(epoch);
            }
        }
        if stop_stream.load(Ordering::Acquire) || callback_failed.load(Ordering::Acquire) {
            break;
        }
        let inactive = should_stream_be_inactive(binding);
        if inactive {
            if !stream_paused {
                let start = *inactive_since.get_or_insert_with(Instant::now);
                let elapsed = start.elapsed();
                let silent = silent_callbacks.load(Ordering::Acquire);
                let drained = (elapsed >= drain_grace && silent >= drain_callbacks)
                    || elapsed >= drain_max_grace;
                if drained {
                    // wake ロック解放状態で stream.pause() を実行し、エラーコールバックとの相互デッドロックを防ぐ。
                    if let Err(error) = controller.pause_stream() {
                        tracing::warn!(%error, "cpal stream.pause() に失敗したため再構築へ移行");
                        stream_failed.store(true, Ordering::Release);
                        break;
                    }
                    stream_paused = true;
                    inactive_since = None;
                }
            }
        } else {
            inactive_since = None;
            if stream_paused {
                // wake ロック解放状態で stream.play() を実行する。
                if let Err(error) = controller.play_stream() {
                    tracing::warn!(%error, "cpal stream.play() に失敗したため stream_failed を立てて再構築へ移行");
                    stream_failed.store(true, Ordering::Release);
                    if let Err(rebuild_error) = controller.rebuild_after_play_failure() {
                        tracing::warn!(error = %rebuild_error, "cpal ストリーム再構築に失敗");
                        break;
                    }
                }
                stream_paused = false;
                silent_callbacks.store(0, Ordering::Release);
            }
        }

        let mut signaled = crate::sync::lock_or_recover(lock);
        if stop_stream.load(Ordering::Acquire) || callback_failed.load(Ordering::Acquire) {
            break;
        }
        if *signaled || pending_eof.is_pending() {
            *signaled = false;
            continue;
        }
        if let Some(start) = inactive_since {
            let target_grace = if silent_callbacks.load(Ordering::Acquire) >= drain_callbacks {
                drain_grace
            } else {
                drain_max_grace
            };
            if let Some(remaining) = target_grace.checked_sub(start.elapsed()) {
                let (next, _) = crate::sync::wait_timeout_or_recover(cvar, signaled, remaining);
                signaled = next;
                *signaled = false;
            }
        } else {
            signaled = crate::sync::wait_or_recover(cvar, signaled);
            *signaled = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cpal_sink(
    device_name: String,
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stop_stream: Arc<AtomicBool>,
    stream_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    startup_tx: std::sync::mpsc::SyncSender<Result<(), YtbError>>,
) {
    let callback_failed = Arc::new(AtomicBool::new(false));
    let stream = match build_cpal_stream_for_format(
        &device,
        spec,
        sample_format,
        Arc::clone(&binding),
        Arc::clone(&stream_failed),
        Arc::clone(&callback_failed),
        Arc::clone(&silent_callbacks),
        Arc::clone(&pending_eof),
        Arc::clone(&wake),
    ) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = startup_tx.send(Err(error));
            return;
        }
    };
    if let Err(error) = stream.play() {
        let _ = startup_tx.send(Err(YtbError::InvalidInput(format!(
            "音声出力を開始できません: {error}"
        ))));
        return;
    }
    let _ = startup_tx.send(Ok(()));
    let mut controller = LiveCpalStreamControl {
        device_name,
        stream: Some(stream),
        binding: Arc::clone(&binding),
        stream_failed: Arc::clone(&stream_failed),
        callback_failed: Arc::clone(&callback_failed),
        silent_callbacks: Arc::clone(&silent_callbacks),
        pending_eof: Arc::clone(&pending_eof),
        wake: Arc::clone(&wake),
    };
    run_cpal_control_loop(
        &mut controller,
        &binding,
        &stop_stream,
        &stream_failed,
        &callback_failed,
        &silent_callbacks,
        &pending_eof,
        &wake,
        CPAL_SILENCE_DRAIN_GRACE,
        CPAL_SILENCE_DRAIN_MAX_GRACE,
        CPAL_SILENCE_DRAIN_CALLBACKS,
    );
    drop(controller);
}

struct CallbackFadeState {
    last_frame: Vec<f32>,
    had_audible_output: bool,
}

impl CallbackFadeState {
    fn new(channels: u16) -> Self {
        Self {
            last_frame: vec![0.0; usize::from(channels)],
            had_audible_output: false,
        }
    }

    fn clear(&mut self) {
        self.last_frame.fill(0.0);
        self.had_audible_output = false;
    }

    fn record_last_frame<T>(&mut self, data: &[T], channels: usize)
    where
        T: Sample,
        f32: FromSample<T>,
    {
        if channels == 0 || data.len() < channels {
            self.clear();
            return;
        }
        if self.last_frame.len() != channels {
            self.last_frame.resize(channels, 0.0);
        }
        let start = data.len() - channels;
        let mut audible = false;
        for (dst, &sample) in self.last_frame.iter_mut().zip(&data[start..]) {
            let value = f32::from_sample(sample);
            *dst = value;
            if value.abs() > 1e-6 {
                audible = true;
            }
        }
        self.had_audible_output = audible;
    }
}

fn apply_pause_fade_out<T>(data: &mut [T], last_frame: &[f32], channels: usize, sample_rate: u32)
where
    T: Sample + FromSample<f32>,
{
    if channels == 0 || last_frame.len() < channels {
        return;
    }
    let output_frames = data.len() / channels;
    if output_frames == 0 {
        return;
    }
    let fade_frames = ((sample_rate as usize * CPAL_PAUSE_FADEOUT_MS) / 1000)
        .max(1)
        .min(output_frames);
    for frame in 0..fade_frames {
        let gain = 1.0 - ((frame + 1) as f32 / (fade_frames + 1) as f32);
        let base = frame * channels;
        for (ch, &prev) in last_frame.iter().take(channels).enumerate() {
            data[base + ch] = T::from_sample(prev * gain);
        }
    }
}

#[inline]
fn fill_silence<T>(data: &mut [T])
where
    T: Sample + FromSample<f32>,
{
    data.fill(T::from_sample(0.0_f32));
}

#[cfg(test)]
fn fill_from_active_binding<T>(
    data: &mut [T],
    binding: &Mutex<Option<ActiveAudioBinding>>,
    channels: u16,
    sample_rate: u32,
) where
    T: Sample + FromSample<f32>,
    f32: FromSample<T>,
{
    let mut fade_state = CallbackFadeState::new(channels);
    let silent_callbacks = AtomicU32::new(0);
    let pending_eof = PendingEofSlot::new();
    let wake = (Mutex::new(false), Condvar::new());
    fill_from_active_binding_with_state(
        data,
        binding,
        channels,
        sample_rate,
        &mut fade_state,
        &silent_callbacks,
        &pending_eof,
        &wake,
    );
}

#[allow(clippy::too_many_arguments)]
fn fill_from_active_binding_with_state<T>(
    data: &mut [T],
    binding: &Mutex<Option<ActiveAudioBinding>>,
    channels: u16,
    sample_rate: u32,
    fade_state: &mut CallbackFadeState,
    silent_callbacks: &AtomicU32,
    pending_eof: &PendingEofSlot,
    wake: &(Mutex<bool>, Condvar),
) where
    T: Sample + FromSample<f32>,
    f32: FromSample<T>,
{
    let channels_usize = usize::from(channels);
    let mut should_notify_wake = false;
    {
        let Some(guard) = crate::sync::try_lock_or_recover(binding) else {
            // 切替競合（WouldBlock）時はブロックせず無音出力し、RT スレッドの優先度逆転待ちを排除する。
            // 汚染状態（Poisoned）は回収して音声クロックと EOF 通知の恒久停止を防ぐ。
            fill_silence(data);
            fade_state.clear();
            return;
        };
        if let Some(active) = guard.as_ref() {
            let control = active.playback.control();
            if control.stop || control.output_epoch != active.output_epoch {
                fill_silence(data);
                if fade_state.had_audible_output {
                    apply_pause_fade_out(data, &fade_state.last_frame, channels_usize, sample_rate);
                    fade_state.clear();
                    silent_callbacks.store(0, Ordering::Release);
                } else if silent_callbacks.fetch_add(1, Ordering::AcqRel) + 1
                    == CPAL_SILENCE_DRAIN_CALLBACKS
                {
                    should_notify_wake = true;
                }
            } else if !active.playback.is_ready() || control.paused || active.playback.is_seeking()
            {
                fill_silence(data);
                if fade_state.had_audible_output {
                    apply_pause_fade_out(data, &fade_state.last_frame, channels_usize, sample_rate);
                    fade_state.clear();
                    silent_callbacks.store(0, Ordering::Release);
                } else if control.paused {
                    if silent_callbacks.fetch_add(1, Ordering::AcqRel) + 1
                        == CPAL_SILENCE_DRAIN_CALLBACKS
                    {
                        should_notify_wake = true;
                    }
                } else if silent_callbacks.load(Ordering::Relaxed) != 0 {
                    silent_callbacks.store(0, Ordering::Release);
                }
            } else {
                let consumed_before = active.playback.clock.consumed_frames();
                let reached_eof = fill_output_with_control(
                    data,
                    &active.playback,
                    control,
                    channels,
                    sample_rate,
                );
                let consumed_after = active.playback.clock.consumed_frames();
                if reached_eof {
                    if let Some(epoch) = active.playback.claim_eof_notification() {
                        pending_eof.post(active.binding_id, epoch);
                        should_notify_wake = true;
                    }
                    if consumed_after > consumed_before {
                        fade_state.record_last_frame(data, channels_usize);
                        if silent_callbacks.load(Ordering::Relaxed) != 0 {
                            silent_callbacks.store(0, Ordering::Release);
                        }
                    } else if fade_state.had_audible_output {
                        apply_pause_fade_out(
                            data,
                            &fade_state.last_frame,
                            channels_usize,
                            sample_rate,
                        );
                        fade_state.clear();
                        silent_callbacks.store(0, Ordering::Release);
                    } else if silent_callbacks.fetch_add(1, Ordering::AcqRel) + 1
                        == CPAL_SILENCE_DRAIN_CALLBACKS
                    {
                        should_notify_wake = true;
                    }
                } else {
                    if silent_callbacks.load(Ordering::Relaxed) != 0 {
                        silent_callbacks.store(0, Ordering::Release);
                    }
                    fade_state.record_last_frame(data, channels_usize);
                }
            }
        } else {
            fill_silence(data);
            if fade_state.had_audible_output {
                apply_pause_fade_out(data, &fade_state.last_frame, channels_usize, sample_rate);
                fade_state.clear();
                silent_callbacks.store(0, Ordering::Release);
            } else if silent_callbacks.fetch_add(1, Ordering::AcqRel) + 1
                == CPAL_SILENCE_DRAIN_CALLBACKS
            {
                should_notify_wake = true;
            }
        }
    }
    if should_notify_wake {
        notify_cpal_wake(wake);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cpal_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
) -> Result<cpal::Stream, YtbError>
where
    T: SizedSample + Sample + FromSample<f32>,
    f32: FromSample<T>,
{
    let mut fade_state = CallbackFadeState::new(config.channels);
    let data_wake = Arc::clone(&wake);
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                fill_from_active_binding_with_state(
                    data,
                    &binding,
                    config.channels,
                    config.sample_rate,
                    &mut fade_state,
                    &silent_callbacks,
                    &pending_eof,
                    &data_wake,
                );
            },
            move |error| {
                tracing::warn!(%error, "cpal 出力コールバックエラー");
                stream_failed.store(true, Ordering::Release);
                callback_failed.store(true, Ordering::Release);
                notify_cpal_wake(&wake);
            },
            None,
        )
        .map_err(|error| YtbError::InvalidInput(format!("音声出力ストリームを作れません: {error}")))
}

#[cfg(test)]
fn fill_output<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    output_channels: u16,
    output_sample_rate: u32,
) -> bool
where
    T: Sample + FromSample<f32>,
{
    let control = playback.control();
    fill_output_with_control(data, playback, control, output_channels, output_sample_rate)
}

fn fill_output_with_control<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    control: PlaybackControl,
    output_channels: u16,
    output_sample_rate: u32,
) -> bool
where
    T: Sample + FromSample<f32>,
{
    if !playback.is_ready() || control.paused || playback.is_seeking() {
        fill_silence(data);
        return false;
    }
    let input_channels = usize::from(playback.track.spec.channels);
    let output_channels = usize::from(output_channels);
    if input_channels == 0 || output_channels == 0 {
        fill_silence(data);
        return true;
    }
    let output_frames = data.len() / output_channels;
    if output_frames == 0 {
        fill_silence(data);
        return playback.is_eof();
    }
    let volume = if control.muted || !control.volume.is_finite() {
        0.0
    } else {
        (control.volume.clamp(0.0, crate::model::MAX_VOLUME_PERCENT) / 100.0) as f32
    };
    let rate_ratio = f64::from(playback.track.spec.sample_rate) / f64::from(output_sample_rate);
    let speed = control.speed.max(0.0) * rate_ratio;
    // 倍速再生で stream から取り出済みのフレームが scratch に残っていると、
    // 等速の fast path ではそれらを読み飛ばして音声が欠ける。
    // 未消費分がある間はリサンプル経路で drain し、EOF 判定の対象からも外れないようにする。
    let scratch_pending =
        playback.stream.is_some() && playback.scratch_non_empty.load(Ordering::Acquire);
    let unchanged_format = playback.track.spec.sample_rate == output_sample_rate
        && playback.track.spec.channels == output_channels as u16;
    if (control.speed - 1.0).abs() < f64::EPSILON && unchanged_format && !scratch_pending {
        let written_frames = if let Some(stream) = playback.stream.as_ref() {
            let copied = stream.pop_frames(output_frames, |index, source| {
                data[index] = T::from_sample(source * volume);
            });
            if copied > 0 {
                playback.clock.advance(copied as u64);
            }
            copied
        } else {
            let start_frame = playback.clock.consumed_frames();
            let total_frames = playback.track.frame_count();
            let copy_frames =
                (total_frames.saturating_sub(start_frame) as usize).min(output_frames);
            for frame in 0..copy_frames {
                let source_frame = (start_frame as usize) + frame;
                for channel in 0..input_channels {
                    let source =
                        playback.track.samples[source_frame * input_channels + channel] * volume;
                    data[frame * input_channels + channel] = T::from_sample(source);
                }
            }
            if copy_frames > 0 {
                playback.clock.advance(copy_frames as u64);
            }
            copy_frames
        };
        let written_samples = written_frames * output_channels;
        if written_samples < data.len() {
            fill_silence(&mut data[written_samples..]);
        }
        return playback.is_eof();
    }
    let Some(written_frames) = (if let Some(stream) = playback.stream.as_ref() {
        fill_output_streaming_speed::<T>(
            data,
            playback,
            stream,
            output_frames,
            input_channels,
            output_channels,
            volume,
            speed,
        )
    } else {
        fill_output_memory_speed::<T>(
            data,
            playback,
            output_frames,
            input_channels,
            output_channels,
            volume,
            speed,
        )
    }) else {
        // speed_state 競合時は RT スレッドをブロックさせず無音出力とし、
        // 未完了状態の誤 EOF 発火も避ける。
        fill_silence(data);
        return false;
    };
    let written_samples = written_frames * output_channels;
    if written_samples < data.len() {
        fill_silence(&mut data[written_samples..]);
    }
    playback.is_eof()
}

fn split_input_position(position: f64) -> (u64, f64) {
    // 48 kHz -> 44.1 kHz のような有理数比でも、binary64 では 480.0 が
    // 479.99999999999994 になる。クロックを 1 フレームずつ後ろへ残さないよう、
    // 丸め誤差程度の整数近傍だけを整数へ正規化する。
    let rounded = position.round();
    if (position - rounded).abs() < 1e-9 {
        (rounded.max(0.0) as u64, 0.0)
    } else {
        let consumed = position.floor().max(0.0) as u64;
        (consumed, position - consumed as f64)
    }
}

fn mapped_input_sample(
    input_channels: usize,
    output_channels: usize,
    output_channel: usize,
    mut sample_at: impl FnMut(usize) -> f32,
) -> f32 {
    if output_channels == 1 && input_channels > 1 {
        let sum: f32 = (0..input_channels).map(&mut sample_at).sum();
        return sum / input_channels as f32;
    }
    if input_channels == 1 {
        // モノラルは FL/FR だけへ同値出力し、FC/LFE/リアへは出さない。
        return if output_channel <= 1 {
            sample_at(0)
        } else {
            0.0
        };
    }
    if output_channel < input_channels && output_channel <= 1 {
        return sample_at(output_channel);
    }
    if input_channels > 2 && output_channel < input_channels {
        return sample_at(output_channel);
    }
    0.0
}

/// メモリ上の PCM を線形補間で出力デバイス形式へ変換しながら消費する。
/// `speed` は出力 1 フレームあたりに進める入力フレーム数で、デバイスレート差も含む。
fn fill_output_memory_speed<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    output_frames: usize,
    input_channels: usize,
    output_channels: usize,
    volume: f32,
    speed: f64,
) -> Option<usize>
where
    T: Sample + FromSample<f32>,
{
    let total_frames = playback.track.frame_count();
    let start_frame = playback.clock.consumed_frames();
    let mut state = crate::sync::try_lock_or_recover(&playback.speed_state)?;
    let mut position = start_frame as f64 + state.fraction;
    let mut written_frames = 0_usize;
    for frame in 0..output_frames {
        if position >= total_frames as f64 {
            break;
        }
        let index = position.floor() as usize;
        let frac = (position - index as f64) as f32;
        let next = (index + 1).min(total_frames.saturating_sub(1) as usize);
        for output_channel in 0..output_channels {
            let sample = mapped_input_sample(
                input_channels,
                output_channels,
                output_channel,
                |input_channel| {
                    let a = playback.track.samples[index * input_channels + input_channel];
                    let b = playback.track.samples[next * input_channels + input_channel];
                    a + (b - a) * frac
                },
            ) * volume;
            data[frame * output_channels + output_channel] = T::from_sample(sample);
        }
        written_frames += 1;
        position += speed;
    }
    let (consumed, fraction) = split_input_position(position);
    state.fraction = fraction;
    if consumed > start_frame {
        playback
            .clock
            .advance_up_to(consumed - start_frame, total_frames);
    }
    Some(written_frames)
}

/// streaming PCM を線形補間で出力デバイス形式へ変換しながら消費する。
/// scratch に未消費入力フレームを保持し、EOF 判定が残フレームを見落とさないようにする。
#[allow(clippy::too_many_arguments)]
fn fill_output_streaming_speed<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    stream: &Arc<StreamingPcmBuffer>,
    output_frames: usize,
    input_channels: usize,
    output_channels: usize,
    volume: f32,
    speed: f64,
) -> Option<usize>
where
    T: Sample + FromSample<f32>,
{
    let mut state = crate::sync::try_lock_or_recover(&playback.speed_state)?;
    // position は scratch 先頭からの小数入力フレーム位置。
    let mut position = state.fraction;
    let mut written_frames = 0_usize;
    for frame in 0..output_frames {
        let index = position.floor().max(0.0) as usize;
        // index + 1 フレーム目まで scratch に必要。
        let required_samples = (index + 2) * input_channels;
        while state.scratch.len() < required_samples {
            if state
                .scratch
                .extend_from_stream(stream, 1024, input_channels)
                == 0
            {
                break;
            }
        }
        let samples = state.scratch.as_slice();
        let available_frames = samples.len() / input_channels;
        if index >= available_frames {
            break;
        }
        let frac = (position - position.floor()) as f32;
        let has_next = index + 1 < available_frames;
        let base = index * input_channels;
        let next_base = base + input_channels;
        for output_channel in 0..output_channels {
            let sample = mapped_input_sample(
                input_channels,
                output_channels,
                output_channel,
                |input_channel| {
                    let a = samples[base + input_channel];
                    let b = if has_next {
                        samples[next_base + input_channel]
                    } else {
                        a
                    };
                    a + (b - a) * frac
                },
            ) * volume;
            data[frame * output_channels + output_channel] = T::from_sample(sample);
        }
        written_frames += 1;
        position += speed;
    }
    let (consumed, fraction) = split_input_position(position);
    let consumed = consumed as usize;
    state.fraction = fraction;
    if consumed > 0 {
        let drop_frames = consumed.min(state.scratch.len() / input_channels);
        if drop_frames > 0 {
            state.scratch.consume(drop_frames * input_channels);
            playback.clock.advance(drop_frames as u64);
        }
    }
    // speed_state ロック保持下で同期更新し、RT 側 fast path と is_eof() からロックレス参照させる。
    playback
        .scratch_non_empty
        .store(!state.scratch.is_empty(), Ordering::Release);
    Some(written_frames)
}

/// 自動選択または環境変数指定に応じた音声シンクを作る。
pub fn select_audio_sink() -> Arc<dyn AudioSink> {
    if std::env::var("YTB_PLAYER_AUDIO").ok().as_deref() == Some("null") {
        return Arc::new(NullAudioSink::new());
    }
    match CpalAudioSink::new() {
        Ok(sink) => Arc::new(sink),
        Err(error) => {
            tracing::warn!(%error, "実音声デバイスを使えないため NullAudioSink へ退避");
            Arc::new(NullAudioSink::new())
        }
    }
}

/// バックグラウンドスレッド（Windows では MTA COM）で `select_audio_sink()` を
/// `OnceLock` 初期化する遅延音声シンク。起動時のウィンドウ作成・IPC 待受と
/// WASAPI 初期化を完全並列化する。
struct DeferredAudioSink {
    ready: Arc<OnceLock<Arc<dyn AudioSink>>>,
    waiter: Arc<(Mutex<bool>, Condvar)>,
}

struct DeferredWakeGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for DeferredWakeGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = crate::sync::lock_or_recover(lock);
        *done = true;
        drop(done);
        cvar.notify_all();
    }
}

impl DeferredAudioSink {
    fn spawn() -> Arc<dyn AudioSink> {
        if std::env::var("YTB_PLAYER_AUDIO").ok().as_deref() == Some("null") {
            return Arc::new(NullAudioSink::new());
        }
        let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
        let waiter = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_ready = Arc::clone(&ready);
        let bg_waiter = Arc::clone(&waiter);
        if let Err(error) = thread::Builder::new()
            .name("ytb-audio-init".to_string())
            .spawn(move || {
                // select_audio_sink() がパニックした場合でも待機側を確実に起床させる。
                let _wake_guard = DeferredWakeGuard(bg_waiter);
                let sink = select_audio_sink();
                let _ = bg_ready.set(sink);
            })
        {
            tracing::warn!(%error, "音声シンク初期化スレッド起動失敗のため同期初期化へ退避");
            let _wake_guard = DeferredWakeGuard(Arc::clone(&waiter));
            let _ = ready.set(select_audio_sink());
        }
        Arc::new(Self { ready, waiter })
    }

    fn inner(&self) -> &Arc<dyn AudioSink> {
        if let Some(sink) = self.ready.get() {
            return sink;
        }
        let (lock, cvar) = &*self.waiter;
        let mut done = crate::sync::lock_or_recover(lock);
        while !*done {
            done = crate::sync::wait_or_recover(cvar, done);
        }
        self.ready.get_or_init(|| {
            tracing::error!(
                "deferred audio sink initialization failed; falling back to NullAudioSink"
            );
            Arc::new(NullAudioSink::new())
        })
    }
}

impl AudioSink for DeferredAudioSink {
    fn spec(&self) -> AudioSpec {
        self.inner().spec()
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.inner().start(playback, on_eof)
    }

    fn supports_output_device(&self, device_name: &str) -> bool {
        if device_name == "auto" {
            return true;
        }
        self.inner().supports_output_device(device_name)
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.inner().start_on_device(playback, device_name, on_eof)
    }

    fn release_idle_stream(&self) {
        if let Some(sink) = self.ready.get() {
            sink.release_idle_stream();
        }
    }
}

/// 起動クリティカルパスをブロックせずに音声シンクをバックグラウンド初期化する。
pub fn select_audio_sink_deferred() -> Arc<dyn AudioSink> {
    DeferredAudioSink::spawn()
}

/// mpv `--audio-device=help` 互換の列挙文字列を返す。
pub fn audio_device_help() -> String {
    let mut output =
        String::from("List of detected audio devices:\n  'auto' (Autoselect device)\n");
    let host = cpal::default_host();
    if let Ok(devices) = host.output_devices() {
        for device in devices {
            let name = output_device_name(&device);
            let description = output_device_description(&device);
            output.push_str(&format!("  '{name}' ({description})\n"));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    fn fill_test_output<T>(data: &mut [T], playback: &Arc<PlaybackShared>) -> bool
    where
        T: Sample + FromSample<f32>,
    {
        fill_output(
            data,
            playback,
            playback.track.spec.channels,
            playback.track.spec.sample_rate,
        )
    }
    use super::*;

    fn test_track(frames: usize) -> AudioTrack {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        AudioTrack {
            spec,
            samples: vec![0.5; frames * 2],
            duration: frames as f64 / 48_000.0,
            title: "test".to_string(),
        }
    }

    #[test]
    fn fill_output_advances_clock_and_reports_eof() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        assert!(fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 4);
        assert!(data.iter().all(|sample| *sample == 0.5));
    }

    #[test]
    fn fill_output_does_not_advance_while_paused() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(true, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 0);
        assert!(data.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn fill_output_does_not_report_eof_while_paused() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        playback
            .clock
            .seek_to(4.0 / 48_000.0, playback.track.frame_count());
        playback.set_paused(true);
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert!(playback.is_eof());
    }

    #[test]
    fn p6_aud_002_audio_device_help_uses_host_ui_line_shape() {
        let help = audio_device_help();
        assert!(help.lines().any(|line| line.trim().starts_with("'auto' (")));
    }

    #[test]
    fn p6_aud_003_wasapi_device_name_uses_mpv_endpoint_shape() {
        assert_eq!(
            wasapi_mpv_device_name("{0.0.0.00000000}.{518d0545-7f74-4937-8b72-f451bd455d1a}"),
            "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
        );
        assert_eq!(
            wasapi_mpv_device_name("{518d0545-7f74-4937-8b72-f451bd455d1a}"),
            "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
        );
    }
    #[test]
    fn p3_seek_001_output_does_not_consume_while_seek_is_in_progress() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        playback.begin_seek();
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 0);
        playback.finish_seek(0.0);
        assert!(fill_test_output(&mut data, &playback));
    }
    #[test]
    fn p4_speed_001_memory_track_consumes_input_frames_at_speed_rate() {
        // 等速 2 倍では 4 出力フレームで入力 8 フレームを消費する。
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(2.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        assert!(
            !fill_test_output(&mut data, &playback),
            "32 フレーム中 8 フレーム消費では eof ではない"
        );
        assert_eq!(playback.clock.consumed_frames(), 8);
    }

    #[test]
    fn p4_speed_002_half_speed_consumes_half_input_frames() {
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(0.5);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        fill_test_output(&mut data, &playback);
        assert_eq!(playback.clock.consumed_frames(), 2);
    }

    #[test]
    fn p4_speed_003_fractional_position_carries_across_callbacks() {
        // 0.5 倍速で奇数フレームを消費すると端数が次コールへ持ち越される。
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(0.5);
        playback.mark_ready();
        let mut first = [0.0_f32; 2];
        let mut second = [0.0_f32; 2];
        fill_test_output(&mut first, &playback);
        fill_test_output(&mut second, &playback);
        assert_eq!(playback.clock.consumed_frames(), 1);
    }

    #[test]
    fn p4_speed_005_streaming_roundtrip_to_normal_speed_does_not_drop_frames() {
        // 倍速から等速へ戻したとき、scratch に取り出し済みのフレームが
        // 残っていても欠落させず EOF まで消費できること。
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = std::sync::Arc::new(StreamingPcmBuffer::new(spec, 12.0));
        let total_frames = 96_usize;
        let samples = vec![0.5_f32; total_frames * 2];
        buffer.push_samples(&samples, || false).unwrap();
        buffer.set_eof();
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: total_frames as f64 / 48_000.0,
            title: "test".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            std::sync::Arc::clone(&buffer),
        );
        playback.set_speed(2.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        fill_test_output(&mut data, &playback);
        let consumed_at_speed = playback.clock.consumed_frames();
        assert!(consumed_at_speed > 0, "倍速で消費が進んでいない");
        // 等速へ戻して残りをすべて消費する。
        playback.set_speed(1.0);
        let mut eof = false;
        for _ in 0..64 {
            let mut chunk = [0.0_f32; 16];
            if fill_test_output(&mut chunk, &playback) {
                eof = true;
                break;
            }
        }
        assert!(
            eof,
            "等速へ戻したあと EOF へ到達しない（scratch のフレームが欠落した可能性）"
        );
        assert_eq!(
            playback.clock.consumed_frames(),
            total_frames as u64,
            "入力フレームをすべて消費していない"
        );
    }

    #[test]
    fn p6_aud_004_output_rate_conversion_keeps_input_clock_ratio() {
        // 48 kHz 入力を 44.1 kHz 出力へ出すとき、441 出力フレームで
        // 480 入力フレームを消費する。再生速度とは独立したデバイスレート差の変換。
        let playback =
            PlaybackShared::new(test_track(1_000), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = vec![0.0_f32; 441];
        assert!(!fill_output(&mut data, &playback, 1, 44_100));
        assert_eq!(playback.clock.consumed_frames(), 480);
    }

    #[test]
    fn p6_aud_009_backend_device_name_is_stable_and_single_line() {
        assert_eq!(
            backend_device_name("alsa", "hw:CARD=PCH,DEV=0"),
            "alsa/hw:CARD=PCH,DEV=0"
        );
        assert_eq!(
            backend_device_name("alsa", "line-one\nline-two's"),
            "alsa/line-one line-two_s"
        );
    }

    #[test]
    fn p6_aud_005_stereo_to_mono_downmixes_channels() {
        let mut track = test_track(4);
        track.samples = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 1];
        fill_output(&mut data, &playback, 1, 48_000);
        assert_eq!(data[0], 0.5);
    }

    #[test]
    fn p6_aud_006_mono_to_stereo_duplicates_channel() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 1,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.25, 0.5],
            duration: 2.0 / 48_000.0,
            title: "test".to_string(),
        };
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 4];
        fill_output(&mut data, &playback, 2, 48_000);
        assert_eq!(&data[..2], &[0.25, 0.25]);
        assert_eq!(&data[2..4], &[0.5, 0.5]);
    }

    #[test]
    fn p9e_aud_001_stereo_to_surround_outputs_exact_silence_after_front_pair() {
        let samples = [0.25_f32, -0.5];
        for output_channels in [6_usize, 8] {
            for output_channel in 0..output_channels {
                let sample =
                    mapped_input_sample(2, output_channels, output_channel, |input_channel| {
                        samples[input_channel]
                    });
                let expected = match output_channel {
                    0 => 0.25,
                    1 => -0.5,
                    _ => 0.0,
                };
                assert_eq!(
                    sample, expected,
                    "output_channels={output_channels}, output_channel={output_channel}"
                );
            }
        }
    }

    #[test]
    fn p9e_aud_002_mono_to_surround_never_repeats_into_lfe_or_rears() {
        let samples = [0.75_f32];
        for output_channels in [4_usize, 6, 8] {
            assert_eq!(
                mapped_input_sample(1, output_channels, 0, |input_channel| {
                    samples[input_channel]
                }),
                0.75
            );
            assert_eq!(
                mapped_input_sample(1, output_channels, 1, |input_channel| {
                    samples[input_channel]
                }),
                0.75
            );
            for output_channel in 2..output_channels {
                assert_eq!(
                    mapped_input_sample(1, output_channels, output_channel, |input_channel| {
                        samples[input_channel]
                    }),
                    0.0,
                    "LFE index 3 を含む後続チャンネルは厳密に無音であること"
                );
            }
        }
    }

    #[test]
    fn persistent_cpal_binding_swap_outputs_silence_on_detach_and_guards_stale_detach() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let track1 = AudioTrack {
            spec,
            samples: vec![0.5; 480],
            duration: 0.005,
            title: "t1".to_string(),
        };
        let track2 = AudioTrack {
            spec,
            samples: vec![-0.25; 480],
            duration: 0.005,
            title: "t2".to_string(),
        };
        let pb1 = PlaybackShared::new(track1, PlaybackControl::new(false, 100.0), 0.0);
        pb1.mark_ready();
        let pb2 = PlaybackShared::new(track2, PlaybackControl::new(false, 100.0), 0.0);
        pb2.mark_ready();

        let slot = PersistentCpalSlot {
            device_name: "auto".to_string(),
            spec,
            binding: Arc::new(Mutex::new(None)),
            stop_stream: Arc::new(AtomicBool::new(false)),
            stream_failed: Arc::new(AtomicBool::new(false)),
            silent_callbacks: Arc::new(AtomicU32::new(0)),
            pending_eof: Arc::new(PendingEofSlot::new()),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            join: None,
        };

        assert!(slot.is_reusable_for("auto", spec));
        assert!(!slot.is_reusable_for("wasapi/other", spec));
        assert!(!slot.is_reusable_for(
            "auto",
            AudioSpec {
                sample_rate: 44_100,
                channels: 2,
            }
        ));

        let mut h1 = slot.bind(1, Arc::clone(&pb1), Box::new(|_| {}));
        let mut buf = [0.0_f32; 8];
        fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
        assert!(buf.iter().all(|&s| (s - 0.5).abs() < 1e-6));

        // 遷移デタッチ後は無音出力になり、スロット自体は再利用可能なまま残る
        h1.detach_for_transition();
        assert!(slot.is_idle());
        fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
        assert!(buf.iter().all(|&s| s == 0.0));

        // 次動画を再バインドし、古いハンドル h1 を再デタッチしても新バインディングを消さない
        let mut h2 = slot.bind(2, Arc::clone(&pb2), Box::new(|_| {}));
        h1.stop_and_join();
        assert!(!slot.is_idle());
        fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
        assert!(buf.iter().all(|&s| (s + 0.25).abs() < 1e-6));

        h2.stop_and_join();
        assert!(slot.is_idle());

        // stream_failed 時は再利用不可になる
        slot.stream_failed.store(true, Ordering::Release);
        assert!(!slot.is_reusable_for("auto", spec));
    }

    #[test]
    fn persistent_cpal_slot_survives_20_rapid_switches_with_delayed_stale_drops() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let slot = PersistentCpalSlot {
            device_name: "auto".to_string(),
            spec,
            binding: Arc::new(Mutex::new(None)),
            stop_stream: Arc::new(AtomicBool::new(false)),
            stream_failed: Arc::new(AtomicBool::new(false)),
            silent_callbacks: Arc::new(AtomicU32::new(0)),
            pending_eof: Arc::new(PendingEofSlot::new()),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            join: None,
        };
        let mut stale_handles = Vec::new();
        let mut buf = [0.0_f32; 8];
        for i in 1..=20_u64 {
            let amp = (i as f32) * 0.02;
            let track = AudioTrack {
                spec,
                samples: vec![amp; 480],
                duration: 0.005,
                title: format!("clip-{i}"),
            };
            let pb = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
            pb.mark_ready();
            let mut h = slot.bind(i, pb, Box::new(|_| {}));
            fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
            assert!(buf.iter().all(|&s| (s - amp).abs() < 1e-5));
            if i < 20 {
                h.detach_for_transition();
                assert!(slot.is_idle());
                stale_handles.push(h);
            } else {
                // 旧ハンドルを一斉に破棄しても最新バインディング(20)を破壊しないこと
                stale_handles.clear();
                assert!(!slot.is_idle());
                fill_from_active_binding(&mut buf, &slot.binding, 2, 48_000);
                assert!(buf.iter().all(|&s| (s - amp).abs() < 1e-5));
                h.stop_and_join();
            }
        }
        assert!(slot.is_idle());
    }

    #[test]
    fn mute_zeroes_output_without_losing_volume_in_fast_and_resampled_paths() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.5_f32; 480],
            duration: 0.005,
            title: "mute-test".to_string(),
        };
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 80.0), 0.0);
        playback.mark_ready();

        // 1) fast path (1.0x, 同一フォーマット): mute=true で無音かつ AudioClock が前進
        playback.set_muted(true);
        let mut buf = [1.0_f32; 8];
        fill_output(&mut buf, &playback, 2, 48_000);
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(playback.clock.consumed_frames(), 4);
        assert_eq!(playback.control().volume, 80.0);
        assert!(playback.control().muted);

        // 2) リサンプル経路 (1.5x): mute=true で無音かつ AudioClock が前進
        playback.set_speed(1.5);
        let mut resampled_buf = [1.0_f32; 8];
        fill_output(&mut resampled_buf, &playback, 2, 48_000);
        assert!(resampled_buf.iter().all(|&s| s == 0.0));
        assert!(playback.clock.consumed_frames() > 4);

        // 3) ミュート解除で元の volume=80.0 (0.5 * 0.8 = 0.4) に復帰
        playback.set_muted(false);
        playback.set_speed(1.0);
        let mut unmuted_buf = [0.0_f32; 8];
        fill_output(&mut unmuted_buf, &playback, 2, 48_000);
        assert!(unmuted_buf.iter().all(|&s| (s - 0.4).abs() < 1e-5));
    }

    #[test]
    fn player_opt_02_pause_fade_out_applies_linear_ramp_on_first_callback_then_silence() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.8_f32; 4800],
            duration: 0.05,
            title: "fade-test".to_string(),
        };
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let binding = Mutex::new(Some(ActiveAudioBinding {
            binding_id: 1,
            playback: Arc::clone(&playback),
            output_epoch: 0,
            on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
        }));
        let mut fade_state = CallbackFadeState::new(2);
        let silent_callbacks = AtomicU32::new(0);
        let pending_eof = PendingEofSlot::new();
        let wake = (Mutex::new(false), Condvar::new());

        // 1) 通常再生コールバックで末尾サンプルを記録する
        let mut buf = vec![0.0_f32; 480 * 2]; // 10ms @ 48kHz stereo
        fill_from_active_binding_with_state(
            &mut buf,
            &binding,
            2,
            48_000,
            &mut fade_state,
            &silent_callbacks,
            &pending_eof,
            &wake,
        );
        assert!(fade_state.had_audible_output);
        assert_eq!(silent_callbacks.load(Ordering::Acquire), 0);

        // 2) ポーズ遷移先頭 1 コールバックは 3ms (144 フレーム) の線形フェードアウト、以降は 0.0
        playback.set_paused(true);
        buf.fill(1.0_f32);
        fill_from_active_binding_with_state(
            &mut buf,
            &binding,
            2,
            48_000,
            &mut fade_state,
            &silent_callbacks,
            &pending_eof,
            &wake,
        );
        let fade_frames = (48_000 * CPAL_PAUSE_FADEOUT_MS) / 1000;
        assert_eq!(fade_frames, 144);
        assert!(buf[0] < 0.8 && buf[0] > 0.7);
        assert!(buf[(fade_frames - 1) * 2] > 0.0 && buf[(fade_frames - 1) * 2] < 0.02);
        for frame in 1..fade_frames {
            assert!(
                buf[frame * 2] < buf[(frame - 1) * 2],
                "フェードアウトが単調減少であること (frame={frame})"
            );
        }
        assert!(
            buf[fade_frames * 2..].iter().all(|&s| s == 0.0),
            "フェードアウト完了後の末尾は完全無音であること"
        );
        assert!(!fade_state.had_audible_output);
        assert_eq!(
            silent_callbacks.load(Ordering::Acquire),
            0,
            "フェードアウト出力コールバックは完全無音回数に数えない"
        );

        // 3) 2 回目以降のポーズ中コールバックは完全無音で silent_callbacks を加算する
        buf.fill(1.0_f32);
        fill_from_active_binding_with_state(
            &mut buf,
            &binding,
            2,
            48_000,
            &mut fade_state,
            &silent_callbacks,
            &pending_eof,
            &wake,
        );
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(silent_callbacks.load(Ordering::Acquire), 1);
    }

    #[test]
    fn player_opt_02_control_loop_drain_grace_lockfree_pause_play_and_failure_recovery() {
        struct MockControl {
            wake: Arc<(Mutex<bool>, Condvar)>,
            pause_count: Arc<AtomicU32>,
            play_count: Arc<AtomicU32>,
            rebuild_count: Arc<AtomicU32>,
            fail_next_play: Arc<AtomicBool>,
        }
        impl CpalStreamControl for MockControl {
            fn pause_stream(&mut self) -> Result<(), String> {
                // wake ロックが解放済みであることを try_lock で機械検証する（相互デッドロック防止）
                let _guard = self
                    .wake
                    .0
                    .try_lock()
                    .expect("stream.pause() は wake ロック解放後に呼ばれなければならない");
                self.pause_count.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
            fn play_stream(&mut self) -> Result<(), String> {
                let _guard = self
                    .wake
                    .0
                    .try_lock()
                    .expect("stream.play() は wake ロック解放後に呼ばれなければならない");
                self.play_count.fetch_add(1, Ordering::AcqRel);
                if self.fail_next_play.swap(false, Ordering::AcqRel) {
                    Err("AUDCLNT_E_DEVICE_INVALIDATED".to_string())
                } else {
                    Ok(())
                }
            }
            fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
                let _guard = self
                    .wake
                    .0
                    .try_lock()
                    .expect("再構築も wake ロック外で呼ばれなければならない");
                self.rebuild_count.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }

        let playback =
            PlaybackShared::new(test_track(4800), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        playback.set_state_notify(Some(make_wake_notifier(&wake)));

        let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
            binding_id: 1,
            playback: Arc::clone(&playback),
            output_epoch: 0,
            on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
        })));
        let stop_stream = Arc::new(AtomicBool::new(false));
        let stream_failed = Arc::new(AtomicBool::new(false));
        let callback_failed = Arc::new(AtomicBool::new(false));
        let silent_callbacks = Arc::new(AtomicU32::new(0));
        let pending_eof = Arc::new(PendingEofSlot::new());
        let pause_count = Arc::new(AtomicU32::new(0));
        let play_count = Arc::new(AtomicU32::new(0));
        let rebuild_count = Arc::new(AtomicU32::new(0));
        let fail_next_play = Arc::new(AtomicBool::new(true));

        let mut mock = MockControl {
            wake: Arc::clone(&wake),
            pause_count: Arc::clone(&pause_count),
            play_count: Arc::clone(&play_count),
            rebuild_count: Arc::clone(&rebuild_count),
            fail_next_play: Arc::clone(&fail_next_play),
        };

        let loop_binding = Arc::clone(&binding);
        let loop_stop = Arc::clone(&stop_stream);
        let loop_failed = Arc::clone(&stream_failed);
        let loop_cb_failed = Arc::clone(&callback_failed);
        let loop_silent = Arc::clone(&silent_callbacks);
        let loop_pending_eof = Arc::clone(&pending_eof);
        let loop_wake = Arc::clone(&wake);
        let worker = thread::spawn(move || {
            run_cpal_control_loop(
                &mut mock,
                &loop_binding,
                &loop_stop,
                &loop_failed,
                &loop_cb_failed,
                &loop_silent,
                &loop_pending_eof,
                &loop_wake,
                Duration::from_millis(60),
                Duration::from_millis(90),
                4,
            );
        });

        // 1) 猶予未満（25ms）の短時間デタッチ→再バインドでは stream.pause() が呼ばれない（連続切替保護）
        let saved = binding.lock().unwrap().take();
        notify_cpal_wake(&wake);
        thread::sleep(Duration::from_millis(25));
        *binding.lock().unwrap() = saved;
        notify_cpal_wake(&wake);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            pause_count.load(Ordering::Acquire),
            0,
            "ドレイン猶予未満の連続切替では stream.pause() を呼んではならない"
        );

        // 2) pause=true 後に 4 コールバック無音 + 猶予超過で stream.pause() が 1 回呼ばれる
        playback.set_paused(true);
        silent_callbacks.store(4, Ordering::Release);
        notify_cpal_wake(&wake);
        let deadline = Instant::now() + Duration::from_secs(2);
        while pause_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pause_count.load(Ordering::Acquire), 1);

        // 3) 再開時に stream.play() が Err を返すと stream_failed=true と再構築が発火する
        playback.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while rebuild_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(play_count.load(Ordering::Acquire), 1);
        assert!(stream_failed.load(Ordering::Acquire));
        assert_eq!(rebuild_count.load(Ordering::Acquire), 1);

        stop_stream.store(true, Ordering::Release);
        notify_cpal_wake(&wake);
        worker.join().unwrap();
    }

    #[test]
    fn player_opt_03_deferred_audio_sink_supports_auto_and_nonblocking_release_idle() {
        let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
        let waiter = Arc::new((Mutex::new(false), Condvar::new()));
        let sink = DeferredAudioSink {
            ready: Arc::clone(&ready),
            waiter: Arc::clone(&waiter),
        };
        // 初期化完了前でも auto 判定と release_idle_stream はブロックせずに戻る
        assert!(sink.supports_output_device("auto"));
        sink.release_idle_stream();

        let _ = ready.set(Arc::new(NullAudioSink::new()));
        {
            let mut done = waiter.0.lock().unwrap();
            *done = true;
        }
        waiter.1.notify_all();
        assert_eq!(sink.spec().sample_rate, 48_000);
        assert_eq!(sink.spec().channels, 2);
    }

    #[test]
    fn player_opt_07_rt_callback_try_lock_outputs_silence_on_contention() {
        let playback =
            PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let binding = Mutex::new(Some(ActiveAudioBinding {
            binding_id: 1,
            playback: Arc::clone(&playback),
            output_epoch: 0,
            on_eof: Arc::new(Mutex::new(Box::new(|_| {}))),
        }));
        let mut fade_state = CallbackFadeState::new(2);
        let silent_callbacks = AtomicU32::new(0);
        let pending_eof = PendingEofSlot::new();
        let wake = (Mutex::new(false), Condvar::new());

        // 同一スレッドで binding ロックを保持した状態で呼んでもデッドロックせず無音出力になること。
        let _held = binding.lock().unwrap();
        let mut buf = [0.75_f32; 16];
        fill_from_active_binding_with_state(
            &mut buf,
            &binding,
            2,
            48_000,
            &mut fade_state,
            &silent_callbacks,
            &pending_eof,
            &wake,
        );
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(playback.clock.consumed_frames(), 0);
        assert_eq!(silent_callbacks.load(Ordering::Acquire), 0);
    }

    #[test]
    fn player_opt_07_eof_offloaded_from_rt_callback_to_control_loop() {
        struct NoopControl;
        impl CpalStreamControl for NoopControl {
            fn pause_stream(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn play_stream(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
                Ok(())
            }
        }

        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.5_f32; 8], // 4 フレームで EOF
            duration: 4.0 / 48_000.0,
            title: "eof-offload".to_string(),
        };
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();

        let eof_events: Arc<Mutex<Vec<(u64, thread::ThreadId)>>> = Arc::new(Mutex::new(Vec::new()));
        let eof_events_cb = Arc::clone(&eof_events);
        let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
            binding_id: 7,
            playback: Arc::clone(&playback),
            output_epoch: 0,
            on_eof: Arc::new(Mutex::new(Box::new(move |epoch| {
                eof_events_cb
                    .lock()
                    .unwrap()
                    .push((epoch, thread::current().id()));
            }))),
        })));
        let stop_stream = Arc::new(AtomicBool::new(false));
        let stream_failed = Arc::new(AtomicBool::new(false));
        let callback_failed = Arc::new(AtomicBool::new(false));
        let silent_callbacks = Arc::new(AtomicU32::new(0));
        let pending_eof = Arc::new(PendingEofSlot::new());
        let wake = Arc::new((Mutex::new(false), Condvar::new()));

        let rt_thread_id = thread::current().id();
        let mut fade_state = CallbackFadeState::new(2);
        let mut buf = [1.0_f32; 16]; // 8 フレーム > 4 フレームなので 1 回で EOF 到達
        fill_from_active_binding_with_state(
            &mut buf,
            &binding,
            2,
            48_000,
            &mut fade_state,
            &silent_callbacks,
            &pending_eof,
            &wake,
        );
        // 4 フレーム再生分は 0.5、後半 4 フレームは無音テールで埋まること。
        assert!(buf[..8].iter().all(|&s| (s - 0.5).abs() < 1e-6));
        assert!(buf[8..].iter().all(|&s| s == 0.0));
        // RT スレッド上では on_eof が直接呼ばれていないこと。
        assert!(
            eof_events.lock().unwrap().is_empty(),
            "RT コールバック内で on_eof を同期実行してはならない"
        );
        assert!(pending_eof.is_pending());

        // run_cpal_control_loop を別スレッドで起動し、オフロードされた EOF が 1 回だけ発火することを確認する。
        let loop_binding = Arc::clone(&binding);
        let loop_stop = Arc::clone(&stop_stream);
        let loop_failed = Arc::clone(&stream_failed);
        let loop_cb_failed = Arc::clone(&callback_failed);
        let loop_silent = Arc::clone(&silent_callbacks);
        let loop_pending = Arc::clone(&pending_eof);
        let loop_wake = Arc::clone(&wake);
        let worker = thread::spawn(move || {
            let mut ctrl = NoopControl;
            run_cpal_control_loop(
                &mut ctrl,
                &loop_binding,
                &loop_stop,
                &loop_failed,
                &loop_cb_failed,
                &loop_silent,
                &loop_pending,
                &loop_wake,
                Duration::from_millis(80),
                Duration::from_millis(100),
                4,
            );
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while eof_events.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        stop_stream.store(true, Ordering::Release);
        notify_cpal_wake(&wake);
        worker.join().unwrap();

        let events = eof_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 0);
        assert_ne!(
            events[0].1, rt_thread_id,
            "on_eof は RT コールバックではなく制御スレッドで実行されること"
        );
    }

    #[test]
    fn player_opt_07_speed_resample_prealloc_and_scratch_non_empty_sync() {
        let state = SpeedResampleState::new(2);
        assert!(state.scratch.capacity() >= SPEED_SCRATCH_PREALLOC_FRAMES * 2);
        let zero_ch = SpeedResampleState::new(0);
        assert!(zero_ch.scratch.capacity() >= SPEED_SCRATCH_PREALLOC_FRAMES);

        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
        let samples = vec![0.25_f32; 64 * 2];
        buffer.push_samples(&samples, || false).unwrap();
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 64.0 / 48_000.0,
            title: "scratch-sync".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        playback.set_speed(1.5);
        playback.mark_ready();
        assert!(!playback.scratch_non_empty.load(Ordering::Acquire));

        let mut chunk = [0.0_f32; 8];
        fill_output(&mut chunk, &playback, 2, 48_000);
        assert!(
            playback.scratch_non_empty.load(Ordering::Acquire),
            "scratch に未消費フレームが残る間は scratch_non_empty=true であること"
        );

        playback.begin_seek();
        playback.finish_seek(0.0);
        assert!(
            !playback.scratch_non_empty.load(Ordering::Acquire),
            "finish_seek 後は scratch_non_empty=false へ同期リセットされること"
        );
    }

    /// AUDIO-POISON-01: 汚染された wake Mutex でも notify_cpal_wake が signaled 更新と起床を行うこと。
    #[test]
    fn notify_cpal_wake_recovers_and_wakes_on_poisoned_mutex() {
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let poison_target = Arc::clone(&wake);
        let handle = thread::spawn(move || {
            let _guard = poison_target.0.lock().unwrap_or_else(|e| e.into_inner());
            panic!("intentional wake poison");
        });
        assert!(handle.join().is_err());
        assert!(wake.0.is_poisoned());

        let waiter_wake = Arc::clone(&wake);
        let notifier = thread::spawn(move || {
            notify_cpal_wake(&waiter_wake);
        });

        let mut signaled = crate::sync::lock_or_recover(&wake.0);
        while !*signaled {
            let (next, result) =
                crate::sync::wait_timeout_or_recover(&wake.1, signaled, Duration::from_secs(2));
            signaled = next;
            assert!(
                !result.timed_out() || *signaled,
                "汚染済み wake に対して notify_cpal_wake が起床通知を失わないこと"
            );
        }
        drop(signaled);
        notifier.join().expect("notifier thread should finish");
    }

    /// AUDIO-POISON-02: DeferredWakeGuard が初期化スレッドのパニック時にも待機側を起床させ、
    /// DeferredAudioSink::inner が NullAudioSink フォールバックへ到達できること。
    #[test]
    fn deferred_wake_guard_wakes_inner_after_init_thread_panic() {
        let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
        let waiter = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_waiter = Arc::clone(&waiter);
        let handle = thread::spawn(move || {
            let _guard = DeferredWakeGuard(bg_waiter);
            panic!("intentional init failure");
        });
        assert!(handle.join().is_err());

        let sink = DeferredAudioSink { ready, waiter };
        let resolved = sink.inner();
        assert_eq!(resolved.spec(), NullAudioSink::new().spec());
        assert!(resolved.supports_output_device("auto"));
    }

    /// PLAYER-NEW-03: AtomicPlaybackControl の全 6 フィールド更新・f64 ビット保持・世代ラップと
    /// 複数スレッド並行アクセスでデータ不整合が起きないことを検証する。
    #[test]
    fn aud_rt_01_atomic_playback_control_roundtrip_and_epoch_wrap() {
        let mut initial = PlaybackControl::new(true, 37.25);
        initial.muted = true;
        initial.speed = 1.75;
        initial.output_epoch = u64::MAX;
        let atomic = AtomicPlaybackControl::new(initial);
        assert_eq!(atomic.snapshot(), initial);
        assert_eq!(atomic.bump_output_epoch(), 0);
        assert_eq!(atomic.output_epoch(), 0);

        let playback =
            PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_paused(true);
        playback.set_volume(62.5);
        playback.set_muted(true);
        playback.set_speed(1.25);
        assert_eq!(playback.request_output_rebuild(), 1);
        playback.request_stop();
        let snap = playback.control();
        assert!(snap.paused);
        assert_eq!(snap.volume.to_bits(), 62.5_f64.to_bits());
        assert!(snap.muted);
        assert!(snap.stop);
        assert_eq!(snap.speed.to_bits(), 1.25_f64.to_bits());
        assert_eq!(snap.output_epoch, 1);
        assert_eq!(playback.output_epoch(), 1);

        let shared = Arc::new(AtomicPlaybackControl::new(PlaybackControl::new(
            false, 10.0,
        )));
        let reader_ctrl = Arc::clone(&shared);
        let reader_started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&reader_started);
        let stop_reader = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_reader);
        let reader = thread::spawn(move || {
            let mut reads = 0_usize;
            while reads == 0 || !stop_flag.load(Ordering::Acquire) {
                let c = reader_ctrl.snapshot();
                assert!(
                    c.volume == 10.0 || c.volume == 55.5 || c.volume == 88.25,
                    "unexpected volume: {}",
                    c.volume
                );
                assert!(
                    c.speed == 1.0 || c.speed == 0.75 || c.speed == 1.5,
                    "unexpected speed: {}",
                    c.speed
                );
                if reads == 0 {
                    started_flag.store(true, Ordering::Release);
                }
                reads += 1;
            }
            reads
        });
        while !reader_started.load(Ordering::Acquire) {
            thread::yield_now();
        }
        for i in 0..2000_u64 {
            shared.set_paused(i % 2 == 0);
            shared.set_volume(if i % 2 == 0 { 55.5 } else { 88.25 });
            shared.set_muted(i % 3 == 0);
            shared.set_speed(if i % 2 == 0 { 0.75 } else { 1.5 });
            let _ = shared.bump_output_epoch();
        }
        stop_reader.store(true, Ordering::Release);
        let reads = reader.join().unwrap();
        assert!(reads >= 1);
        assert_eq!(shared.output_epoch(), 2000);
    }

    /// PLAYER-NEW-03: ContiguousScratch が pop_frames_into と連動し、
    /// 容量を維持したままカーソル進行・先頭圧縮・全消費 O(1) リセットできることを検証する。
    #[test]
    fn aud_rt_02_contiguous_scratch_compacts_without_reallocation() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = StreamingPcmBuffer::new(spec, 1.0);
        let src: Vec<f32> = (0..20).map(|i| i as f32 * 0.1).collect();
        buffer.push_samples(&src, || false).unwrap();

        let mut scratch = ContiguousScratch::with_capacity(16);
        let initial_cap = scratch.capacity();
        assert!(initial_cap >= 16);
        assert_eq!(scratch.extend_from_stream(&buffer, 0, 2), 0);
        assert_eq!(scratch.extend_from_stream(&buffer, 6, 2), 6);
        assert_eq!(scratch.len(), 12);
        assert_eq!(scratch.as_slice(), &src[..12]);
        assert_eq!(scratch.read_pos(), 0);

        // 末尾空き容量が足りる間は前方シフトせず read_pos を進めるだけ。
        scratch.consume(8);
        assert_eq!(scratch.read_pos(), 8);
        assert_eq!(scratch.len(), 4);
        assert_eq!(scratch.as_slice(), &src[8..12]);

        // ちょうど末尾空き容量に収まる追加要求（4 サンプル）では圧縮せず末尾へ追記する。
        assert_eq!(scratch.extend_from_stream(&buffer, 2, 2), 2);
        assert_eq!(scratch.read_pos(), 8);
        assert_eq!(scratch.capacity(), initial_cap);
        assert_eq!(scratch.as_slice(), &src[8..16]);

        // 末尾空き容量が不足する追加要求（4 サンプル > 空き 0）で先頭圧縮し、容量は再確保せず維持する。
        assert_eq!(scratch.extend_from_stream(&buffer, 2, 2), 2);
        assert_eq!(scratch.read_pos(), 0);
        assert_eq!(scratch.capacity(), initial_cap);
        assert_eq!(scratch.as_slice(), &src[8..20]);

        // 全消費で O(1) リセット、容量維持。
        scratch.consume(scratch.len());
        assert!(scratch.is_empty());
        assert_eq!(scratch.read_pos(), 0);
        assert_eq!(scratch.capacity(), initial_cap);
    }

    /// PLAYER-NEW-03: 連続複数コールバックの streaming 倍速再生で scratch 再確保が起きず、
    /// scratch_non_empty 同期と EOF 全フレーム消費を保つことを検証する。
    #[test]
    fn aud_rt_03_streaming_speed_steady_state_no_realloc_and_exact_drain() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let total_frames = SPEED_SCRATCH_PREALLOC_FRAMES * 3;
        let buffer = Arc::new(StreamingPcmBuffer::new(spec, 4.0));
        let mut samples = Vec::with_capacity(total_frames * 2);
        for frame in 0..total_frames {
            let v = frame as f32 / total_frames as f32;
            samples.push(v);
            samples.push(v);
        }
        buffer.push_samples(&samples, || false).unwrap();
        buffer.set_eof();
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: total_frames as f64 / 48_000.0,
            title: "contiguous-scratch".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        playback.set_speed(1.5);
        playback.mark_ready();
        let initial_cap = crate::sync::lock_or_recover(&playback.speed_state)
            .scratch
            .capacity();

        let mut saw_scratch_non_empty = false;
        let mut saw_eof = false;
        let mut prev = -1.0_f32;
        for _ in 0..256 {
            let mut chunk = [0.0_f32; 256];
            let eof = fill_output(&mut chunk, &playback, 2, 48_000);
            if playback.scratch_non_empty.load(Ordering::Acquire) {
                saw_scratch_non_empty = true;
            }
            for frame in chunk.as_chunks::<2>().0 {
                assert_eq!(frame[0], frame[1]);
                if !eof && frame[0] > 0.0 {
                    assert!(frame[0] >= prev - 1e-6);
                    prev = frame[0];
                }
            }
            if eof {
                saw_eof = true;
                break;
            }
        }
        assert!(saw_scratch_non_empty);
        assert!(saw_eof);
        assert!(!playback.scratch_non_empty.load(Ordering::Acquire));
        assert_eq!(playback.clock.consumed_frames(), total_frames as u64);
        assert_eq!(
            crate::sync::lock_or_recover(&playback.speed_state)
                .scratch
                .capacity(),
            initial_cap
        );
    }

    /// PLAYER-NEW-03: RT 経路の speed_state が競合時はブロックせず無音かつ誤 EOF なしで返り、
    /// 汚染時は try_lock_or_recover で回収して再生を継続できることを検証する。
    #[test]
    fn aud_rt_04_speed_state_try_lock_handles_contention_and_poison() {
        // (1) メモリ経路での競合（終端直前相当でも誤 EOF にしない）。
        let mem_playback =
            PlaybackShared::new(test_track(480), PlaybackControl::new(false, 100.0), 0.0);
        mem_playback.set_speed(1.5);
        mem_playback.mark_ready();
        {
            let _held = mem_playback.speed_state.lock().unwrap();
            let mut buf = [0.75_f32; 16];
            let eof = fill_output(&mut buf, &mem_playback, 2, 48_000);
            assert!(!eof);
            assert!(buf.iter().all(|&s| s == 0.0));
            assert_eq!(mem_playback.clock.consumed_frames(), 0);
        }

        // (2) streaming 経路での競合（stream EOF かつバッファ空でも誤 EOF にしない）。
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let empty_stream = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
        empty_stream.set_eof();
        let stream_track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 1.0,
            title: "contention-stream".to_string(),
        };
        let stream_playback = PlaybackShared::new_streaming(
            stream_track,
            PlaybackControl::new(false, 100.0),
            0.0,
            empty_stream,
        );
        stream_playback.set_speed(1.5);
        stream_playback.mark_ready();
        {
            let _held = stream_playback.speed_state.lock().unwrap();
            let mut buf = [0.5_f32; 16];
            let eof = fill_output(&mut buf, &stream_playback, 2, 48_000);
            assert!(!eof);
            assert!(buf.iter().all(|&s| s == 0.0));
            assert_eq!(stream_playback.clock.consumed_frames(), 0);
        }

        // (3) 汚染された speed_state でも回収して出力とクロック進行を継続できる。
        let poison_target = Arc::clone(&mem_playback);
        let handle = thread::spawn(move || {
            let _guard = poison_target
                .speed_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            panic!("intentional speed_state poison");
        });
        assert!(handle.join().is_err());
        assert!(mem_playback.speed_state.is_poisoned());
        let mut recovered_buf = [0.0_f32; 16];
        let _ = fill_output(&mut recovered_buf, &mem_playback, 2, 48_000);
        assert!(mem_playback.clock.consumed_frames() > 0);
        assert!(recovered_buf.iter().any(|&s| s > 0.0));
    }

    #[test]
    fn pr10_audio_render_clamps_volume_and_silences_nan() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 1,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.5_f32; 64],
            duration: 64.0 / 48_000.0,
            title: "pr10-volume".to_string(),
        };

        let high = PlaybackShared::new(track.clone(), PlaybackControl::new(false, 500.0), 0.0);
        high.mark_ready();
        let mut high_buf = [0.0_f32; 8];
        fill_output(&mut high_buf, &high, 1, 48_000);
        let expected_high = 0.5_f32 * (crate::model::MAX_VOLUME_PERCENT / 100.0) as f32;
        assert!(high_buf.iter().all(|&s| (s - expected_high).abs() < 1e-6));

        let neg = PlaybackShared::new(track.clone(), PlaybackControl::new(false, -10.0), 0.0);
        neg.mark_ready();
        let mut neg_buf = [1.0_f32; 8];
        fill_output(&mut neg_buf, &neg, 1, 48_000);
        assert!(neg_buf.iter().all(|&s| s == 0.0));

        let nan = PlaybackShared::new(track, PlaybackControl::new(false, f64::NAN), 0.0);
        nan.mark_ready();
        let mut nan_buf = [1.0_f32; 8];
        fill_output(&mut nan_buf, &nan, 1, 48_000);
        assert!(nan_buf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn pm01_finish_seek_resets_speed_state_and_scratch_before_clearing_seeking_flag() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = Arc::new(StreamingPcmBuffer::new(spec, 1.0));
        let samples = vec![0.5_f32; 64 * 2];
        buffer.push_samples(&samples, || false).unwrap();
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 2.0,
            title: "pm01".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        playback.set_speed(1.5);
        playback.mark_ready();
        let mut chunk = [0.0_f32; 8];
        fill_output(&mut chunk, &playback, 2, 48_000);
        assert!(playback.scratch_non_empty.load(Ordering::Acquire));

        playback.begin_seek();
        playback.eof_notified.store(true, Ordering::Release);

        // speed_state ロック保持中は eof_notified / seek_in_progress が先行解除されないことを検証する。
        let held = playback.speed_state.lock().expect("speed_state poisoned");
        let worker_playback = Arc::clone(&playback);
        let finish_thread = thread::spawn(move || {
            worker_playback.finish_seek(1.0);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while playback.clock.position_seconds(2.0) < 1.0 && std::time::Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(playback.clock.position_seconds(2.0) >= 1.0);
        for _ in 0..256 {
            thread::yield_now();
            assert!(
                playback.is_seeking(),
                "speed_state リセット完了前に seek_in_progress が解除されないこと"
            );
            assert!(
                playback.eof_notified.load(Ordering::Acquire),
                "speed_state リセット完了前に eof_notified が解除されないこと"
            );
            assert!(playback.scratch_non_empty.load(Ordering::Acquire));
        }
        drop(held);
        finish_thread.join().expect("finish_seek thread");

        assert!(!playback.is_seeking());
        assert!(!playback.eof_notified.load(Ordering::Acquire));
        assert!(!playback.scratch_non_empty.load(Ordering::Acquire));
        assert!(playback
            .speed_state
            .lock()
            .expect("speed_state poisoned")
            .scratch
            .is_empty());
    }
}
