use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::LivePtsAnchor;
use crate::error::YtbError;
use crate::hdr::VideoColorMetadata;
use crate::model::{PlaneBufferPool, TimedYuv420Frame, Yuv420Frame};

use super::super::frame_cache::VideoPlaybackShared;
use super::super::hdr::{
    color_metadata_from_frame, convert_frame_to_yuv420, frame_hdr_side_data, VideoScalerState,
};
#[cfg(windows)]
use super::super::hwdec::ZeroCopyState;
use super::hw_transfer::{
    is_hardware_video_frame, transfer_hardware_frame_reused, HwTransferScratch,
};
use super::VideoDecodeError;

pub(super) struct SkippedRawFrame {
    pub(super) pts_seconds: f64,
    pub(super) metadata: VideoColorMetadata,
    pub(super) decoded: Video,
}

#[derive(Default)]
pub(in crate::ffmpeg) struct SeekEdgeFrame {
    pub(super) latest_skipped: Option<TimedYuv420Frame>,
    pub(super) latest_skipped_raw: Option<SkippedRawFrame>,
    pub(super) pushed_any: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn convert_decoded_video_frame(
    decoded: &mut Video,
    decoder_sar: (u32, u32),
    shared: &VideoPlaybackShared,
    cancel: &AtomicBool,
    scaler_state: &mut Option<VideoScalerState>,
    plane_pool: &Arc<PlaneBufferPool>,
    hw_transfer_frame: &mut HwTransferScratch,
    #[cfg(windows)] zero_copy: &mut Option<ZeroCopyState>,
    force_cpu: bool,
) -> Result<Option<Yuv420Frame>, YtbError> {
    let convert_started = crate::model::perf_stages::start();
    #[cfg(windows)]
    if !force_cpu && !shared.frame_cache_enabled.load(Ordering::Acquire) {
        if let Some(zc) = zero_copy.as_mut() {
            if zc.matches_frame(decoded) {
                // ゼロコピーは AVFrame 所有権を DirectArraySlice 等または D3D12 コピー待機キューへ引き渡すため、
                // 再利用スクラッチから std::mem::replace で安全に切り出す。
                let owned_decoded = std::mem::replace(decoded, Video::empty());
                let res = zc.build_gpu_frame(owned_decoded, decoder_sar, cancel);
                if matches!(res, Ok(Some(_))) {
                    crate::model::perf_stages::record_decode_convert(convert_started, true);
                }
                return res;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (shared, force_cpu);
    }
    {
        let decoded_ref: &Video = if is_hardware_video_frame(decoded) {
            transfer_hardware_frame_reused(decoded, hw_transfer_frame)?;
            hw_transfer_frame.frame()
        } else {
            &*decoded
        };
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let res = convert_frame_to_yuv420(decoded_ref, scaler_state, decoder_sar, Some(plane_pool))
            .map(Some);
        if matches!(res, Ok(Some(_))) {
            crate::model::perf_stages::record_decode_convert(convert_started, false);
        }
        res
    }
}

pub(super) const LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS: f64 = 5.0;
pub(super) const LIVE_PTS_DISCONTINUITY_STREAK_LIMIT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::ffmpeg) enum LivePtsDecision {
    Accept { pts_seconds: f64, flush_queue: bool },
    DropOutlier,
}

pub(in crate::ffmpeg) struct LivePtsResyncTracker {
    anchor: Arc<LivePtsAnchor>,
    last_epoch: u64,
    discontinuity_streak: usize,
}

impl LivePtsResyncTracker {
    pub(in crate::ffmpeg) fn new(anchor: Arc<LivePtsAnchor>) -> Self {
        let last_epoch = anchor.epoch();
        Self {
            anchor,
            last_epoch,
            discontinuity_streak: 0,
        }
    }

    /// インバンドのライブ `DemuxEvent::Reconnect` を受信した時点で共有アンカーのエポックを進め、
    /// 次フレームの raw PTS を現在の `master_seconds` へ再紐付けする。
    pub(in crate::ffmpeg) fn begin_resync(&mut self) {
        self.last_epoch = self.anchor.begin_resync(None);
        self.discontinuity_streak = 0;
    }

    /// 明示的なライブ最新位置復帰（`DemuxEvent::LiveJump`）を受信した時点で、
    /// 同一 `jump_id` につき 1 回だけ共有アンカーを `target_master_seconds` 基準へ再同期する。
    pub(in crate::ffmpeg) fn begin_resync_for_jump(
        &mut self,
        jump_id: u64,
        target_master_seconds: f64,
    ) {
        let (epoch, _) = self
            .anchor
            .begin_resync_for_jump(jump_id, Some(target_master_seconds));
        self.last_epoch = epoch;
        self.discontinuity_streak = 0;
    }

    /// ライブフレームの raw PTS（秒）を正規化し、採用・破棄・再同期フラッシュを判定する。
    /// - 非有限値は `DropOutlier` として破棄し、アンカーを汚染しない。
    /// - 正規化後 PTS と現在の `master_seconds` の乖離が許容閾値（5.0 秒）を超えた
    ///   1〜2 フレーム目の未確定スパイクは FIFO キュー先頭を塞がないよう `DropOutlier` で破棄する。
    /// - 連続 3 フレーム乖離が持続した場合は共有アンカーのエポックを進めて現在の `master_seconds`
    ///   基準へ再アンカーし、`Accept { pts_seconds, flush_queue: true }` を返す。
    pub(in crate::ffmpeg) fn normalize_and_check_resync(
        &mut self,
        raw_pts_seconds: f64,
    ) -> LivePtsDecision {
        let Some((epoch, normalized)) = self.anchor.normalize(raw_pts_seconds) else {
            return LivePtsDecision::DropOutlier;
        };
        if epoch != self.last_epoch {
            self.last_epoch = epoch;
            self.discontinuity_streak = 0;
        }
        let master = self.anchor.master_seconds();
        if (normalized - master).abs() > LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS {
            self.discontinuity_streak += 1;
            if self.discontinuity_streak >= LIVE_PTS_DISCONTINUITY_STREAK_LIMIT {
                let Some((next_epoch, resynced_pts, resynced)) =
                    self.anchor.resync_if_epoch(epoch, raw_pts_seconds)
                else {
                    return LivePtsDecision::DropOutlier;
                };
                self.last_epoch = next_epoch;
                self.discontinuity_streak = 0;
                return LivePtsDecision::Accept {
                    pts_seconds: resynced_pts,
                    flush_queue: resynced,
                };
            }
            return LivePtsDecision::DropOutlier;
        }
        self.discontinuity_streak = 0;
        LivePtsDecision::Accept {
            pts_seconds: normalized,
            flush_queue: false,
        }
    }
}

pub(super) struct VideoDecodeTimeline {
    pub(super) time_base: ffmpeg::Rational,
    pub(super) pts_origin_seconds: f64,
    pub(super) start_seconds: f64,
    pub(super) live_resync: Option<LivePtsResyncTracker>,
}

pub(in crate::ffmpeg) fn record_skipped_seek_frame(
    shared: &VideoPlaybackShared,
    seek_edge: &mut SeekEdgeFrame,
    prior_metadata: VideoColorMetadata,
    frame_metadata: VideoColorMetadata,
    pts_seconds: f64,
    decoded: Video,
    generation: u64,
) {
    if frame_metadata != prior_metadata {
        shared.update_color_metadata_for_generation(frame_metadata, generation);
    }
    seek_edge.latest_skipped = None;
    seek_edge.latest_skipped_raw = Some(SkippedRawFrame {
        pts_seconds,
        metadata: frame_metadata,
        decoded,
    });
}

/// 再利用する `decoded_scratch` の参照カウント済み内部バッファだけをスコープ終了時に確実に解放し、
/// `AVFrame` 本体アロケーションを再利用しつつ D3D11VA サーフェス等の残留保持を防ぐガード。
struct ScratchFrameUnrefGuard<'a>(&'a mut Video);

impl Drop for ScratchFrameUnrefGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.0.as_mut_ptr()` は独占借用中の有効な `AVFrame*` であり、
        // `av_frame_unref` は内部の参照カウント済みバッファだけを解放して `AVFrame` 本体は有効に保つ。
        unsafe {
            ffmpeg::ffi::av_frame_unref(self.0.as_mut_ptr());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn drain_video_frames(
    decoder: &mut ffmpeg::decoder::Video,
    timeline: &mut VideoDecodeTimeline,
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
    scaler_state: &mut Option<VideoScalerState>,
    plane_pool: &Arc<PlaneBufferPool>,
    decoded_scratch: &mut Video,
    hw_transfer_frame: &mut HwTransferScratch,
    #[cfg(windows)] zero_copy: &mut Option<ZeroCopyState>,
    seek_edge: &mut SeekEdgeFrame,
    cache_leading_frames: bool,
    generation: u64,
    reconnect_discard_before_seconds: Option<f64>,
    hardware_output_started: &mut bool,
) -> Result<bool, VideoDecodeError> {
    let mut produced_frame = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(produced_frame);
        }
        let decoded_guard = ScratchFrameUnrefGuard(decoded_scratch);
        let decoded = &mut *decoded_guard.0;
        let receive_started = crate::model::perf_stages::start();
        let receive_result = decoder.receive_frame(decoded);
        match receive_result {
            Ok(()) => {
                crate::model::perf_stages::record_decode_receive(receive_started);
                let Some(raw_pts) = decoded.timestamp().or_else(|| decoded.pts()) else {
                    continue;
                };
                let pts_seconds = if let Some(tracker) = &mut timeline.live_resync {
                    let raw_pts_seconds = raw_pts as f64 * f64::from(timeline.time_base);
                    match tracker.normalize_and_check_resync(raw_pts_seconds) {
                        LivePtsDecision::DropOutlier => continue,
                        LivePtsDecision::Accept {
                            pts_seconds: normalized,
                            flush_queue,
                        } => {
                            if flush_queue {
                                // 不連続再同期時は世代排他付きで古い待機フレームのみを破棄し、
                                // セッション側の error / last_presented を維持しつつ新フレームを即提示する。
                                // LivePtsAnchor のロックは既に解放済みのためロック順序違反は起きない。
                                shared.flush_pending_queue_for_generation(generation);
                                *seek_edge = SeekEdgeFrame::default();
                                timeline.start_seconds = normalized;
                            }
                            normalized
                        }
                    }
                } else {
                    normalized_pts_seconds(raw_pts, timeline.time_base, timeline.pts_origin_seconds)
                };
                if *hardware_output_started || !is_hardware_video_frame(decoded) {
                    produced_frame = true;
                }
                if reconnect_discard_before_seconds
                    .is_some_and(|threshold| pts_seconds <= threshold)
                {
                    continue;
                }
                let prior_metadata = shared.decode_color_metadata();
                let mut frame_metadata = color_metadata_from_frame(decoded, prior_metadata);
                let (mastering, max_cll, max_fall) = frame_hdr_side_data(decoded);
                frame_metadata.merge_side_data(mastering, max_cll, max_fall);
                let frame_duration = if decoded.duration() > 0 {
                    decoded.duration() as f64 * f64::from(timeline.time_base)
                } else {
                    shared.params().frame_interval()
                };
                let decoder_sar = (shared.params().sar_num, shared.params().sar_den);

                let will_skip_before_start = pts_seconds + frame_duration < timeline.start_seconds;
                // 通常シークのスキップ対象 GOP フレームでは GPU コピー・CPU 読み戻し・色変換を行わず、
                // EOF フォールバック用の未変換フレーム 1 枚だけを保持してシーク遅延とロック競合を防ぐ。
                // ただし先行フレームにのみ付随する HDR 輝度情報（MaxCLL 等）が後続表示フレームへ
                // 引き継がれるよう、色メタデータの更新だけは現行世代の共有状態へ反映する。
                if will_skip_before_start && !cache_leading_frames {
                    if !cancel.load(Ordering::Acquire) {
                        let owned_decoded = std::mem::replace(decoded, Video::empty());
                        record_skipped_seek_frame(
                            shared,
                            seek_edge,
                            prior_metadata,
                            frame_metadata,
                            pts_seconds,
                            owned_decoded,
                            generation,
                        );
                    }
                    continue;
                }
                let use_zero_copy_for_frame = {
                    #[cfg(windows)]
                    {
                        zero_copy
                            .as_ref()
                            .is_some_and(|zc| zc.matches_frame(decoded))
                            && !shared.frame_cache_enabled.load(Ordering::Acquire)
                            && !(will_skip_before_start && cache_leading_frames)
                    }
                    #[cfg(not(windows))]
                    {
                        false
                    }
                };
                if use_zero_copy_for_frame
                    && !will_skip_before_start
                    && !wait_for_queue_space(shared, cancel)
                {
                    return Ok(produced_frame);
                }
                let Some(yuv) = convert_decoded_video_frame(
                    decoded,
                    decoder_sar,
                    shared,
                    cancel,
                    scaler_state,
                    plane_pool,
                    hw_transfer_frame,
                    #[cfg(windows)]
                    zero_copy,
                    will_skip_before_start && cache_leading_frames,
                )
                .map_err(VideoDecodeError::from_ytb)?
                else {
                    return Ok(produced_frame);
                };
                // 変換完了時点で参照カウント済みバッファを解放してからキュー待機等へ進む。
                drop(decoded_guard);
                *hardware_output_started = true;
                produced_frame = true;
                if cancel.load(Ordering::Acquire) {
                    return Ok(produced_frame);
                }
                if will_skip_before_start {
                    if frame_metadata != prior_metadata {
                        shared.update_color_metadata_for_generation(frame_metadata, generation);
                    }
                    if cancel.load(Ordering::Acquire) {
                        return Ok(produced_frame);
                    }
                    let timed_frame = TimedYuv420Frame::new(pts_seconds, yuv)
                        .with_transfer_epoch(shared.transfer_epoch());
                    if cache_leading_frames {
                        let params = shared.params();
                        let frame_bytes =
                            usize::try_from(params.width * params.height).unwrap_or(0) * 3 / 2
                                * usize::from(timed_frame.frame.bytes_per_sample());
                        if frame_bytes > 0 {
                            let capacity_frames =
                                shared.cache_capacity_bytes() / frame_bytes.max(1);
                            let window_frames =
                                capacity_frames.saturating_sub(shared.queue_capacity_frames());
                            let window_seconds = window_frames as f64 * params.frame_interval();
                            if pts_seconds >= timeline.start_seconds - window_seconds {
                                if cancel.load(Ordering::Acquire) {
                                    return Ok(produced_frame);
                                }
                                shared.cache_only_frame_for_generation(
                                    timed_frame.clone(),
                                    generation,
                                );
                            }
                        }
                    }
                    seek_edge.latest_skipped = Some(timed_frame);
                    continue;
                }
                if !use_zero_copy_for_frame && !wait_for_queue_space(shared, cancel) {
                    return Ok(produced_frame);
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok(produced_frame);
                }
                let Some(frame_epoch) =
                    shared.assign_decode_frame_metadata_for_generation(frame_metadata, generation)
                else {
                    return Ok(produced_frame);
                };
                let timed_frame =
                    TimedYuv420Frame::new(pts_seconds, yuv).with_transfer_epoch(frame_epoch);
                shared.push_frame_with_metadata_for_generation(
                    timed_frame,
                    frame_metadata,
                    generation,
                );
                seek_edge.pushed_any = true;
                // 最初の表示フレームを投入済みのため、シーク境界用の一時保持を即時解放する。
                seek_edge.latest_skipped = None;
                seek_edge.latest_skipped_raw = None;
            }
            Err(ffmpeg::Error::Eof) => return Ok(produced_frame),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(produced_frame)
            }
            Err(error) => return Err(VideoDecodeError::from_ffmpeg(error)),
        }
    }
}

pub(in crate::ffmpeg) fn normalized_pts_seconds(
    pts: i64,
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
) -> f64 {
    pts as f64 * f64::from(time_base) - pts_origin_seconds
}

pub(super) fn wait_for_queue_space(
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
) -> bool {
    let mut queue = crate::sync::lock_or_recover(&shared.queue);
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        if queue.frames.len() < shared.queue_capacity_frames() {
            return true;
        }
        queue = crate::sync::wait_or_recover(&shared.queue_space_available, queue);
    }
}
