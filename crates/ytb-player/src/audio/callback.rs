use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use cpal::traits::DeviceTrait;
use cpal::{FromSample, Sample, SizedSample};

use crate::error::YtbError;
use crate::model::{PlaybackControl, StreamingPcmBuffer};

use super::shared::{
    notify_cpal_wake, ActiveAudioBinding, PendingEofSlot, PlaybackShared,
    CPAL_SILENCE_DRAIN_CALLBACKS,
};

/// ポーズ／デタッチ遷移先頭 1 コールバックに適用する線形フェードアウト時間（2〜5ms）。
pub(super) const CPAL_PAUSE_FADEOUT_MS: usize = 3;

pub(super) struct CallbackFadeState {
    last_frame: Vec<f32>,
    pub(super) had_audible_output: bool,
}

impl CallbackFadeState {
    pub(super) fn new(channels: u16) -> Self {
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
pub(super) fn fill_from_active_binding<T>(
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
pub(super) fn fill_from_active_binding_with_state<T>(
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
pub(super) fn build_cpal_stream<T>(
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
pub(super) fn fill_output<T>(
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
                let consumed_after = stream.consumed_frames();
                let (offset_ns, jump_epoch) =
                    stream.take_clock_jump_offset_with_epoch(consumed_after);
                playback.clock.advance_with_offset(copied as u64, offset_ns);
                if offset_ns != 0 {
                    stream.release_pending_clock_jump_ns(offset_ns, jump_epoch);
                }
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

pub(super) fn mapped_input_sample(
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
            let remaining_scratch_frames = (state.scratch.len() / input_channels) as u64;
            let played_frames = stream
                .consumed_frames()
                .saturating_sub(remaining_scratch_frames);
            let (offset_ns, jump_epoch) = stream.take_clock_jump_offset_with_epoch(played_frames);
            playback
                .clock
                .advance_with_offset(drop_frames as u64, offset_ns);
            if offset_ns != 0 {
                stream.release_pending_clock_jump_ns(offset_ns, jump_epoch);
            }
        }
    }
    // speed_state ロック保持下で同期更新し、RT 側 fast path と is_eof() からロックレス参照させる。
    playback
        .scratch_non_empty
        .store(!state.scratch.is_empty(), Ordering::Release);
    Some(written_frames)
}
