use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use super::media::{StreamErrorStage, StreamFailure};
use crate::ringbuf::SpscPcmRingBuffer;

const CLOCK_JUMP_QUEUE_CAPACITY: usize = 128;

struct ClockJumpSlot {
    boundary_frame: AtomicU64,
    delta_ns: AtomicI64,
}

/// 音声前方ギャップの時刻補正を消費境界サンプルまで遅延適用する固定長無ロック SPSC キュー。
/// RT 消費側は `head_state` と `tail` のみで判定し、ロック・ヒープ確保を行わない。
struct SpscClockJumpQueue {
    slots: Box<[ClockJumpSlot]>,
    /// 上位 32 bit が `clear()` 世代 `epoch`、下位 32 bit が消費者 `head`。
    head_state: AtomicU64,
    tail: AtomicU32,
    /// `push()` と `clear()`（制御スレッドからの事前破棄を含む）を直列化する生産者専用ゲート。
    producer_gate: Mutex<()>,
}

impl SpscClockJumpQueue {
    fn new() -> Self {
        let slots = (0..CLOCK_JUMP_QUEUE_CAPACITY)
            .map(|_| ClockJumpSlot {
                boundary_frame: AtomicU64::new(0),
                delta_ns: AtomicI64::new(0),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            slots,
            head_state: AtomicU64::new(0),
            tail: AtomicU32::new(0),
            producer_gate: Mutex::new(()),
        }
    }

    fn push(&self, boundary_frame: u64, delta_ns: i64) -> bool {
        if delta_ns == 0 {
            return true;
        }
        let _gate = crate::sync::lock_or_recover(&self.producer_gate);
        let head = self.head_state.load(Ordering::Acquire) as u32;
        let tail = self.tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) >= CLOCK_JUMP_QUEUE_CAPACITY as u32 {
            return false;
        }
        let slot = &self.slots[(tail as usize) & (CLOCK_JUMP_QUEUE_CAPACITY - 1)];
        slot.boundary_frame.store(boundary_frame, Ordering::Relaxed);
        slot.delta_ns.store(delta_ns, Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// `consumed_after` までに消費済みの境界サンプル（`boundary_frame < consumed_after`）に
    /// 対応する補正ナノ秒を合算して取り出す。空の高速経路は 2 ロード 1 比較のみ。
    fn pop_up_to(&self, consumed_after: u64) -> i64 {
        let mut hs = self.head_state.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        let mut head = hs as u32;
        if head == tail {
            return 0;
        }
        let mut total_delta_ns = 0_i64;
        while head != tail {
            let epoch = (hs >> 32) as u32;
            let slot = &self.slots[(head as usize) & (CLOCK_JUMP_QUEUE_CAPACITY - 1)];
            let boundary = slot.boundary_frame.load(Ordering::Acquire);
            if boundary >= consumed_after {
                break;
            }
            let delta = slot.delta_ns.load(Ordering::Acquire);
            let next_head = head.wrapping_add(1);
            let next_hs = (u64::from(epoch) << 32) | u64::from(next_head);
            match self
                .head_state
                .compare_exchange(hs, next_hs, Ordering::SeqCst, Ordering::Acquire)
            {
                Ok(_) => {
                    total_delta_ns = total_delta_ns.saturating_add(delta);
                    hs = next_hs;
                    head = next_head;
                }
                Err(_) => {
                    // `clear()` と競合したため旧世代の補正値を破棄する。
                    return 0;
                }
            }
        }
        total_delta_ns
    }

    fn clear(&self) {
        let _gate = crate::sync::lock_or_recover(&self.producer_gate);
        let tail = self.tail.load(Ordering::Acquire);
        loop {
            let hs = self.head_state.load(Ordering::Acquire);
            let next_epoch = ((hs >> 32) as u32).wrapping_add(1);
            let next_hs = (u64::from(next_epoch) << 32) | u64::from(tail);
            if self
                .head_state
                .compare_exchange(hs, next_hs, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                break;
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
    clock_jumps: SpscClockJumpQueue,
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
            clock_jumps: SpscClockJumpQueue::new(),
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

    pub fn push_clock_jump(&self, boundary_frame: u64, delta_ns: i64) -> bool {
        self.clock_jumps.push(boundary_frame, delta_ns)
    }

    pub fn take_clock_jump_offset_ns(&self, consumed_after: u64) -> i64 {
        self.clock_jumps.pop_up_to(consumed_after)
    }

    pub fn clear(&self) {
        self.clock_jumps.clear();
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
