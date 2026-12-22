use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use super::media::{StreamErrorStage, StreamFailure};
use crate::ringbuf::SpscPcmRingBuffer;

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
