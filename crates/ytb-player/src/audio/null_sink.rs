use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::YtbError;
use crate::model::AudioSpec;

use super::shared::PlaybackShared;
use super::{AudioSink, AudioSinkHandle};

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
            if consumed > 0 {
                let consumed_after = stream.consumed_frames();
                let (offset_ns, jump_epoch) =
                    stream.take_clock_jump_offset_with_epoch(consumed_after);
                playback.clock.advance_with_offset(consumed, offset_ns);
                if offset_ns != 0 {
                    stream.release_pending_clock_jump_ns(offset_ns, jump_epoch);
                }
            }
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
