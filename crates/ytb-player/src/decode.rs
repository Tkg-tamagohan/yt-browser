use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::format::sample::{Sample, Type as SampleType};
use ffmpeg::util::frame::Audio;
use ffmpeg::ChannelLayout;
use ffmpeg_next as ffmpeg;

use crate::demux::{
    DemuxEvent, DemuxPacketStream, DemuxStreamInfo, LivePtsAnchor, PreparedLiveJump,
    SharedPacketDemuxer, DEFAULT_DEMUXER_MAX_BYTES,
};
use crate::error::{redact_manifest_error_text, YtbError};
use crate::model::{AudioSpec, MediaInput, StreamingPcmBuffer};

const STREAMING_PCM_CAPACITY_SECONDS: f64 = 2.0;

struct AudioDecoderCore {
    decoder: ffmpeg::decoder::Audio,
    resampler: ffmpeg::software::resampling::Context,
    output_spec: AudioSpec,
    output_layout: ChannelLayout,
    input_format: Sample,
    input_layout: ChannelLayout,
    extract_front_channels: bool,
    input_rate: u32,
    stream_time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
    live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    decoded_frame: Audio,
    converted_frame: Audio,
    converted_capacity: usize,
}

struct PreparedAudioDecoder {
    core: AudioDecoderCore,
}

// SAFETY: PreparedAudioDecoder は生成スレッドから decode スレッドへ一度だけ所有権を移し、
// 以後は単一スレッドだけが FFmpeg context へ触れる。ChannelLayout が内部に持つ
// raw pointer 起因で自動 Send にならないため、移譲用途へ限定して Send を明示する。
unsafe impl Send for PreparedAudioDecoder {}

/// FFmpeg が既定レイアウトを持たない入力や出力チャンネル数を安全なステレオ出力へ退避させる。
/// 9ch 以上の仮想デバイスで `ChannelLayout::default` が空になると resampler 構築に失敗するため、
/// 出力は常に表現可能なレイアウトへ丸める。入力側も空のままでは構築できないためステレオを仮定する。
fn effective_channel_layouts(
    decoder_layout: ChannelLayout,
    input_channels: u16,
    requested_output_spec: AudioSpec,
) -> (ChannelLayout, ChannelLayout, AudioSpec) {
    let mut input_layout = if decoder_layout.is_empty() {
        ChannelLayout::default(i32::from(input_channels))
    } else {
        decoder_layout
    };
    let mut output_spec = requested_output_spec;
    let mut output_layout = ChannelLayout::default(i32::from(output_spec.channels));
    if input_layout.is_empty() || output_layout.is_empty() {
        output_spec.channels = 2;
        output_layout = ChannelLayout::STEREO;
    }
    if input_layout.is_empty() {
        input_layout = ChannelLayout::STEREO;
    }
    (input_layout, output_layout, output_spec)
}

fn input_layout_needs_front_extraction(decoder_layout: ChannelLayout, input_channels: u16) -> bool {
    decoder_layout.is_empty() && ChannelLayout::default(i32::from(input_channels)).is_empty()
}

impl PreparedAudioDecoder {
    fn new(
        decoder: ffmpeg::decoder::Audio,
        output_spec: AudioSpec,
        stream_time_base: ffmpeg::Rational,
        pts_origin_seconds: f64,
        live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    ) -> Result<Self, YtbError> {
        let input_rate = decoder.rate();
        let input_channels = decoder.channels();
        if input_rate == 0 || input_channels == 0 {
            return Err(YtbError::InvalidInput(
                "音声ストリームの sample rate または channel 数が不正です".to_string(),
            ));
        }
        let extract_front_channels =
            input_layout_needs_front_extraction(decoder.channel_layout(), input_channels);
        let (input_layout, output_layout, output_spec) =
            effective_channel_layouts(decoder.channel_layout(), input_channels, output_spec);
        let output_format = Sample::F32(SampleType::Packed);
        let input_format = decoder.format();
        let resampler = ffmpeg::software::resampler(
            (input_format, input_layout, input_rate),
            (output_format, output_layout, output_spec.sample_rate),
        )?;
        Ok(Self {
            core: AudioDecoderCore {
                decoder,
                resampler,
                output_spec,
                output_layout,
                input_format,
                input_layout,
                extract_front_channels,
                input_rate,
                stream_time_base,
                pts_origin_seconds,
                live_pts_anchor,
                decoded_frame: Audio::empty(),
                converted_frame: Audio::empty(),
                converted_capacity: 0,
            },
        })
    }
}

const LIVE_AUDIO_TRIM_MAX_SKIP_SECONDS: f64 = 5.0;
const LIVE_AUDIO_BACKWARD_DISCONTINUITY_CONFIRM_FRAMES: u8 = 2;
const AUDIO_OVERLAP_TOLERANCE_SECONDS: f64 = 0.005;
const AUDIO_FORWARD_GAP_THRESHOLD_SECONDS: f64 = 0.100;
const AUDIO_FORWARD_GAP_MAX_SECONDS: f64 = 3600.0;

struct AudioTrimState {
    target_seconds: f64,
    reached_target: bool,
    require_pts: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AudioFramePts {
    epoch: Option<u64>,
    seconds: f64,
}

impl AudioTrimState {
    fn new(target_seconds: f64) -> Self {
        Self {
            target_seconds,
            reached_target: false,
            require_pts: target_seconds > 0.0,
        }
    }

    fn new_strict(target_seconds: f64) -> Self {
        Self {
            target_seconds,
            reached_target: false,
            require_pts: true,
        }
    }

    fn pass_through() -> Self {
        Self {
            target_seconds: 0.0,
            reached_target: true,
            require_pts: false,
        }
    }

    fn trim_slice_with_pts<'a>(
        &mut self,
        decoded: &Audio,
        slice: &'a [f32],
        core: &AudioDecoderCore,
    ) -> (&'a [f32], Option<AudioFramePts>) {
        if slice.is_empty() {
            return (&[], None);
        }
        let frame_pts = normalized_audio_pts_seconds(decoded, core);
        let frame_duration = decoded.samples() as f64 / f64::from(core.input_rate.max(1));
        self.trim_slice_at_opt(
            frame_pts,
            frame_duration,
            core.output_spec,
            core.live_pts_anchor.is_some(),
            slice,
        )
    }

    fn trim_slice_at_opt<'a>(
        &mut self,
        frame_pts: Option<AudioFramePts>,
        frame_duration: f64,
        output_spec: AudioSpec,
        is_live: bool,
        slice: &'a [f32],
    ) -> (&'a [f32], Option<AudioFramePts>) {
        if slice.is_empty() {
            return (&[], None);
        }
        if self.reached_target {
            return (slice, frame_pts);
        }
        let Some(pts) = frame_pts else {
            if self.require_pts {
                // シーク・再接続トリム中は PTS 欠落フレームの無条件素通りを抑止する。
                return (&[], None);
            }
            self.reached_target = true;
            return (slice, None);
        };
        let channels = usize::from(output_spec.channels).max(1);
        let original_frames = slice.len() / channels;
        let trimmed = self.trim_slice_at(pts.seconds, frame_duration, output_spec, is_live, slice);
        if trimmed.is_empty() {
            return (&[], None);
        }
        let skipped_frames = original_frames.saturating_sub(trimmed.len() / channels);
        let effective_start =
            pts.seconds + skipped_frames as f64 / f64::from(output_spec.sample_rate.max(1));
        (
            trimmed,
            Some(AudioFramePts {
                epoch: pts.epoch,
                seconds: effective_start,
            }),
        )
    }

    fn trim_slice_at<'a>(
        &mut self,
        frame_start: f64,
        frame_duration: f64,
        output_spec: AudioSpec,
        is_live: bool,
        slice: &'a [f32],
    ) -> &'a [f32] {
        if self.reached_target || slice.is_empty() {
            return slice;
        }
        // ライブ配信の再同期直後に異常な負方向 PTS 飛びで長時間無音化しないよう、
        // 許容不連続閾値（5 秒）を超える乖離はパススルーへ退避する。
        if is_live && self.target_seconds - frame_start > LIVE_AUDIO_TRIM_MAX_SKIP_SECONDS {
            self.reached_target = true;
            return slice;
        }
        if frame_start + frame_duration <= self.target_seconds {
            return &[];
        }
        if frame_start < self.target_seconds {
            let channels = usize::from(output_spec.channels);
            let output_frames = slice.len() / channels.max(1);
            let skip_seconds = self.target_seconds - frame_start;
            let skip_frames = (skip_seconds * f64::from(output_spec.sample_rate)).round() as usize;
            if skip_frames >= output_frames {
                return &[];
            }
            let skip_values = skip_frames * channels.max(1);
            self.reached_target = true;
            return &slice[skip_values..];
        }
        self.reached_target = true;
        slice
    }
}

/// 音声 PCM 送出の連続性（後方重複トリム・前方ギャップ検出・PTS 欠落抑止）を管理する。
struct AudioPtsContinuityState {
    last_anchor_epoch: Option<u64>,
    last_pushed_end_pts: Option<f64>,
    deferred_delta_ns: i64,
    backward_discontinuity_streak: u8,
    pending_backward_pts: Option<(f64, f64)>,
    overlap_log: crate::model::AvSyncLogRateLimiter,
    gap_log: crate::model::AvSyncLogRateLimiter,
    backward_discontinuity_log: crate::model::AvSyncLogRateLimiter,
    missing_pts_log: crate::model::AvSyncLogRateLimiter,
}

impl AudioPtsContinuityState {
    fn new() -> Self {
        Self {
            last_anchor_epoch: None,
            last_pushed_end_pts: None,
            deferred_delta_ns: 0,
            backward_discontinuity_streak: 0,
            pending_backward_pts: None,
            overlap_log: crate::model::AvSyncLogRateLimiter::default(),
            gap_log: crate::model::AvSyncLogRateLimiter::default(),
            backward_discontinuity_log: crate::model::AvSyncLogRateLimiter::default(),
            missing_pts_log: crate::model::AvSyncLogRateLimiter::default(),
        }
    }

    fn last_pushed_end_pts(&self) -> Option<f64> {
        self.last_pushed_end_pts
    }

    fn deferred_delta_ns(&self) -> i64 {
        self.deferred_delta_ns
    }

    fn set_deferred_delta_ns(&mut self, delta_ns: i64) {
        self.deferred_delta_ns = delta_ns;
    }

    fn clear_backward_discontinuity_candidate(&mut self) {
        self.backward_discontinuity_streak = 0;
        self.pending_backward_pts = None;
    }

    fn reset(&mut self) {
        self.last_anchor_epoch = None;
        self.last_pushed_end_pts = None;
        self.deferred_delta_ns = 0;
        self.clear_backward_discontinuity_candidate();
    }

    fn process_frame<'a>(
        &mut self,
        now: std::time::Instant,
        frame_pts: Option<AudioFramePts>,
        output_spec: AudioSpec,
        slice: &'a [f32],
    ) -> (&'a [f32], i64) {
        if slice.is_empty() {
            return (&[], 0);
        }
        let channels = usize::from(output_spec.channels).max(1);
        let output_frames = slice.len() / channels;
        if output_frames == 0 {
            return (&[], 0);
        }
        let sample_rate = f64::from(output_spec.sample_rate.max(1));
        let Some(pts) = frame_pts.filter(|v| v.seconds.is_finite()) else {
            self.clear_backward_discontinuity_candidate();
            if self.last_pushed_end_pts.is_some() {
                if let Some(suppressed) = self.missing_pts_log.check(now) {
                    tracing::info!(
                        target: "yb_av_sync",
                        suppressed,
                        "PTS 欠落音声フレームの素通りを抑止して破棄"
                    );
                }
                return (&[], 0);
            }
            return (slice, 0);
        };
        if pts.epoch.is_some() && pts.epoch != self.last_anchor_epoch {
            if self.last_anchor_epoch.is_some() {
                // 共有 LivePtsAnchor のエポック切替時は旧エポック由来の重複・ギャップ基準を破棄する。
                self.last_pushed_end_pts = None;
                self.deferred_delta_ns = 0;
                self.clear_backward_discontinuity_candidate();
            }
            self.last_anchor_epoch = pts.epoch;
        }
        let start = pts.seconds;
        let frame_end = start + output_frames as f64 / sample_rate;
        if let Some(last_end) = self.last_pushed_end_pts {
            let diff = start - last_end;
            if diff < -AUDIO_OVERLAP_TOLERANCE_SECONDS {
                if frame_end <= last_end + AUDIO_OVERLAP_TOLERANCE_SECONDS {
                    if pts.epoch.is_some() && diff < -LIVE_AUDIO_TRIM_MAX_SKIP_SECONDS {
                        // MPEG-TS 等でサンプルレート切替直後にパケット PTS 刻みがフレーム長より短く
                        // （例: 48kHz->24kHz で 21.3ms 刻み / 42.7ms 長）外挿される場合もあるため、
                        // 前候補の開始 PTS より厳密に進みつつ終了 PTS からの前方ギャップ上限以内なら連続とみなす。
                        let continues_pending =
                            self.pending_backward_pts
                                .is_some_and(|(prev_start, prev_end)| {
                                    start > prev_start
                                        && start - prev_end <= AUDIO_FORWARD_GAP_THRESHOLD_SECONDS
                                });
                        if continues_pending {
                            self.backward_discontinuity_streak =
                                self.backward_discontinuity_streak.saturating_add(1);
                        } else {
                            self.backward_discontinuity_streak = 1;
                        }
                        self.pending_backward_pts = Some((start, frame_end));
                        if self.backward_discontinuity_streak
                            >= LIVE_AUDIO_BACKWARD_DISCONTINUITY_CONFIRM_FRAMES
                        {
                            // ライブ配信（SSAI 広告境界等）の大幅な後方不連続は、音声スレッドから
                            // 共有 LivePtsAnchor を書き換えず（先行デコード分による A/V ズレとピンポン防止）、
                            // 連続性確認後に基準 PTS のみ更新して素通しする。
                            self.clear_backward_discontinuity_candidate();
                            self.last_pushed_end_pts = Some(frame_end);
                            if let Some(suppressed) = self.backward_discontinuity_log.check(now) {
                                tracing::warn!(
                                    target: "yb_av_sync",
                                    last_end,
                                    frame_start = start,
                                    frame_end,
                                    backward_seconds = -diff,
                                    applied = false,
                                    suppressed,
                                    "ライブ音声 PTS の大幅な後方不連続を検出しパススルー"
                                );
                            }
                            return (slice, 0);
                        }
                    } else {
                        self.clear_backward_discontinuity_candidate();
                    }
                    if let Some(suppressed) = self.overlap_log.check(now) {
                        tracing::info!(
                            target: "yb_av_sync",
                            frame_start = start,
                            frame_end,
                            last_end,
                            overlap_ms = -diff * 1000.0,
                            suppressed,
                            "重複音声フレームを破棄"
                        );
                    }
                    return (&[], 0);
                }
                self.clear_backward_discontinuity_candidate();
                let skip_frames = ((last_end - start) * sample_rate).round() as usize;
                if skip_frames >= output_frames {
                    return (&[], 0);
                }
                self.last_pushed_end_pts = Some(frame_end);
                if let Some(suppressed) = self.overlap_log.check(now) {
                    tracing::info!(
                        target: "yb_av_sync",
                        frame_start = start,
                        last_end,
                        trimmed_frames = skip_frames,
                        overlap_ms = -diff * 1000.0,
                        suppressed,
                        "重複音声フレームの先頭をトリム"
                    );
                }
                return (&slice[skip_frames * channels..], 0);
            }
            self.clear_backward_discontinuity_candidate();
            if diff > AUDIO_FORWARD_GAP_THRESHOLD_SECONDS {
                self.last_pushed_end_pts = Some(frame_end);
                if diff <= AUDIO_FORWARD_GAP_MAX_SECONDS {
                    let delta_ns = (diff * 1e9).round() as i64;
                    if let Some(suppressed) = self.gap_log.check(now) {
                        tracing::warn!(
                            target: "yb_av_sync",
                            last_end,
                            frame_start = start,
                            gap_seconds = diff,
                            delta_ns,
                            applied = true,
                            suppressed,
                            "音声 PTS 前方ギャップを検出し消費境界クロック補正へ予約"
                        );
                    }
                    return (slice, delta_ns);
                }
                if let Some(suppressed) = self.gap_log.check(now) {
                    tracing::warn!(
                        target: "yb_av_sync",
                        last_end,
                        frame_start = start,
                        gap_seconds = diff,
                        applied = false,
                        suppressed,
                        "上限超過の音声 PTS 前方ギャップ補正を抑止"
                    );
                }
                return (slice, 0);
            }
        }
        self.clear_backward_discontinuity_candidate();
        self.last_pushed_end_pts = Some(frame_end);
        (slice, 0)
    }
}

fn push_audio_chunk_with_jump(
    buffer: &StreamingPcmBuffer,
    chunk: &[f32],
    gap_delta_ns: i64,
    deferred_delta_ns: &mut i64,
    cancel: &AtomicBool,
    output_blocked: &AtomicBool,
) -> Result<(), YtbError> {
    let total_delta_ns = deferred_delta_ns.saturating_add(gap_delta_ns);
    if total_delta_ns != 0 {
        let boundary = buffer.produced_frames();
        if buffer.push_clock_jump(boundary, total_delta_ns) {
            *deferred_delta_ns = 0;
        } else {
            *deferred_delta_ns = total_delta_ns;
        }
    }
    if buffer
        .push_samples(chunk, || {
            cancel.load(Ordering::Acquire) || output_blocked.load(Ordering::Acquire)
        })
        .is_err()
    {
        if cancel.load(Ordering::Acquire) || output_blocked.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(YtbError::InvalidInput(
                "streaming PCM キューへの書き込みに失敗しました".to_string(),
            ))
        }
    } else {
        Ok(())
    }
}

fn normalized_audio_pts_seconds(decoded: &Audio, core: &AudioDecoderCore) -> Option<AudioFramePts> {
    let pts = decoded.timestamp().or_else(|| decoded.pts())?;
    if let Some(anchor) = &core.live_pts_anchor {
        let raw_pts_seconds = pts as f64 * f64::from(core.stream_time_base);
        anchor
            .normalize(raw_pts_seconds)
            .map(|(epoch, seconds)| AudioFramePts {
                epoch: Some(epoch),
                seconds,
            })
    } else {
        Some(AudioFramePts {
            epoch: None,
            seconds: normalized_pts_seconds(pts, core.stream_time_base, core.pts_origin_seconds),
        })
    }
}

fn normalized_pts_seconds(pts: i64, time_base: ffmpeg::Rational, pts_origin_seconds: f64) -> f64 {
    pts as f64 * f64::from(time_base) - pts_origin_seconds
}

// audio decoder は demuxer が返す ordered packet stream だけを消費する。
// Input の seek / reconnect は demux 層の責務であり、この層では保持しない。

const MAX_CONSECUTIVE_INVALID_DATA: u32 = 8;

struct AudioDecodeError {
    error: YtbError,
    is_invalid_data: bool,
}

impl AudioDecodeError {
    fn from_ffmpeg(error: ffmpeg::Error) -> Self {
        let is_invalid_data = matches!(error, ffmpeg::Error::InvalidData);
        Self {
            error: YtbError::from(error),
            is_invalid_data,
        }
    }

    fn from_ytb(error: YtbError) -> Self {
        Self {
            error,
            is_invalid_data: false,
        }
    }
}

type AudioChunkSink<'a> = dyn FnMut(&[f32], i64, &mut i64) -> Result<(), YtbError> + 'a;

fn drain_decoder(
    core: &mut AudioDecoderCore,
    trim: &mut AudioTrimState,
    continuity: &mut AudioPtsContinuityState,
    output: &mut AudioChunkSink<'_>,
) -> Result<bool, AudioDecodeError> {
    let mut produced_frame = false;
    loop {
        match core.decoder.receive_frame(&mut core.decoded_frame) {
            Ok(()) => {
                if core.decoded_frame.samples() == 0 {
                    continue;
                }
                let frame_rate = if core.decoded_frame.rate() == 0 {
                    core.input_rate
                } else {
                    core.decoded_frame.rate()
                };
                if core.decoded_frame.rate() == 0 {
                    core.decoded_frame.set_rate(frame_rate);
                }
                let frame_channels = core.decoded_frame.channels();
                if frame_channels == 0 {
                    return Err(AudioDecodeError::from_ytb(YtbError::InvalidInput(
                        "音声フレームのチャンネル数が不正です".to_string(),
                    )));
                }
                let frame_layout = core.decoded_frame.channel_layout();
                let needs_front_extraction =
                    input_layout_needs_front_extraction(frame_layout, frame_channels);
                let effective_input_layout = if needs_front_extraction {
                    ChannelLayout::STEREO
                } else if !frame_layout.is_empty() {
                    frame_layout
                } else {
                    ChannelLayout::default(i32::from(frame_channels))
                };
                let frame_format = core.decoded_frame.format();
                rebuild_resampler_if_needed(
                    core,
                    frame_format,
                    effective_input_layout,
                    frame_rate,
                    needs_front_extraction,
                    trim.reached_target,
                    continuity,
                    output,
                )
                .map_err(AudioDecodeError::from_ytb)?;
                if core.extract_front_channels {
                    let extracted = extract_front_channel_frame(&core.decoded_frame)
                        .map_err(AudioDecodeError::from_ytb)?;
                    resample_frame_into(&extracted, core).map_err(AudioDecodeError::from_ytb)?;
                    let slice = converted_frame_slice(&core.converted_frame, core.output_spec);
                    let (trimmed, effective_start) =
                        trim.trim_slice_with_pts(&extracted, slice, core);
                    let (checked, gap_delta_ns) = continuity.process_frame(
                        std::time::Instant::now(),
                        effective_start,
                        core.output_spec,
                        trimmed,
                    );
                    if !checked.is_empty() {
                        let mut deferred = continuity.deferred_delta_ns();
                        let res = output(checked, gap_delta_ns, &mut deferred);
                        continuity.set_deferred_delta_ns(deferred);
                        res.map_err(AudioDecodeError::from_ytb)?;
                    }
                } else {
                    if core.decoded_frame.channel_layout().is_empty() {
                        core.decoded_frame.set_channel_layout(core.input_layout);
                    }
                    resample_decoded_in_place(core).map_err(AudioDecodeError::from_ytb)?;
                    let slice = converted_frame_slice(&core.converted_frame, core.output_spec);
                    let (trimmed, effective_start) =
                        trim.trim_slice_with_pts(&core.decoded_frame, slice, core);
                    let (checked, gap_delta_ns) = continuity.process_frame(
                        std::time::Instant::now(),
                        effective_start,
                        core.output_spec,
                        trimmed,
                    );
                    if !checked.is_empty() {
                        let mut deferred = continuity.deferred_delta_ns();
                        let res = output(checked, gap_delta_ns, &mut deferred);
                        continuity.set_deferred_delta_ns(deferred);
                        res.map_err(AudioDecodeError::from_ytb)?;
                    }
                }
                produced_frame = true;
            }
            Err(ffmpeg::Error::Eof) => return Ok(produced_frame),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(produced_frame)
            }
            Err(error) => return Err(AudioDecodeError::from_ffmpeg(error)),
        }
    }
}

/// レイアウトを持たない多チャンネル入力から FL/FR 相当の先頭 2ch だけを抽出する。
/// 空レイアウトの planar フレームは ffmpeg-next の plane API がチャンネル数を得られないため、
/// 元フレームの extended_data だけを unsafe で参照し、新規確保した 2ch フレームへコピーする。
/// コンテナ宣言値ではなく実フレームの ch_layout.nb_channels と linesize を使って境界を検査する。
fn extract_front_channel_frame(decoded: &Audio) -> Result<Audio, YtbError> {
    if decoded.samples() == 0 {
        return Err(YtbError::InvalidInput(
            "空の音声フレームを stereo へ抽出できません".into(),
        ));
    }
    let sample_bytes = decoded.format().bytes();
    if sample_bytes == 0 {
        return Err(YtbError::InvalidInput(
            "レイアウト不明な音声 sample format を stereo へ抽出できません".into(),
        ));
    }
    let samples = decoded.samples();
    let channel_bytes = samples.checked_mul(sample_bytes).ok_or_else(|| {
        YtbError::InvalidInput("音声フレームの byte 数が usize に収まりません".into())
    })?;
    let mut extracted = Audio::new(decoded.format(), samples, ChannelLayout::STEREO);
    extracted.set_rate(decoded.rate());
    extracted.set_pts(decoded.timestamp().or_else(|| decoded.pts()));

    // SAFETY: `decoded.as_ptr()`・`extended_data`・各 plane ポインタの非 null をすべて検証し、
    // 実フレームの `ch_layout.nb_channels` と `linesize[0]` でバイト境界を確認したうえで
    // 寿命が `decoded` に束縛される読み取り専用スライスを `from_raw_parts` で参照する。
    unsafe {
        let source_frame = decoded.as_ptr();
        if source_frame.is_null() {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームの参照が不正です".into(),
            ));
        }
        let frame_channels = usize::try_from((*source_frame).ch_layout.nb_channels).unwrap_or(0);
        if frame_channels == 0 {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームのチャンネル数が不正です".into(),
            ));
        }
        let linesize = usize::try_from((*source_frame).linesize[0]).unwrap_or(0);
        let source_data = (*source_frame).extended_data;
        if source_data.is_null() {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームの extended_data が不正です".into(),
            ));
        }

        if decoded.is_packed() {
            let frame_stride = frame_channels.checked_mul(sample_bytes).ok_or_else(|| {
                YtbError::InvalidInput("音声フレームの stride が usize に収まりません".into())
            })?;
            let source_len = samples.checked_mul(frame_stride).ok_or_else(|| {
                YtbError::InvalidInput("音声フレームの byte 数が usize に収まりません".into())
            })?;
            if linesize < source_len {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な packed 音声の linesize が不足しています".into(),
                ));
            }
            let plane = *source_data;
            if plane.is_null() {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な packed 音声の plane が不正です".into(),
                ));
            }
            let source = std::slice::from_raw_parts(plane, source_len);
            let destination = extracted.data_mut(0);
            for sample_index in 0..samples {
                let source_offset = sample_index * frame_stride;
                let destination_offset = sample_index * 2 * sample_bytes;
                for output_channel in 0..2 {
                    let input_channel = if frame_channels == 1 {
                        0
                    } else {
                        output_channel
                    };
                    let input_offset = source_offset + input_channel * sample_bytes;
                    let output_offset = destination_offset + output_channel * sample_bytes;
                    destination[output_offset..output_offset + sample_bytes]
                        .copy_from_slice(&source[input_offset..input_offset + sample_bytes]);
                }
            }
        } else {
            if linesize < channel_bytes {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な planar 音声の linesize が不足しています".into(),
                ));
            }
            for output_channel in 0..2 {
                let input_channel = if frame_channels == 1 {
                    0
                } else {
                    output_channel
                };
                let plane = *source_data.add(input_channel);
                if plane.is_null() {
                    return Err(YtbError::InvalidInput(
                        "レイアウト不明な planar 音声の plane が不足しています".into(),
                    ));
                }
                let source = std::slice::from_raw_parts(plane, channel_bytes);
                extracted.data_mut(output_channel)[..channel_bytes].copy_from_slice(source);
            }
        }
    }
    Ok(extracted)
}

fn ensure_converted_capacity(
    converted_frame: &mut Audio,
    converted_capacity: &mut usize,
    output_layout: ChannelLayout,
    required: usize,
) {
    if *converted_capacity < required {
        *converted_frame = Audio::new(Sample::F32(SampleType::Packed), required, output_layout);
        *converted_capacity = required;
    } else {
        converted_frame.set_samples(*converted_capacity);
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_resampler_if_needed(
    core: &mut AudioDecoderCore,
    frame_format: Sample,
    effective_input_layout: ChannelLayout,
    frame_rate: u32,
    needs_front_extraction: bool,
    flush_old: bool,
    continuity: &mut AudioPtsContinuityState,
    output: &mut AudioChunkSink<'_>,
) -> Result<bool, YtbError> {
    if frame_format == core.input_format
        && effective_input_layout == core.input_layout
        && frame_rate == core.input_rate
    {
        core.extract_front_channels = needs_front_extraction;
        return Ok(false);
    }
    let new_resampler = ffmpeg::software::resampler(
        (frame_format, effective_input_layout, frame_rate),
        (
            Sample::F32(SampleType::Packed),
            core.output_layout,
            core.output_spec.sample_rate,
        ),
    )?;
    if flush_old {
        flush_resampler(core, &mut |chunk| {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut deferred = continuity.deferred_delta_ns();
            let res = output(chunk, 0, &mut deferred);
            continuity.set_deferred_delta_ns(deferred);
            res
        })?;
    }
    tracing::info!(
        target: "yb_av_sync",
        old_format = ?core.input_format,
        new_format = ?frame_format,
        old_channels = core.input_layout.channels(),
        new_channels = effective_input_layout.channels(),
        old_rate = core.input_rate,
        new_rate = frame_rate,
        "音声入力仕様変化を検出しリサンプラを再構築"
    );
    core.resampler = new_resampler;
    core.input_format = frame_format;
    core.input_layout = effective_input_layout;
    core.input_rate = frame_rate;
    core.extract_front_channels = needs_front_extraction;
    Ok(true)
}

fn resample_frame_into(decoded: &Audio, core: &mut AudioDecoderCore) -> Result<(), YtbError> {
    if decoded.samples() == 0 {
        core.converted_frame.set_samples(0);
        return Ok(());
    }
    let scaled = decoded.samples() as u64 * u64::from(core.output_spec.sample_rate)
        / u64::from(core.input_rate.max(1));
    let capacity = usize::try_from(scaled)
        .map_err(|_| YtbError::InvalidInput("音声フレーム数が usize に収まりません".into()))?
        .saturating_add(128);
    ensure_converted_capacity(
        &mut core.converted_frame,
        &mut core.converted_capacity,
        core.output_layout,
        capacity,
    );
    core.resampler.run(decoded, &mut core.converted_frame)?;
    Ok(())
}

fn resample_decoded_in_place(core: &mut AudioDecoderCore) -> Result<(), YtbError> {
    if core.decoded_frame.samples() == 0 {
        core.converted_frame.set_samples(0);
        return Ok(());
    }
    let scaled = core.decoded_frame.samples() as u64 * u64::from(core.output_spec.sample_rate)
        / u64::from(core.input_rate.max(1));
    let capacity = usize::try_from(scaled)
        .map_err(|_| YtbError::InvalidInput("音声フレーム数が usize に収まりません".into()))?
        .saturating_add(128);
    ensure_converted_capacity(
        &mut core.converted_frame,
        &mut core.converted_capacity,
        core.output_layout,
        capacity,
    );
    core.resampler
        .run(&core.decoded_frame, &mut core.converted_frame)?;
    Ok(())
}

fn flush_resampler(
    core: &mut AudioDecoderCore,
    output: &mut dyn FnMut(&[f32]) -> Result<(), YtbError>,
) -> Result<(), YtbError> {
    for _ in 0..16 {
        let pending = core
            .resampler
            .delay()
            .map(|delay| delay.output)
            .unwrap_or(0);
        if pending <= 0 {
            break;
        }
        let capacity = usize::try_from(pending)
            .map_err(|_| YtbError::InvalidInput("resampler 遅延が usize に収まりません".into()))?
            .saturating_add(128);
        ensure_converted_capacity(
            &mut core.converted_frame,
            &mut core.converted_capacity,
            core.output_layout,
            capacity,
        );
        core.resampler.flush(&mut core.converted_frame)?;
        if core.converted_frame.samples() == 0 {
            break;
        }
        let slice = converted_frame_slice(&core.converted_frame, core.output_spec);
        if !slice.is_empty() {
            output(slice)?;
        }
    }
    Ok(())
}

fn converted_frame_slice(frame: &Audio, spec: AudioSpec) -> &[f32] {
    let frames = frame.samples();
    let values = frames * usize::from(spec.channels);
    if values == 0 {
        &[]
    } else {
        &frame.plane::<f32>(0)[..values]
    }
}

struct StreamingDecodeTask {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<()>,
    finished: mpsc::Receiver<()>,
}

struct AudioFinishNotifier(mpsc::SyncSender<()>);

impl Drop for AudioFinishNotifier {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// 音声 URL を逐次 demux/decode し、有界 PCM キューへ供給するハンドル。
pub struct StreamingAudioDecodeHandle {
    demuxer: Arc<SharedPacketDemuxer>,
    packet_stream: Arc<DemuxPacketStream>,
    output_spec: AudioSpec,
    duration_seconds: f64,
    buffer: Arc<StreamingPcmBuffer>,
    output_blocked: Arc<AtomicBool>,
    task: Mutex<Option<StreamingDecodeTask>>,
    operation: Mutex<()>,
    stopped: AtomicBool,
}

impl StreamingAudioDecodeHandle {
    /// 入力を開いて音声 decoder 準備まで同期検証し、最初の decode スレッドを開始する。
    pub fn start(
        input: MediaInput,
        output_spec: AudioSpec,
        start_seconds: f64,
    ) -> Result<Self, YtbError> {
        Self::start_with_cancel(input, output_spec, start_seconds, None)
    }

    pub fn start_with_cancel(
        input: MediaInput,
        output_spec: AudioSpec,
        start_seconds: f64,
        external_cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, YtbError> {
        Self::start_with_cancel_and_capacity(
            input,
            output_spec,
            start_seconds,
            external_cancel,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
    }

    pub fn start_with_cancel_and_capacity(
        input: MediaInput,
        output_spec: AudioSpec,
        start_seconds: f64,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            external_cancel,
            forward_capacity_bytes,
            false,
            true,
        )?;
        let stream = opened.audio.ok_or(ffmpeg::Error::StreamNotFound)?;
        if start_seconds > 0.0 {
            opened.demuxer.seek(start_seconds)?;
        }
        Self::start_shared(
            opened.demuxer,
            stream,
            output_spec,
            start_seconds,
            opened.duration_seconds,
            None,
        )
    }

    /// 既存 demuxer の音声ストリームへ decoder worker を接続する。
    /// 同一 URL の映像・音声はこのコンストラクタで 1 本の Input を共有する。
    pub fn start_shared(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        output_spec: AudioSpec,
        start_seconds: f64,
        duration_seconds: f64,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .audio_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let context_decoder =
            ffmpeg::codec::context::Context::from_parameters(stream.parameters.clone())?;
        let decoder = context_decoder.decoder().audio()?;
        let live_pts_anchor = demuxer.live_pts_anchor();
        let is_live = live_pts_anchor.is_some();
        let prepared = PreparedAudioDecoder::new(
            decoder,
            output_spec,
            stream.time_base,
            pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
            live_pts_anchor,
        )?;
        let output_spec = prepared.core.output_spec;
        let duration_seconds = if is_live {
            0.0
        } else if duration_seconds > 0.0 {
            duration_seconds
        } else if stream.duration > 0 {
            stream.duration as f64 * f64::from(stream.time_base)
        } else {
            0.0
        };
        let buffer = Arc::new(StreamingPcmBuffer::new(
            output_spec,
            STREAMING_PCM_CAPACITY_SECONDS,
        ));
        if let Some(anchor) = &prepared.core.live_pts_anchor {
            anchor.attach_pending_audio_jump_ns(buffer.pending_clock_jump_ns_handle());
        }
        let output_blocked = Arc::new(AtomicBool::new(start_seconds > 0.0));
        let handle = Self {
            demuxer,
            packet_stream,
            output_spec,
            duration_seconds,
            buffer,
            output_blocked,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
        };
        handle.spawn_prepared_decoder(prepared, start_seconds);
        Ok(handle)
    }

    pub fn output_spec(&self) -> AudioSpec {
        self.output_spec
    }

    pub fn duration_seconds(&self) -> f64 {
        self.duration_seconds
    }

    pub fn buffer(&self) -> Arc<StreamingPcmBuffer> {
        Arc::clone(&self.buffer)
    }

    pub fn seek(&self, seconds: f64) -> Result<(), YtbError> {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        self.prepare_seek_buffers();
        match self.demuxer.seek(seconds) {
            Ok(_) => Ok(()),
            Err(error) => {
                self.buffer.set_error(error.to_string());
                Err(error)
            }
        }
    }

    /// 同一 demuxer を映像側が既に seek 済みの場合の音声側状態更新。
    /// demux queue には映像側 seek が broadcast 済みなので、ここでは再 seek しない。
    pub fn seek_on_shared_demuxer(&self) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if !self.stopped.load(Ordering::Acquire) {
            self.prepare_seek_buffers();
        }
    }

    fn prepare_seek_buffers(&self) {
        self.output_blocked.store(true, Ordering::SeqCst);
        self.buffer.wake_waiters();
        self.buffer.clear();
    }

    /// ライブ最新位置復帰に先立ち、出力を遮断して PCM バッファを破棄する。
    pub fn prepare_live_jump_buffers(&self) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if !self.stopped.load(Ordering::Acquire) {
            self.prepare_seek_buffers();
        }
    }

    /// 音声専用 demuxer（split DASH 等）をライブ最新位置へ再接続する。
    /// 失敗時は `buffer.set_error` を立てず、呼び出し側のフォールバックまたは復旧に委ねる。
    pub fn jump_to_live(&self, jump_id: u64, target_master_seconds: f64) -> Result<u64, YtbError> {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput(
                "audio decoder は停止済みです".to_string(),
            ));
        }
        self.demuxer.jump_to_live(jump_id, target_master_seconds)
    }

    /// split DASH で映像・音声のライブ復帰を並列・2 相コミットで揃えるための準備呼び出し。
    pub fn prepare_live_jump_demuxer(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
    ) -> Result<PreparedLiveJump, YtbError> {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput(
                "audio decoder は停止済みです".to_string(),
            ));
        }
        self.demuxer
            .prepare_live_jump(jump_id, target_master_seconds)
    }

    /// ライブ復帰失敗時にフォールバックせず既存パイプラインへ戻すため出力遮断を解除する。
    pub fn restore_after_failed_live_jump(&self) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if !self.stopped.load(Ordering::Acquire) {
            self.output_blocked.store(false, Ordering::Release);
        }
    }

    pub(crate) fn demuxer_ptr(&self) -> *const SharedPacketDemuxer {
        Arc::as_ptr(&self.demuxer)
    }

    /// ブロッキング `join()` を行わずにデコード・デマクサへ停止シグナルだけを送出する。
    pub fn request_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.output_blocked.store(true, Ordering::SeqCst);
        self.buffer.close();
        if let Some(task) = crate::sync::lock_or_recover(&self.task).as_ref() {
            task.cancel.store(true, Ordering::SeqCst);
        }
        self.packet_stream.close();
        self.buffer.wake_waiters();
        self.demuxer.request_stop();
    }

    pub fn stop(&self) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        self.stopped.store(true, Ordering::Release);
        self.output_blocked.store(true, Ordering::SeqCst);
        self.buffer.close();
        self.stop_task();
        self.buffer.wake_waiters();
    }

    fn spawn_prepared_decoder(&self, prepared: PreparedAudioDecoder, start_seconds: f64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let buffer = Arc::clone(&self.buffer);
            let cancel = Arc::clone(&cancel);
            let packet_stream = Arc::clone(&self.packet_stream);
            let output_blocked = Arc::clone(&self.output_blocked);
            let demux_generation = self.demuxer.generation();
            move || {
                let _finish_notifier = AudioFinishNotifier(finish_sender);
                run_streaming_audio_decoder(
                    prepared,
                    start_seconds,
                    packet_stream,
                    buffer,
                    cancel,
                    output_blocked,
                    demux_generation,
                )
            }
        });
        *crate::sync::lock_or_recover(&self.task) = Some(StreamingDecodeTask {
            cancel,
            join,
            finished,
        });
    }

    fn stop_task(&self) {
        let task = crate::sync::lock_or_recover(&self.task).take();
        if let Some(task) = task {
            task.cancel.store(true, Ordering::SeqCst);
            self.packet_stream.close();
            self.buffer.wake_waiters();
            join_streaming_decode_task(task);
        }
    }
}

impl Drop for StreamingAudioDecodeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn join_streaming_decode_task(task: StreamingDecodeTask) {
    join_streaming_decode_task_with_timeout(task, Duration::from_secs(2));
}

fn join_streaming_decode_task_with_timeout(task: StreamingDecodeTask, timeout: Duration) {
    if task.finished.recv_timeout(timeout).is_ok() {
        let _ = task.join.join();
    } else {
        tracing::warn!(
            ?timeout,
            "audio decoder thread did not stop within timeout; detaching worker thread"
        );
    }
}

fn run_streaming_audio_decoder(
    mut prepared: PreparedAudioDecoder,
    start_seconds: f64,
    packet_stream: Arc<DemuxPacketStream>,
    buffer: Arc<StreamingPcmBuffer>,
    cancel: Arc<AtomicBool>,
    output_blocked: Arc<AtomicBool>,
    demux_generation: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut trim = AudioTrimState::new(start_seconds);
    let mut continuity = AudioPtsContinuityState::new();
    let mut local_generation = demux_generation.load(Ordering::Acquire);
    let mut decoder_eof = false;
    let mut decode_failed = false;
    let mut consecutive_invalid_data = 0u32;
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let event = if decode_failed {
            packet_stream.pop_control_or_wait(&cancel)
        } else {
            packet_stream.pop()
        };
        let Some(event) = event else {
            return;
        };
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let result = match event {
            DemuxEvent::Packet(packet) => {
                if decoder_eof
                    || decode_failed
                    || output_blocked.load(Ordering::Acquire)
                    || local_generation != demux_generation.load(Ordering::Acquire)
                {
                    continue;
                }
                let decode_result = prepared
                    .core
                    .decoder
                    .send_packet(&packet)
                    .map_err(AudioDecodeError::from_ffmpeg)
                    .and_then(|()| {
                        drain_decoder(
                            &mut prepared.core,
                            &mut trim,
                            &mut continuity,
                            &mut |chunk, gap_delta_ns, deferred_delta_ns| {
                                if output_blocked.load(Ordering::Acquire)
                                    || local_generation != demux_generation.load(Ordering::Acquire)
                                {
                                    return Ok(());
                                }
                                push_audio_chunk_with_jump(
                                    &buffer,
                                    chunk,
                                    gap_delta_ns,
                                    deferred_delta_ns,
                                    &cancel,
                                    &output_blocked,
                                )
                            },
                        )
                    });
                if matches!(decode_result, Ok(true)) {
                    consecutive_invalid_data = 0;
                }
                decode_result.map(|_| ())
            }
            DemuxEvent::Seek {
                target_seconds,
                generation,
                cache_leading_frames: _,
            } => {
                prepared.core.decoder.flush();
                trim = AudioTrimState::new(target_seconds);
                continuity.reset();
                local_generation = generation;
                decoder_eof = false;
                decode_failed = false;
                consecutive_invalid_data = 0;
                buffer.clear();
                output_blocked.store(false, Ordering::Release);
                Ok(())
            }
            DemuxEvent::Reconnect {
                discard_before_seconds,
            } => {
                if decode_failed {
                    Ok(())
                } else {
                    prepared.core.decoder.flush();
                    trim = match discard_before_seconds {
                        Some(resume_pts) => {
                            let target = continuity
                                .last_pushed_end_pts()
                                .map_or(resume_pts, |last_end| resume_pts.max(last_end));
                            AudioTrimState::new_strict(target)
                        }
                        None => {
                            // ライブ再接続は共有アンカーが last_master_seconds 基準で切り替わるため、
                            // 旧エポック由来の重複判定基準を持ち越さずリセットする。
                            continuity.reset();
                            AudioTrimState::pass_through()
                        }
                    };
                    decoder_eof = false;
                    output_blocked.store(false, Ordering::Release);
                    Ok(())
                }
            }
            DemuxEvent::LiveJump {
                generation,
                jump_id,
                target_master_seconds,
            } => {
                prepared.core.decoder.flush();
                if let Some(anchor) = &prepared.core.live_pts_anchor {
                    anchor.begin_resync_for_jump(jump_id, Some(target_master_seconds));
                }
                trim = AudioTrimState::new(target_master_seconds);
                continuity.reset();
                local_generation = generation;
                decoder_eof = false;
                decode_failed = false;
                consecutive_invalid_data = 0;
                buffer.clear();
                output_blocked.store(false, Ordering::Release);
                Ok(())
            }
            DemuxEvent::Eof => {
                if decoder_eof || decode_failed {
                    Ok(())
                } else {
                    decoder_eof = true;
                    prepared
                        .core
                        .decoder
                        .send_eof()
                        .map_err(AudioDecodeError::from_ffmpeg)
                        .and_then(|()| {
                            drain_decoder(
                                &mut prepared.core,
                                &mut trim,
                                &mut continuity,
                                &mut |chunk, gap_delta_ns, deferred_delta_ns| {
                                    if output_blocked.load(Ordering::Acquire)
                                        || local_generation
                                            != demux_generation.load(Ordering::Acquire)
                                    {
                                        return Ok(());
                                    }
                                    push_audio_chunk_with_jump(
                                        &buffer,
                                        chunk,
                                        gap_delta_ns,
                                        deferred_delta_ns,
                                        &cancel,
                                        &output_blocked,
                                    )
                                },
                            )
                        })
                        .and_then(|_| {
                            flush_resampler(&mut prepared.core, &mut |chunk| {
                                if output_blocked.load(Ordering::Acquire)
                                    || local_generation != demux_generation.load(Ordering::Acquire)
                                    || chunk.is_empty()
                                {
                                    return Ok(());
                                }
                                if buffer
                                    .push_samples(chunk, || {
                                        cancel.load(Ordering::Acquire)
                                            || output_blocked.load(Ordering::Acquire)
                                    })
                                    .is_err()
                                {
                                    if cancel.load(Ordering::Acquire)
                                        || output_blocked.load(Ordering::Acquire)
                                    {
                                        Ok(())
                                    } else {
                                        Err(YtbError::InvalidInput(
                                            "streaming PCM キューへの書き込みに失敗しました"
                                                .to_string(),
                                        ))
                                    }
                                } else {
                                    Ok(())
                                }
                            })
                            .map_err(AudioDecodeError::from_ytb)
                        })
                        .map(|()| {
                            if !output_blocked.load(Ordering::Acquire)
                                && local_generation == demux_generation.load(Ordering::Acquire)
                            {
                                buffer.set_eof();
                            }
                        })
                }
            }
            DemuxEvent::Error(error) => {
                buffer.set_error(error);
                Ok(())
            }
        };
        if let Err(decode_error) = result {
            if !cancel.load(Ordering::Acquire) {
                if !decoder_eof
                    && decode_error.is_invalid_data
                    && consecutive_invalid_data < MAX_CONSECUTIVE_INVALID_DATA
                {
                    consecutive_invalid_data += 1;
                    prepared.core.decoder.flush();
                    if consecutive_invalid_data == 1 {
                        let sanitized = redact_manifest_error_text(&decode_error.error.to_string());
                        tracing::warn!(
                            stage = "decode",
                            consecutive_invalid_data,
                            error = %sanitized,
                            "audio streaming decoder skipped transient invalid packet"
                        );
                    }
                } else {
                    decode_failed = true;
                    let sanitized = redact_manifest_error_text(&decode_error.error.to_string());
                    if buffer.set_decode_error(sanitized.clone()) {
                        tracing::warn!(
                            stage = "decode",
                            error = %sanitized,
                            "audio streaming decoder failed"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p9e_dec_001_unrepresentable_output_layout_falls_back_to_stereo() {
        let requested = AudioSpec {
            sample_rate: 48_000,
            channels: 9,
        };
        let (_input_layout, output_layout, output_spec) =
            effective_channel_layouts(ChannelLayout::default(2), 2, requested);
        assert_eq!(output_spec.channels, 2);
        assert_eq!(output_layout, ChannelLayout::STEREO);
        assert!(!output_layout.is_empty());
    }

    #[test]
    fn p9e_dec_002_unrepresentable_input_layout_also_uses_safe_stereo_fallback() {
        let requested = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let (input_layout, output_layout, output_spec) =
            effective_channel_layouts(ChannelLayout::default(9), 9, requested);
        assert_eq!(output_spec.channels, 2);
        assert_eq!(input_layout, ChannelLayout::STEREO);
        assert_eq!(output_layout, ChannelLayout::STEREO);
    }

    fn unspecified_layout(channels: i32) -> ChannelLayout {
        // SAFETY: `AVChannelLayout` は C POD 構造体であり全ビット 0 初期化後に
        // `order` と `nb_channels` を設定して `ChannelLayout::from` へ渡すため有効。
        unsafe {
            let mut layout: ffmpeg::ffi::AVChannelLayout = std::mem::zeroed();
            layout.order = ffmpeg::ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC;
            layout.nb_channels = channels;
            ChannelLayout::from(layout)
        }
    }

    #[test]
    fn p9e_dec_003_unspecified_nine_channel_input_extracts_only_front_pair() {
        let layout = unspecified_layout(9);
        assert!(layout.is_empty());
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        let samples = frame.plane_mut::<f32>(0);
        for sample_index in 0..2 {
            for channel in 0..9 {
                samples[sample_index * 9 + channel] = 100.0 + channel as f32;
            }
        }
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        let extracted_samples = extracted.plane::<f32>(0);
        assert_eq!(extracted_samples, &[100.0, 101.0, 100.0, 101.0]);
    }

    #[test]
    fn p9e_dec_004_actual_two_channel_frame_is_copied_within_its_own_stride() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        frame
            .plane_mut::<f32>(0)
            .copy_from_slice(&[10.0, 11.0, 20.0, 21.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 11.0, 20.0, 21.0]);
    }

    #[test]
    fn p9e_dec_005_single_channel_frame_is_duplicated_to_front_pair() {
        let layout = unspecified_layout(1);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        frame.plane_mut::<f32>(0).copy_from_slice(&[10.0, 20.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 10.0, 20.0, 20.0]);
    }

    #[test]
    fn p9e_dec_006_planar_input_copies_only_first_two_planes() {
        let layout = unspecified_layout(9);
        let mut frame = Audio::new(Sample::F32(SampleType::Planar), 2, layout);
        frame.plane_mut::<f32>(0).copy_from_slice(&[10.0, 20.0]);
        frame.plane_mut::<f32>(1).copy_from_slice(&[11.0, 21.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 20.0]);
        assert_eq!(extracted.plane::<f32>(1), &[11.0, 21.0]);
    }

    #[test]
    fn p9e_dec_007_short_packed_linesize_is_rejected_before_slice_creation() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        // SAFETY: `frame` は直前に生成したローカル独占所有の有効な `AVFrame` であり、
        // 境界異常を再現するためテスト用に `linesize[0]` のみ書き換える。
        unsafe {
            (*frame.as_mut_ptr()).linesize[0] = 4;
        }
        assert!(extract_front_channel_frame(&frame).is_err());
    }

    #[test]
    fn p9e_dec_008_best_effort_timestamp_is_preserved() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 1, layout);
        // SAFETY: `frame` は直前に生成したローカル独占所有の有効な `AVFrame` であり、
        // テスト用にスカラーフィールド `best_effort_timestamp` のみ書き換える。
        unsafe {
            (*frame.as_mut_ptr()).best_effort_timestamp = 12_345;
        }
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.pts(), Some(12_345));
    }

    #[test]
    fn jtl_12_live_audio_trim_participates_in_anchor_and_guards_large_negative_spike() {
        let spec = AudioSpec {
            sample_rate: 1000,
            channels: 2,
        };
        let slice = vec![1.0_f32; 200]; // 100 frames = 0.1s

        // 1. ライブ復帰後に映像 IDR (raw PTS=1001.5) がアンカー確定済みのとき、
        //    先行する音声 (raw PTS=1000.0 -> norm=38.5) は target=40.0 までトリムされる
        let anchor = LivePtsAnchor::new(0.0);
        let (_, changed) = anchor.begin_resync_for_jump(1, Some(40.0));
        assert!(changed);
        let (_, video_norm) = anchor.normalize(1001.5).expect("video anchor");
        assert!((video_norm - 40.0).abs() < 1e-6);

        let mut trim = AudioTrimState::new(40.0);
        let (_, pre_audio_norm) = anchor.normalize(1000.0).expect("pre audio");
        assert!(trim
            .trim_slice_at(pre_audio_norm, 0.1, spec, true, &slice)
            .is_empty());
        // 境界をまたぐ音声フレーム (raw PTS=1001.45 -> norm=39.95, 0.05s = 50 frames スキップ)
        let (_, edge_audio_norm) = anchor.normalize(1001.45).expect("edge audio");
        let trimmed = trim.trim_slice_at(edge_audio_norm, 0.1, spec, true, &slice);
        assert_eq!(trimmed.len(), 100, "先頭 0.05s 分だけトリムされること");

        // 2. ライブで 5 秒超の異常負方向 PTS 飛びは長時間無音化せずパススルーへ退避する
        let mut live_guard_trim = AudioTrimState::new(40.0);
        let (_, spike_norm) = anchor.normalize(990.0).expect("spike audio");
        assert_eq!(
            live_guard_trim
                .trim_slice_at(spike_norm, 0.1, spec, true, &slice)
                .len(),
            slice.len()
        );

        // 3. VOD シークでは 5 秒超（例: 8 秒）の GOP 先頭トリムがバイパスされないこと
        let mut vod_trim = AudioTrimState::new(120.0);
        assert!(vod_trim
            .trim_slice_at(112.0, 0.1, spec, false, &slice)
            .is_empty());
    }

    #[test]
    fn i482_aud_01_streaming_audio_skips_transient_invalid_data_and_latches_on_cap() {
        use std::process::Command;
        use std::sync::atomic::AtomicU64;
        use std::time::Instant;

        ffmpeg::init().expect("ffmpeg init");
        let path = std::env::temp_dir().join(format!("ytb-i482-aud01-{}.m4a", std::process::id()));
        let status = Command::new(crate::demux::ffmpeg_executable_for_test())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1.0",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg を実行できること");
        assert!(status.success(), "AAC テストクリップ生成に失敗しました");

        let mut ictx = ffmpeg::format::input(&path).expect("open aac");
        let stream_info = ictx
            .streams()
            .best(ffmpeg::media::Type::Audio)
            .expect("audio stream exists");
        let audio_index = stream_info.index();
        let time_base = stream_info.time_base();
        let decoder = ffmpeg::codec::context::Context::from_parameters(stream_info.parameters())
            .expect("codec ctx")
            .decoder()
            .audio()
            .expect("audio decoder");
        let mut valid_packets = Vec::new();
        for (s, pkt) in ictx.packets() {
            if s.index() == audio_index {
                valid_packets.push(pkt);
            }
        }
        drop(ictx);
        let _ = std::fs::remove_file(&path);
        assert!(valid_packets.len() >= 10);

        let prepared = PreparedAudioDecoder::new(
            decoder,
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            time_base,
            0.0,
            None,
        )
        .expect("prepared audio decoder");

        let packet_stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
        let buffer = Arc::new(StreamingPcmBuffer::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            4.0,
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let output_blocked = Arc::new(AtomicBool::new(false));
        let demux_generation = Arc::new(AtomicU64::new(0));

        let worker = thread::spawn({
            let packet_stream = Arc::clone(&packet_stream);
            let buffer = Arc::clone(&buffer);
            let cancel = Arc::clone(&cancel);
            let output_blocked = Arc::clone(&output_blocked);
            let demux_generation = Arc::clone(&demux_generation);
            move || {
                run_streaming_audio_decoder(
                    prepared,
                    0.0,
                    packet_stream,
                    buffer,
                    cancel,
                    output_blocked,
                    demux_generation,
                )
            }
        });

        let make_corrupt_audio = || ffmpeg::Packet::copy(&[0xFF, 0xFF, 0x00, 0xFE, 0xAA, 0x55]);

        // 1. 正常パケットで PCM 出力開始
        packet_stream.push_packet_for_test(valid_packets[0].clone());
        packet_stream.push_packet_for_test(valid_packets[1].clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.buffered_frames() == 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(buffer.buffered_frames() > 0);
        assert!(buffer.failure().is_none());

        // 2. 破損パケット 3 回 (< 8) -> 正常パケットで継続 & カウンタ 0 リセット
        for _ in 0..3 {
            packet_stream.push_packet_for_test(make_corrupt_audio());
        }
        let before_recovery = buffer.buffered_frames();
        packet_stream.push_packet_for_test(valid_packets[2].clone());
        packet_stream.push_packet_for_test(valid_packets[3].clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.buffered_frames() <= before_recovery && Instant::now() < deadline {
            assert!(buffer.failure().is_none());
            thread::yield_now();
        }
        assert!(buffer.buffered_frames() > before_recovery);

        // 3. さらに破損パケット 7 回 -> リセット済みのため合計 10 回でも継続できる
        for _ in 0..7 {
            packet_stream.push_packet_for_test(make_corrupt_audio());
        }
        let before_second_recovery = buffer.buffered_frames();
        packet_stream.push_packet_for_test(valid_packets[4].clone());
        packet_stream.push_packet_for_test(valid_packets[5].clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.buffered_frames() <= before_second_recovery && Instant::now() < deadline {
            assert!(buffer.failure().is_none());
            thread::yield_now();
        }
        assert!(buffer.buffered_frames() > before_second_recovery);

        // 4. 連続 MAX_CONSECUTIVE_INVALID_DATA + 1 (9 回) で終端ラッチへ遷移
        for _ in 0..=MAX_CONSECUTIVE_INVALID_DATA {
            packet_stream.push_packet_for_test(make_corrupt_audio());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.failure().is_none() && Instant::now() < deadline {
            thread::yield_now();
        }
        let failure = buffer
            .failure()
            .expect("連続 InvalidData 上限超過で終端エラーになること");
        assert_eq!(failure.stage, crate::model::StreamErrorStage::Decode);

        // 終端ラッチ直後（キュー空）に Reconnect を投入し、実際に pop されても
        // decode_failed が解除されないこと、その後に積んだパケットが消費されず
        // バックプレッシャを保持することを確認する。
        let deadline = Instant::now() + Duration::from_secs(2);
        while packet_stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(
            packet_stream.queued_events_len_for_test(),
            0,
            "ラッチ確定時点で破損パケットキューが消費済みであること"
        );
        packet_stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
            discard_before_seconds: None,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while packet_stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(
            packet_stream.queued_events_len_for_test(),
            0,
            "decode_failed 中でも制御イベント Reconnect は pop されて処理されること"
        );
        packet_stream.push_packet_for_test(valid_packets[6].clone());
        packet_stream.push_packet_for_test(valid_packets[7].clone());
        thread::sleep(Duration::from_millis(30));
        assert!(
            packet_stream.queued_events_len_for_test() >= 2,
            "decode_failed 中の Reconnect 後もラッチが維持されパケットが消費されてはならない"
        );

        cancel.store(true, Ordering::Release);
        packet_stream.close();
        worker.join().expect("audio worker join");
    }

    #[test]
    fn audcont_01_overlap_trim_missing_pts_suppression_gap_cap_and_deferred_merge() {
        use std::time::Instant;

        let spec = AudioSpec {
            sample_rate: 1000,
            channels: 2,
        };
        let t0 = Instant::now();
        let mut continuity = AudioPtsContinuityState::new();
        let frame_100ms = vec![1.0_f32; 200]; // 100 frames = 0.100s

        // 1. 初回フレーム採用（10.000 -> 10.100）
        let pts = |seconds| {
            Some(AudioFramePts {
                epoch: None,
                seconds,
            })
        };
        let (out, delta) = continuity.process_frame(t0, pts(10.0), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 10.1).abs() < 1e-9);

        // 2. PTS 確立後の frame_pts == None は素通りさせず破棄する
        let (out, delta) = continuity.process_frame(t0, None, spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);

        // 3. 5 ms 以内の微小重複はそのまま採用
        let (out, delta) = continuity.process_frame(t0, pts(10.096), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 10.196).abs() < 1e-9);

        // 4. 5 ms 超の完全重複（末尾 <= last_end + 5ms）は丸ごと破棄
        let (out, delta) = continuity.process_frame(t0, pts(10.050), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);

        // 5. 5 ms 超の部分重複（10.150..10.250）は先頭 46 frames をトリム
        let (out, delta) = continuity.process_frame(t0, pts(10.150), spec, &frame_100ms);
        assert_eq!(out.len(), (100 - 46) * 2);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 10.250).abs() < 1e-9);

        // 6. 100 ms 超の前方ギャップ（+0.500s）は消費境界補正ナノ秒を返す
        let (out, delta) = continuity.process_frame(t0, pts(10.750), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 500_000_000);
        assert!((continuity.last_pushed_end_pts().unwrap() - 10.850).abs() < 1e-9);

        // 7. 3600 s 超の異常前方ギャップは補正を抑止する（delta = 0）
        let (out, delta) = continuity.process_frame(t0, pts(4000.0), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);

        // 8. new_strict トリム中は frame_pts == None で reached_target へ遷移させず破棄する
        let slice = vec![0.5_f32; 200];
        let mut strict_trim = AudioTrimState::new_strict(20.0);
        let (out, out_pts) = strict_trim.trim_slice_at_opt(None, 0.1, spec, true, &slice);
        assert!(out.is_empty());
        assert!(out_pts.is_none());
        assert!(!strict_trim.reached_target);
        assert!(strict_trim.require_pts);

        let mut strict_zero_trim = AudioTrimState::new_strict(0.0);
        assert!(strict_zero_trim
            .trim_slice_at_opt(None, 0.1, spec, true, &slice)
            .0
            .is_empty());
        assert!(!strict_zero_trim.reached_target);

        // 対照: new(0.0) は PTS 非保有の初期 0.0s トラックを無音化しないよう通過させる
        let mut zero_trim = AudioTrimState::new(0.0);
        let (passed, passed_pts) = zero_trim.trim_slice_at_opt(None, 0.1, spec, false, &slice);
        assert_eq!(passed.len(), slice.len());
        assert!(passed_pts.is_none());
        assert!(zero_trim.reached_target);

        // 9. ジャンプキュー満杯時は deferred_delta_ns へ合算保持される
        let buffer = StreamingPcmBuffer::new(spec, 1.0);
        for i in 0..128_u64 {
            assert!(buffer.push_clock_jump(i, 1_000_000));
        }
        let cancel = AtomicBool::new(false);
        let blocked = AtomicBool::new(false);
        let mut deferred = 10_000_000_i64;
        push_audio_chunk_with_jump(
            &buffer,
            &slice,
            20_000_000,
            &mut deferred,
            &cancel,
            &blocked,
        )
        .expect("push ok");
        assert_eq!(deferred, 30_000_000);
    }

    #[test]
    fn audcont_02_live_epoch_change_resets_continuity_without_dropping_new_audio() {
        use std::time::Instant;

        let spec = AudioSpec {
            sample_rate: 1000,
            channels: 2,
        };
        let t0 = Instant::now();
        let frame_100ms = vec![1.0_f32; 200]; // 100 frames = 0.100s
        let anchor = LivePtsAnchor::new(100.0);
        let mut continuity = AudioPtsContinuityState::new();

        // 旧エポック 0 で PCM 先行分まで押し込み済み（norm = 101.4 -> 101.5）
        let (ep0, norm0) = anchor.normalize(7301.4).expect("ep0");
        assert_eq!(ep0, 0);
        let (out, delta) = continuity.process_frame(
            t0,
            Some(AudioFramePts {
                epoch: Some(ep0),
                seconds: norm0,
            }),
            spec,
            &frame_100ms,
        );
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        continuity.set_deferred_delta_ns(50_000_000);

        // 映像側再アンカー等で新エポック 1（base_master_seconds = 100.0）へ切替
        anchor.update_master_seconds(100.0);
        let (ep1, norm1, resynced) = anchor.resync_if_epoch(ep0, 5.0).expect("ep1");
        assert!(resynced);
        assert_eq!(ep1, 1);

        // 旧エポックの last_pushed_end_pts (101.5) と比較して重複誤破棄されず全量受理される
        let (out, delta) = continuity.process_frame(
            t0,
            Some(AudioFramePts {
                epoch: Some(ep1),
                seconds: norm1,
            }),
            spec,
            &frame_100ms,
        );
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.deferred_delta_ns(), 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 100.1).abs() < 1e-9);
    }

    #[test]
    fn audcont_03_live_backward_discontinuity_passthrough_and_non_regression() {
        use std::time::Instant;

        let spec = AudioSpec {
            sample_rate: 1000,
            channels: 2,
        };
        let t0 = Instant::now();
        let frame_100ms = vec![1.0_f32; 200]; // 100 frames = 0.100s
        let anchor = LivePtsAnchor::new(540.0);
        let (ep0, base_norm) = anchor.normalize(540.0).expect("anchor init");
        assert_eq!(ep0, 0);
        assert!((base_norm - 540.0).abs() < 1e-9);

        let live_pts = |epoch, seconds| {
            Some(AudioFramePts {
                epoch: Some(epoch),
                seconds,
            })
        };
        let vod_pts = |seconds| {
            Some(AudioFramePts {
                epoch: None,
                seconds,
            })
        };

        let mut continuity = AudioPtsContinuityState::new();
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, base_norm), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 540.1).abs() < 1e-9);

        // 1. 単発の後方ジャンプ（-10.0s）は 1 フレーム目では破棄され、次フレームで疑似前方ジャンプを起こさない
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 530.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 540.1).abs() < 1e-9);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 540.1), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 540.2).abs() < 1e-9);

        // 1b. 無関係な大幅後方異常フレームの 2 連続（-10s の直後に -500s、または同位置の重複異常）は
        // フレーム間連続性を満たさないため確定せず、直後の通常フレームで疑似前方ジャンプを起こさない
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 530.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 40.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        assert!((continuity.last_pushed_end_pts().unwrap() - 540.2).abs() < 1e-9);
        // 同一 PTS の重複異常も連続確認とみなさない
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 40.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 540.2), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 0);
        assert!(continuity.pending_backward_pts.is_none());
        assert!((continuity.last_pushed_end_pts().unwrap() - 540.3).abs() < 1e-9);

        // 1c. 単発異常（530.0）に続いて別位置の実ジャンプ先が 2 フレーム連続した場合（510.0 -> 510.1）は
        // 510.0 を候補起点に差し替え、510.1 で確定通過する
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 530.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 510.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 510.1), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 0);
        assert!(continuity.pending_backward_pts.is_none());
        assert!((continuity.last_pushed_end_pts().unwrap() - 510.2).abs() < 1e-9);

        // 1d. PTS 刻みがフレーム長より短い後方ジャンプ（例: 48kHz->24kHz で +21.3ms 刻み / 100ms 長）でも
        // start > prev_start かつ gap <= 100ms を満たすため 2 フレーム目で確定通過する
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 490.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, 490.0213), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 0);
        assert!(continuity.pending_backward_pts.is_none());
        assert!((continuity.last_pushed_end_pts().unwrap() - 490.1213).abs() < 1e-9);

        // 2. 連続した大幅後方ジャンプ（遷移 #3 相当 -30.19s）は 2 フレーム目でパススルーし基準 PTS を更新
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 480.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 480.1), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 480.2).abs() < 1e-9);
        // 3 フレーム目以降は通常連続
        let (out, delta) = continuity.process_frame(t0, live_pts(ep0, 480.2), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 480.3).abs() < 1e-9);

        // 3. 遷移 #2 相当の極端な後方ジャンプ（-71680s）でも同様に通過し、LivePtsAnchor は書き換えない
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, -71169.8), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, -71169.7), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - (-71169.6)).abs() < 1e-9);
        let (anchor_ep, anchor_norm) = anchor.normalize(540.0).expect("anchor unchanged");
        assert_eq!(anchor_ep, ep0);
        assert!((anchor_norm - base_norm).abs() < 1e-9);

        // 4. ライブでも閾値以内（-4.9s）の重複は従来通り破棄され、連続回数もリセットされる
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, -71174.5), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - (-71169.6)).abs() < 1e-9);
        // 間に小さな重複が挟まると直後の大幅後方 1 フレーム目だけでは通過しない
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, -71200.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);

        // 5. 欠落 PTS を挟んだ場合は streak がリセットされる
        let (out, delta) = continuity.process_frame(t0, None, spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0, -71200.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);

        // 5b. 既に streak=1 の状態でエポック切替が起きても streak がリセットされる
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0 + 1, 100.0), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 100.1).abs() < 1e-9);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0 + 1, 50.0), spec, &frame_100ms);
        assert!(out.is_empty());
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 1);
        let (out, delta) =
            continuity.process_frame(t0, live_pts(ep0 + 1, 50.1), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        assert_eq!(continuity.backward_discontinuity_streak, 0);
        assert!((continuity.last_pushed_end_pts().unwrap() - 50.2).abs() < 1e-9);

        // 6. 非ライブ（epoch == None）は連続した大幅後方ジャンプでもパススルーしない
        let mut vod_continuity = AudioPtsContinuityState::new();
        let (out, delta) = vod_continuity.process_frame(t0, vod_pts(540.0), spec, &frame_100ms);
        assert_eq!(out.len(), 200);
        assert_eq!(delta, 0);
        for step in 0..3 {
            let (out, delta) = vod_continuity.process_frame(
                t0,
                vod_pts(500.0 + step as f64 * 0.1),
                spec,
                &frame_100ms,
            );
            assert!(out.is_empty(), "非ライブ step={step} は重複破棄のまま");
            assert_eq!(delta, 0);
        }
        assert!((vod_continuity.last_pushed_end_pts().unwrap() - 540.1).abs() < 1e-9);
    }

    #[test]
    fn audresamp_01_dynamic_resampler_rebuild_handles_rate_channel_format_and_errors() {
        use std::process::Command;

        ffmpeg::init().expect("ffmpeg init");
        let path = std::env::temp_dir().join(format!("ytb-audresamp01-{}.m4a", std::process::id()));
        let status = Command::new(crate::demux::ffmpeg_executable_for_test())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.2",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg を実行できること");
        assert!(status.success(), "AAC テストクリップ生成に失敗しました");

        let ictx = ffmpeg::format::input(&path).expect("open aac");
        let stream_info = ictx
            .streams()
            .best(ffmpeg::media::Type::Audio)
            .expect("audio stream exists");
        let time_base = stream_info.time_base();
        let decoder = ffmpeg::codec::context::Context::from_parameters(stream_info.parameters())
            .expect("codec ctx")
            .decoder()
            .audio()
            .expect("audio decoder");
        drop(ictx);
        let _ = std::fs::remove_file(&path);

        let output_spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let mut prepared = PreparedAudioDecoder::new(decoder, output_spec, time_base, 0.0, None)
            .expect("prepared audio decoder");
        let mut continuity = AudioPtsContinuityState::new();
        let initial_format = prepared.core.input_format;
        let initial_layout = prepared.core.input_layout;
        let initial_rate = prepared.core.input_rate;
        let flushed_samples = std::cell::Cell::new(0usize);
        let mut sink = |chunk: &[f32], _delta: i64, _deferred: &mut i64| {
            flushed_samples.set(flushed_samples.get() + chunk.len());
            Ok(())
        };

        // 1. 同一仕様は再構築しない
        assert!(!rebuild_resampler_if_needed(
            &mut prepared.core,
            initial_format,
            initial_layout,
            initial_rate,
            false,
            true,
            &mut continuity,
            &mut sink,
        )
        .expect("same spec"));

        // 2. サンプルレート変化（48kHz -> 44.1kHz）で再構築して変換できる
        let mut frame_44k = Audio::new(Sample::F32(SampleType::Packed), 441, ChannelLayout::STEREO);
        frame_44k.set_rate(44_100);
        for sample in frame_44k.plane_mut::<f32>(0).iter_mut() {
            *sample = 0.25;
        }
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            frame_44k.format(),
            frame_44k.channel_layout(),
            frame_44k.rate(),
            false,
            false,
            &mut continuity,
            &mut sink,
        )
        .expect("rebuild 44.1k"));
        assert_eq!(
            flushed_samples.get(),
            0,
            "flush_old=false ではフラッシュしないこと"
        );
        assert_eq!(prepared.core.input_rate, 44_100);
        assert_eq!(prepared.core.output_spec, output_spec);
        resample_frame_into(&frame_44k, &mut prepared.core).expect("resample 44.1k");
        let out_44k = converted_frame_slice(&prepared.core.converted_frame, output_spec);
        assert!(!out_44k.is_empty());
        assert!(out_44k.iter().all(|v| v.is_finite()));

        // 3. チャンネル数変化（STEREO -> MONO、44.1kHz -> 48kHz）と flush_old=true のフラッシュ
        let pending_before_flush = prepared
            .core
            .resampler
            .delay()
            .is_some_and(|delay| delay.output > 0);
        assert!(
            pending_before_flush,
            "44.1kHz->48kHz 変換直後はリサンプラ内部に遅延サンプルが残ること"
        );
        let mut frame_mono = Audio::new(Sample::F32(SampleType::Packed), 480, ChannelLayout::MONO);
        frame_mono.set_rate(48_000);
        frame_mono.plane_mut::<f32>(0).fill(0.5);
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            frame_mono.format(),
            frame_mono.channel_layout(),
            frame_mono.rate(),
            false,
            true,
            &mut continuity,
            &mut sink,
        )
        .expect("rebuild mono"));
        assert_eq!(prepared.core.input_layout, ChannelLayout::MONO);
        assert_eq!(prepared.core.input_rate, 48_000);
        assert_eq!(prepared.core.output_spec, output_spec);
        resample_frame_into(&frame_mono, &mut prepared.core).expect("resample mono");
        let out_mono = converted_frame_slice(&prepared.core.converted_frame, output_spec);
        assert_eq!(out_mono.len(), 480 * 2);
        assert!(out_mono.iter().any(|&v| v.abs() > 0.1));
        assert!(out_mono.iter().all(|v| v.is_finite()));
        assert!(
            flushed_samples.get() > 0,
            "flush_old=true 時は旧リサンプラの遅延サンプルが出力されること"
        );

        // 4. サンプル形式＋多チャンネル変化（S16 Packed, 5.1, 48kHz）
        let mut frame_51 = Audio::new(
            Sample::I16(SampleType::Packed),
            256,
            ChannelLayout::_5POINT1,
        );
        frame_51.set_rate(48_000);
        frame_51.plane_mut::<i16>(0).fill(4_000);
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            frame_51.format(),
            frame_51.channel_layout(),
            frame_51.rate(),
            false,
            true,
            &mut continuity,
            &mut sink,
        )
        .expect("rebuild 5.1 i16"));
        assert_eq!(prepared.core.input_format, Sample::I16(SampleType::Packed));
        assert_eq!(prepared.core.input_layout, ChannelLayout::_5POINT1);
        resample_frame_into(&frame_51, &mut prepared.core).expect("resample 5.1 i16");
        let out_51 = converted_frame_slice(&prepared.core.converted_frame, output_spec);
        assert_eq!(out_51.len(), 256 * 2);
        assert!(out_51.iter().any(|&v| v.abs() > 0.01));

        // 5. 未指定 9ch への切替で extract_front_channels が有効化され抽出＋変換できる
        let layout_9ch = unspecified_layout(9);
        let mut frame_9ch = Audio::new(Sample::F32(SampleType::Packed), 64, layout_9ch);
        frame_9ch.set_rate(48_000);
        let data_9ch = frame_9ch.plane_mut::<f32>(0);
        for i in 0..64 {
            for ch in 0..9 {
                data_9ch[i * 9 + ch] = if ch < 2 { 0.25 } else { 0.0 };
            }
        }
        assert!(input_layout_needs_front_extraction(
            frame_9ch.channel_layout(),
            frame_9ch.channels()
        ));
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            frame_9ch.format(),
            ChannelLayout::STEREO,
            frame_9ch.rate(),
            true,
            true,
            &mut continuity,
            &mut sink,
        )
        .expect("rebuild 9ch unspecified"));
        assert!(prepared.core.extract_front_channels);
        let extracted = extract_front_channel_frame(&frame_9ch).expect("extract 9ch");
        resample_frame_into(&extracted, &mut prepared.core).expect("resample 9ch");
        assert_eq!(
            converted_frame_slice(&prepared.core.converted_frame, output_spec).len(),
            64 * 2
        );

        // 6. 不正フォーマットは失敗し、既存の resampler 仕様を破壊しない
        let saved_format = prepared.core.input_format;
        let saved_layout = prepared.core.input_layout;
        let saved_rate = prepared.core.input_rate;
        let saved_extract = prepared.core.extract_front_channels;
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            Sample::None,
            ChannelLayout::MONO,
            44_100,
            false,
            true,
            &mut continuity,
            &mut sink,
        )
        .is_err());
        assert_eq!(prepared.core.input_format, saved_format);
        assert_eq!(prepared.core.input_layout, saved_layout);
        assert_eq!(prepared.core.input_rate, saved_rate);
        assert_eq!(prepared.core.extract_front_channels, saved_extract);

        // 7. flush_old=true で deferred_delta_ns が非 0 の場合もフラッシュ時に渡される
        let mut frame_44k_retry =
            Audio::new(Sample::F32(SampleType::Packed), 441, ChannelLayout::STEREO);
        frame_44k_retry.set_rate(44_100);
        frame_44k_retry.plane_mut::<f32>(0).fill(0.1);
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            frame_44k_retry.format(),
            frame_44k_retry.channel_layout(),
            frame_44k_retry.rate(),
            false,
            false,
            &mut continuity,
            &mut sink,
        )
        .expect("rebuild back to 44.1k"));
        resample_frame_into(&frame_44k_retry, &mut prepared.core).expect("resample 44.1k again");
        continuity.set_deferred_delta_ns(123_456);
        let mut seen_deferred = None;
        let mut deferred_sink = |_chunk: &[f32], delta: i64, deferred: &mut i64| {
            assert_eq!(delta, 0);
            seen_deferred = Some(*deferred);
            *deferred = 0;
            Ok(())
        };
        assert!(rebuild_resampler_if_needed(
            &mut prepared.core,
            Sample::F32(SampleType::Packed),
            ChannelLayout::MONO,
            48_000,
            false,
            true,
            &mut continuity,
            &mut deferred_sink,
        )
        .expect("rebuild with deferred flush"));
        assert_eq!(seen_deferred, Some(123_456));
        assert_eq!(continuity.deferred_delta_ns(), 0);
    }

    #[test]
    fn audresamp_02_drain_decoder_rebuilds_resampler_on_midstream_mpegts_changes() {
        use std::process::Command;

        ffmpeg::init().expect("ffmpeg init");
        let ffmpeg_bin = crate::demux::ffmpeg_executable_for_test();
        let dir = std::env::temp_dir().join(format!("ytb-audresamp02-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        let seg_specs: &[(&str, &str, &str)] = &[
            ("seg0.ts", "48000", "stereo"),
            ("seg1.ts", "44100", "mono"),
            ("seg2.ts", "48000", "5.1"),
            ("seg3.ts", "24000", "stereo"),
        ];
        let build_combined = |out_name: &str, offsets: &[f64]| {
            let mut combined = Vec::new();
            for ((name, rate, layout), offset) in seg_specs.iter().zip(offsets.iter()) {
                let seg_path = dir.join(format!("{out_name}_{name}"));
                let status = Command::new(&ffmpeg_bin)
                    .args([
                        "-y",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        &format!("sine=frequency=440:sample_rate={rate}:duration=0.3"),
                        "-af",
                        &format!("aformat=channel_layouts={layout}"),
                        "-c:a",
                        "aac",
                        "-b:a",
                        "96k",
                        "-output_ts_offset",
                        &format!("{offset:.3}"),
                        "-f",
                        "mpegts",
                    ])
                    .arg(&seg_path)
                    .status()
                    .expect("ffmpeg seg 生成");
                assert!(status.success(), "{name} の生成に失敗しました");
                combined.extend_from_slice(&std::fs::read(&seg_path).expect("read seg"));
            }
            let combined_path = dir.join(out_name);
            std::fs::write(&combined_path, &combined).expect("write combined");
            combined_path
        };

        let run_case = |combined_path: &std::path::Path,
                        live_anchor: Option<Arc<LivePtsAnchor>>| {
            let mut ictx = ffmpeg::format::input(combined_path).expect("open combined.ts");
            let stream = ictx
                .streams()
                .best(ffmpeg::media::Type::Audio)
                .expect("audio stream exists");
            let stream_index = stream.index();
            let time_base = stream.time_base();
            let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                .expect("codec ctx")
                .decoder()
                .audio()
                .expect("audio decoder");
            let output_spec = AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            };
            let mut prepared =
                PreparedAudioDecoder::new(decoder, output_spec, time_base, 0.0, live_anchor)
                    .expect("prepared decoder");
            let mut trim = AudioTrimState::pass_through();
            let mut continuity = AudioPtsContinuityState::new();
            let total_samples = std::cell::Cell::new(0usize);
            let mut spec_samples = std::collections::BTreeMap::<(u32, i32), usize>::new();
            let non_finite = std::cell::Cell::new(0usize);
            let mut sink = |chunk: &[f32], _delta: i64, _deferred: &mut i64| {
                total_samples.set(total_samples.get() + chunk.len());
                non_finite.set(non_finite.get() + chunk.iter().filter(|v| !v.is_finite()).count());
                Ok(())
            };

            for (pkt_stream, packet) in ictx.packets() {
                if pkt_stream.index() != stream_index {
                    continue;
                }
                if prepared.core.decoder.send_packet(&packet).is_err() {
                    continue;
                }
                let before_samples = total_samples.get();
                drain_decoder(&mut prepared.core, &mut trim, &mut continuity, &mut sink)
                    .unwrap_or_else(|e| panic!("drain_decoder failed: {}", e.error));
                let cur_spec = (
                    prepared.core.input_rate,
                    prepared.core.input_layout.channels(),
                );
                *spec_samples.entry(cur_spec).or_insert(0) +=
                    total_samples.get().saturating_sub(before_samples);
            }
            let before_eof = total_samples.get();
            prepared.core.decoder.send_eof().expect("send_eof");
            drain_decoder(&mut prepared.core, &mut trim, &mut continuity, &mut sink)
                .unwrap_or_else(|e| panic!("drain_decoder eof failed: {}", e.error));
            let cur_spec = (
                prepared.core.input_rate,
                prepared.core.input_layout.channels(),
            );
            *spec_samples.entry(cur_spec).or_insert(0) +=
                total_samples.get().saturating_sub(before_eof);
            flush_resampler(&mut prepared.core, &mut |chunk| {
                total_samples.set(total_samples.get() + chunk.len());
                non_finite.set(non_finite.get() + chunk.iter().filter(|v| !v.is_finite()).count());
                Ok(())
            })
            .expect("flush_resampler");
            let total_frames = total_samples.get() / usize::from(output_spec.channels);
            let duration_sec = total_frames as f64 / f64::from(output_spec.sample_rate);
            (duration_sec, spec_samples, non_finite.get())
        };

        // Case A: 連続 PTS で 48k stereo -> 44.1k mono -> 48k 5.1 -> 24k stereo
        let continuous_path = build_combined("continuous.ts", &[0.0, 0.3, 0.6, 0.9]);
        let (dur_a, specs_a, non_finite_a) = run_case(&continuous_path, None);

        // Case B: ライブ配信（anchor あり）で大幅な後方ジャンプ（-10s/-15s）と前方ジャンプ（+20s）を伴う仕様変化
        let reset_pts_path = build_combined("live_jump.ts", &[10.0, 0.0, 20.0, 5.0]);
        let live_anchor = Arc::new(LivePtsAnchor::new(10.0));
        let (dur_b, specs_b, non_finite_b) = run_case(&reset_pts_path, Some(live_anchor));

        let _ = std::fs::remove_dir_all(&dir);

        for (label, dur, spec_samples, non_finite) in [
            ("continuous", dur_a, specs_a, non_finite_a),
            ("live_reset_pts", dur_b, specs_b, non_finite_b),
        ] {
            assert_eq!(non_finite, 0, "{label}: 非有限サンプルが出力されました");
            for expected in [(48_000, 2), (44_100, 1), (48_000, 6), (24_000, 2)] {
                let count = spec_samples.get(&expected).copied().unwrap_or(0);
                assert!(
                    count > 0,
                    "{label}: {expected:?} から音声サンプルが出力されませんでした: {spec_samples:?}"
                );
            }
            assert!(
                dur > 1.0 && dur < 1.5,
                "{label}: 合計再生時間が期待範囲外: {dur:.3}s (spec_samples={spec_samples:?})"
            );
        }
    }
}
