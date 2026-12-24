use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::LivePtsAnchor;
use crate::error::YtbError;
use crate::hdr::VideoColorMetadata;
use crate::model::{AvSyncLogRateLimiter, PlaneBufferPool, TimedYuv420Frame, Yuv420Frame};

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
pub(super) const LIVE_PTS_BACKWARD_JUMP_THRESHOLD_SECONDS: f64 = 1.0;
const LIVE_PTS_BACKWARD_STABILITY_MAX_STEP_SECONDS: f64 = 5.0;

pub(super) const CATCHUP_STAGE1_ENTER_LAG_SECONDS: f64 = 0.15;
pub(super) const CATCHUP_STAGE1_EXIT_LAG_SECONDS: f64 = 0.05;
pub(super) const CATCHUP_STAGE2_ENTER_LAG_SECONDS: f64 = 0.45;
pub(super) const CATCHUP_STAGE2_EXIT_LAG_SECONDS: f64 = 0.10;
pub(super) const CATCHUP_STAGE3_ENTER_LAG_SECONDS: f64 = 1.50;
pub(super) const CATCHUP_STAGE3_STREAK_LIMIT: usize = 3;
pub(in crate::ffmpeg) const CATCHUP_STAGE3_COOLDOWN: std::time::Duration =
    std::time::Duration::from_millis(1500);
pub(super) const CATCHUP_STAGE3_TARGET_LEAD_SECONDS: f64 = 0.50;
pub(in crate::ffmpeg) const CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS: u32 = 8;
pub(in crate::ffmpeg) const CATCHUP_STAGE3_MAX_PACKET_SKIPS: u32 = 360;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ffmpeg) enum CatchupStage {
    Normal = 0,
    SkipOutput = 1,
    DiscardNonRef = 2,
    SkipToKeyframe = 3,
}

#[derive(Debug, Clone, Copy, Default)]
pub(in crate::ffmpeg) struct CatchupGuard {
    pub(in crate::ffmpeg) paused: bool,
    pub(in crate::ffmpeg) cache_leading_frames: bool,
    pub(in crate::ffmpeg) hardware_output_started: bool,
    pub(in crate::ffmpeg) draining_eof: bool,
    pub(in crate::ffmpeg) step_pending: bool,
}

impl CatchupGuard {
    fn forces_normal(self) -> bool {
        self.paused
            || self.cache_leading_frames
            || !self.hardware_output_started
            || self.draining_eof
            || self.step_pending
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ffmpeg) struct CatchupFrameDecision {
    pub(in crate::ffmpeg) stage: CatchupStage,
    pub(in crate::ffmpeg) skip_transfer_and_push: bool,
    pub(in crate::ffmpeg) set_discard_nonref: bool,
    pub(in crate::ffmpeg) enter_stage3: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ffmpeg) enum CatchupPacketDecision {
    SkipPacket,
    DecodeNormal {
        flush_before_decode: bool,
        set_discard_nonref: bool,
        await_keyframe: bool,
    },
}

/// 映像デコーダの 3 段階追いつき制御を行う純粋状態機械。
/// 遷移イベントは Track 0 の最短 5 秒間隔レート制限で診断ログへ記録する。
pub(in crate::ffmpeg) struct VideoCatchupController {
    stage: CatchupStage,
    stage1_consecutive_skips: u32,
    stage3_streak: usize,
    stage3_skipped_packets: u32,
    stage3_accept_any_keyframe: bool,
    last_stage3_at: Option<Instant>,
    log_limiter: AvSyncLogRateLimiter,
}

impl VideoCatchupController {
    pub(in crate::ffmpeg) fn new() -> Self {
        Self {
            stage: CatchupStage::Normal,
            stage1_consecutive_skips: 0,
            stage3_streak: 0,
            stage3_skipped_packets: 0,
            stage3_accept_any_keyframe: false,
            last_stage3_at: None,
            log_limiter: AvSyncLogRateLimiter::default(),
        }
    }

    pub(in crate::ffmpeg) fn stage(&self) -> CatchupStage {
        self.stage
    }

    pub(in crate::ffmpeg) fn is_skipping_to_keyframe(&self) -> bool {
        self.stage == CatchupStage::SkipToKeyframe
    }

    pub(in crate::ffmpeg) fn reset(&mut self, now: Instant, reason: &'static str) {
        let prev = self.stage;
        self.stage = CatchupStage::Normal;
        self.stage1_consecutive_skips = 0;
        self.stage3_streak = 0;
        self.stage3_skipped_packets = 0;
        self.stage3_accept_any_keyframe = false;
        if prev != CatchupStage::Normal {
            self.log_transition(now, prev, CatchupStage::Normal, f64::NAN, reason);
        }
    }

    fn log_transition(
        &mut self,
        now: Instant,
        from: CatchupStage,
        to: CatchupStage,
        lag_seconds: f64,
        reason: &'static str,
    ) {
        if let Some(suppressed) = self.log_limiter.check(now) {
            if to == CatchupStage::Normal {
                tracing::info!(
                    target: "yb_av_sync",
                    from_stage = from as u8,
                    to_stage = to as u8,
                    lag_ms = lag_seconds * 1000.0,
                    reason,
                    suppressed,
                    "映像追いつき制御の段階が遷移"
                );
            } else {
                tracing::warn!(
                    target: "yb_av_sync",
                    from_stage = from as u8,
                    to_stage = to as u8,
                    lag_ms = lag_seconds * 1000.0,
                    reason,
                    suppressed,
                    "映像追いつき制御の段階が遷移"
                );
            }
        }
    }

    fn transition_to(
        &mut self,
        now: Instant,
        next: CatchupStage,
        lag_seconds: f64,
        reason: &'static str,
    ) {
        let prev = self.stage;
        if prev != next {
            self.stage = next;
            self.log_transition(now, prev, next, lag_seconds, reason);
        }
    }

    pub(in crate::ffmpeg) fn observe_frame(
        &mut self,
        now: Instant,
        master_seconds: f64,
        frame_pts_seconds: f64,
        guards: CatchupGuard,
    ) -> CatchupFrameDecision {
        if guards.forces_normal() || !master_seconds.is_finite() || !frame_pts_seconds.is_finite() {
            self.stage1_consecutive_skips = 0;
            self.stage3_streak = 0;
            self.stage3_skipped_packets = 0;
            self.stage3_accept_any_keyframe = false;
            let reason = if guards.paused {
                "paused"
            } else if guards.cache_leading_frames {
                "cache_leading_frames"
            } else if guards.draining_eof {
                "draining_eof"
            } else if guards.step_pending {
                "step_pending"
            } else if !guards.hardware_output_started {
                "awaiting_first_output"
            } else {
                "non_finite_clock"
            };
            self.transition_to(now, CatchupStage::Normal, f64::NAN, reason);
            return CatchupFrameDecision {
                stage: CatchupStage::Normal,
                skip_transfer_and_push: false,
                set_discard_nonref: false,
                enter_stage3: false,
            };
        }

        let lag = master_seconds - frame_pts_seconds;
        if lag > CATCHUP_STAGE3_ENTER_LAG_SECONDS {
            let cooldown_ok = self
                .last_stage3_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= CATCHUP_STAGE3_COOLDOWN);
            if cooldown_ok {
                self.stage3_streak = self.stage3_streak.saturating_add(1);
                if self.stage3_streak >= CATCHUP_STAGE3_STREAK_LIMIT {
                    self.stage3_streak = 0;
                    self.stage1_consecutive_skips = 0;
                    self.stage3_skipped_packets = 0;
                    self.stage3_accept_any_keyframe = false;
                    self.last_stage3_at = Some(now);
                    self.transition_to(
                        now,
                        CatchupStage::SkipToKeyframe,
                        lag,
                        "sustained_high_lag",
                    );
                    return CatchupFrameDecision {
                        stage: CatchupStage::SkipToKeyframe,
                        skip_transfer_and_push: true,
                        set_discard_nonref: false,
                        enter_stage3: true,
                    };
                }
            } else {
                // クールダウン中のフレームは連続カウントへ含めず、解除後の 3 フレーム継続を確認する。
                self.stage3_streak = 0;
            }
        } else {
            self.stage3_streak = 0;
        }

        match self.stage {
            CatchupStage::Normal => {
                if lag > CATCHUP_STAGE2_ENTER_LAG_SECONDS {
                    self.transition_to(now, CatchupStage::DiscardNonRef, lag, "lag_above_stage2");
                } else if lag > CATCHUP_STAGE1_ENTER_LAG_SECONDS {
                    self.transition_to(now, CatchupStage::SkipOutput, lag, "lag_above_stage1");
                }
            }
            CatchupStage::SkipOutput => {
                if lag > CATCHUP_STAGE2_ENTER_LAG_SECONDS {
                    self.transition_to(now, CatchupStage::DiscardNonRef, lag, "lag_above_stage2");
                } else if lag <= CATCHUP_STAGE1_EXIT_LAG_SECONDS {
                    self.stage1_consecutive_skips = 0;
                    self.transition_to(now, CatchupStage::Normal, lag, "lag_recovered_stage1");
                }
            }
            CatchupStage::DiscardNonRef => {
                if lag <= CATCHUP_STAGE1_EXIT_LAG_SECONDS {
                    self.stage1_consecutive_skips = 0;
                    self.transition_to(now, CatchupStage::Normal, lag, "lag_recovered_stage2");
                } else if lag <= CATCHUP_STAGE2_EXIT_LAG_SECONDS {
                    self.transition_to(now, CatchupStage::SkipOutput, lag, "lag_below_stage2_exit");
                }
            }
            CatchupStage::SkipToKeyframe => {
                // `on_packet` 以外でこの状態のままフレーム受信が来た場合は Stage 2 へ戻す。
                self.transition_to(
                    now,
                    CatchupStage::DiscardNonRef,
                    lag,
                    "unexpected_frame_in_stage3",
                );
            }
        }

        let (skip_transfer_and_push, set_discard_nonref) = match self.stage {
            CatchupStage::Normal => (false, false),
            CatchupStage::SkipOutput => {
                let skip = self.consume_skip_budget();
                (skip, false)
            }
            CatchupStage::DiscardNonRef => {
                let skip = self.consume_skip_budget();
                (skip, true)
            }
            CatchupStage::SkipToKeyframe => (true, false),
        };
        CatchupFrameDecision {
            stage: self.stage,
            skip_transfer_and_push,
            set_discard_nonref,
            enter_stage3: false,
        }
    }

    fn consume_skip_budget(&mut self) -> bool {
        if self.stage1_consecutive_skips >= CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS {
            self.stage1_consecutive_skips = 0;
            false
        } else {
            self.stage1_consecutive_skips = self.stage1_consecutive_skips.saturating_add(1);
            true
        }
    }

    pub(in crate::ffmpeg) fn on_packet(
        &mut self,
        now: Instant,
        is_key: bool,
        packet_pts_seconds: Option<f64>,
        master_seconds: f64,
        guards: CatchupGuard,
    ) -> CatchupPacketDecision {
        if self.stage != CatchupStage::SkipToKeyframe {
            return CatchupPacketDecision::DecodeNormal {
                flush_before_decode: false,
                set_discard_nonref: self.stage == CatchupStage::DiscardNonRef,
                await_keyframe: false,
            };
        }
        if guards.forces_normal() || !master_seconds.is_finite() {
            self.stage3_skipped_packets = 0;
            self.stage1_consecutive_skips = 0;
            self.stage3_streak = 0;
            self.stage3_accept_any_keyframe = false;
            self.transition_to(now, CatchupStage::Normal, f64::NAN, "stage3_guard_reset");
            // Stage 3 突入時点で flush・パケット破棄済みのため、非キーフレームからの再開を禁止する。
            return CatchupPacketDecision::DecodeNormal {
                flush_before_decode: true,
                set_discard_nonref: false,
                await_keyframe: !is_key,
            };
        }
        let target_pts = master_seconds - CATCHUP_STAGE3_TARGET_LEAD_SECONDS;
        let keyframe_ready = is_key
            && (self.stage3_accept_any_keyframe
                || packet_pts_seconds.is_none_or(|pts| pts.is_finite() && pts >= target_pts));
        if keyframe_ready {
            let lag = packet_pts_seconds.map_or(f64::NAN, |pts| master_seconds - pts);
            let demote_to_stage2 = self.stage3_accept_any_keyframe;
            self.stage3_skipped_packets = 0;
            self.stage1_consecutive_skips = 0;
            self.stage3_streak = 0;
            self.stage3_accept_any_keyframe = false;
            if demote_to_stage2 {
                self.last_stage3_at = Some(now);
                self.transition_to(
                    now,
                    CatchupStage::DiscardNonRef,
                    lag,
                    "stage3_timeout_keyframe_demote",
                );
                return CatchupPacketDecision::DecodeNormal {
                    flush_before_decode: true,
                    set_discard_nonref: true,
                    await_keyframe: false,
                };
            }
            self.transition_to(now, CatchupStage::Normal, lag, "stage3_keyframe_resume");
            return CatchupPacketDecision::DecodeNormal {
                flush_before_decode: true,
                set_discard_nonref: false,
                await_keyframe: false,
            };
        }
        if self.stage3_skipped_packets >= CATCHUP_STAGE3_MAX_PACKET_SKIPS {
            if is_key {
                // キーフレームが手元にある場合は即座に flush して Stage 2 へ安全に降格する。
                let lag = packet_pts_seconds.map_or(f64::NAN, |pts| master_seconds - pts);
                self.stage3_skipped_packets = 0;
                self.stage1_consecutive_skips = 0;
                self.stage3_streak = 0;
                self.stage3_accept_any_keyframe = false;
                self.last_stage3_at = Some(now);
                self.transition_to(
                    now,
                    CatchupStage::DiscardNonRef,
                    lag,
                    "stage3_keyframe_timeout",
                );
                return CatchupPacketDecision::DecodeNormal {
                    flush_before_decode: true,
                    set_discard_nonref: true,
                    await_keyframe: false,
                };
            }
            if !self.stage3_accept_any_keyframe {
                self.stage3_accept_any_keyframe = true;
                self.last_stage3_at = Some(now);
                let lag = packet_pts_seconds.map_or(f64::NAN, |pts| master_seconds - pts);
                self.log_transition(
                    now,
                    CatchupStage::SkipToKeyframe,
                    CatchupStage::SkipToKeyframe,
                    lag,
                    "stage3_keyframe_timeout_accept_any",
                );
            }
            self.stage3_skipped_packets = self.stage3_skipped_packets.saturating_add(1);
            return CatchupPacketDecision::SkipPacket;
        }
        self.stage3_skipped_packets = self.stage3_skipped_packets.saturating_add(1);
        CatchupPacketDecision::SkipPacket
    }
}

pub(super) fn set_decoder_skip_nonref(
    decoder: &mut ffmpeg::decoder::Video,
    skip_nonref: bool,
    applied_skip_nonref: &mut bool,
) {
    if *applied_skip_nonref == skip_nonref {
        return;
    }
    let discard = if skip_nonref {
        ffmpeg::ffi::AVDiscard::AVDISCARD_NONREF
    } else {
        ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
    };
    // SAFETY: `decoder.as_mut_ptr()` は有効な独占所有 `AVCodecContext*` であり、
    // `skip_frame` の更新は単一デコーダスレッド上でのみ行う。
    unsafe {
        (*decoder.as_mut_ptr()).skip_frame = discard;
    }
    *applied_skip_nonref = skip_nonref;
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LivePtsDiscontinuityState {
    None,
    Forward {
        streak: usize,
    },
    Backward {
        streak: usize,
        last_candidate_raw: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::ffmpeg) enum LivePtsDecision {
    Accept { pts_seconds: f64, flush_queue: bool },
    DropOutlier,
}

pub(in crate::ffmpeg) struct LivePtsResyncTracker {
    anchor: Arc<LivePtsAnchor>,
    last_epoch: u64,
    last_raw_pts: Option<f64>,
    discontinuity: LivePtsDiscontinuityState,
    drop_log: AvSyncLogRateLimiter,
    lag_suppress_log: AvSyncLogRateLimiter,
    resync_log: AvSyncLogRateLimiter,
}

impl LivePtsResyncTracker {
    pub(in crate::ffmpeg) fn new(anchor: Arc<LivePtsAnchor>) -> Self {
        let last_epoch = anchor.epoch();
        Self {
            anchor,
            last_epoch,
            last_raw_pts: None,
            discontinuity: LivePtsDiscontinuityState::None,
            drop_log: AvSyncLogRateLimiter::default(),
            lag_suppress_log: AvSyncLogRateLimiter::default(),
            resync_log: AvSyncLogRateLimiter::default(),
        }
    }

    /// インバンドのライブ `DemuxEvent::Reconnect` を受信した時点で共有アンカーのエポックを進め、
    /// 次フレームの raw PTS を現在の `master_seconds` へ再紐付けする。
    pub(in crate::ffmpeg) fn begin_resync(&mut self) {
        self.last_epoch = self.anchor.begin_resync(None);
        self.last_raw_pts = None;
        self.discontinuity = LivePtsDiscontinuityState::None;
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
        self.last_raw_pts = None;
        self.discontinuity = LivePtsDiscontinuityState::None;
    }

    pub(in crate::ffmpeg) fn normalize_readonly(&self, raw_pts_seconds: f64) -> Option<f64> {
        self.anchor.normalize_readonly(raw_pts_seconds)
    }

    fn resync_and_log(
        &mut self,
        epoch: u64,
        raw_pts_seconds: f64,
        normalized: f64,
        master: f64,
        direction: &'static str,
    ) -> LivePtsDecision {
        let Some((next_epoch, resynced_pts, resynced)) =
            self.anchor.resync_if_epoch(epoch, raw_pts_seconds)
        else {
            if let Some(suppressed) = self.drop_log.check(Instant::now()) {
                tracing::info!(
                    target: "yb_av_sync",
                    direction,
                    raw_pts_seconds,
                    normalized,
                    master,
                    suppressed,
                    "ライブ PTS 再同期失敗のためフレームを破棄"
                );
            }
            return LivePtsDecision::DropOutlier;
        };
        self.last_epoch = next_epoch;
        self.last_raw_pts = Some(raw_pts_seconds);
        self.discontinuity = LivePtsDiscontinuityState::None;
        if let Some(suppressed) = self.resync_log.check(Instant::now()) {
            tracing::warn!(
                target: "yb_av_sync",
                direction,
                raw_pts_seconds,
                normalized,
                master,
                resynced_pts,
                resynced,
                suppressed,
                "ライブ PTS 不連続を再同期"
            );
        }
        LivePtsDecision::Accept {
            pts_seconds: resynced_pts,
            flush_queue: resynced,
        }
    }

    /// ライブフレームの raw PTS（秒）を正規化し、採用・破棄・再同期フラッシュを判定する。
    /// - 非有限値は `DropOutlier` として破棄し、アンカーを汚染しない。
    /// - 負方向乖離（`normalized < master - 5.0`）でも `raw_pts >= last_raw_pts - 1.0` の単調増加時は
    ///   デコード遅延とみなし、再アンカーを抑止して呼び出し側の追いつき制御へ委ねる。
    /// - 真の不連続逆行（`raw_pts - last_raw_pts < -1.0` かつ 3 フレーム安定）および
    ///   正方向飛び（`normalized > master + 5.0` が 3 フレーム継続）のみ共有アンカーを再同期し、
    ///   `Accept { pts_seconds, flush_queue: true }` を返す。
    pub(in crate::ffmpeg) fn normalize_and_check_resync(
        &mut self,
        raw_pts_seconds: f64,
    ) -> LivePtsDecision {
        let Some((epoch, normalized)) = self.anchor.normalize(raw_pts_seconds) else {
            if let Some(suppressed) = self.drop_log.check(Instant::now()) {
                tracing::info!(
                    target: "yb_av_sync",
                    reason = "non_finite_raw_pts",
                    suppressed,
                    "非有限ライブ PTS を破棄"
                );
            }
            return LivePtsDecision::DropOutlier;
        };
        if epoch != self.last_epoch {
            self.last_epoch = epoch;
            self.last_raw_pts = None;
            self.discontinuity = LivePtsDiscontinuityState::None;
        }
        // 消費側（advance_with_offset -> release_pending_delta_ns）と逆順で読むことで、
        // `(旧 master, 減算後 pending = 0)` の torn read を構造的に排除する。
        let pending_audio_jump = self.anchor.pending_audio_jump_seconds();
        let master = self.anchor.master_seconds();
        let backward_delta = normalized - master;
        let forward_delta = normalized - (master + pending_audio_jump);
        if backward_delta < -LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS {
            if let Some(last_raw) = self.last_raw_pts {
                if raw_pts_seconds - last_raw < -LIVE_PTS_BACKWARD_JUMP_THRESHOLD_SECONDS {
                    let streak = match self.discontinuity {
                        LivePtsDiscontinuityState::Backward {
                            streak,
                            last_candidate_raw,
                        } if raw_pts_seconds
                            >= last_candidate_raw - LIVE_PTS_BACKWARD_JUMP_THRESHOLD_SECONDS
                            && raw_pts_seconds - last_candidate_raw
                                <= LIVE_PTS_BACKWARD_STABILITY_MAX_STEP_SECONDS =>
                        {
                            streak + 1
                        }
                        _ => 1,
                    };
                    if streak >= LIVE_PTS_DISCONTINUITY_STREAK_LIMIT {
                        return self.resync_and_log(
                            epoch,
                            raw_pts_seconds,
                            normalized,
                            master,
                            "backward",
                        );
                    }
                    self.discontinuity = LivePtsDiscontinuityState::Backward {
                        streak,
                        last_candidate_raw: raw_pts_seconds,
                    };
                    if let Some(suppressed) = self.drop_log.check(Instant::now()) {
                        tracing::info!(
                            target: "yb_av_sync",
                            reason = "backward_discontinuity_candidate",
                            streak,
                            raw_pts_seconds,
                            last_raw,
                            normalized,
                            master,
                            suppressed,
                            "ライブ PTS 逆行候補を破棄"
                        );
                    }
                    return LivePtsDecision::DropOutlier;
                }
            }
            // 単調増加中の負方向乖離はデコード遅延として再同期を抑止し、Track 1 の追いつき制御へ委譲する。
            self.discontinuity = LivePtsDiscontinuityState::None;
            self.last_raw_pts = Some(raw_pts_seconds);
            if let Some(suppressed) = self.lag_suppress_log.check(Instant::now()) {
                tracing::info!(
                    target: "yb_av_sync",
                    reason = "suppress_resync_decode_lag",
                    raw_pts_seconds,
                    normalized,
                    master,
                    lag_seconds = master - normalized,
                    suppressed,
                    "単調増加中の負方向乖離をデコード遅延と判定し再同期を抑止"
                );
            }
            return LivePtsDecision::Accept {
                pts_seconds: normalized,
                flush_queue: false,
            };
        }
        if forward_delta > LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS {
            let streak = match self.discontinuity {
                LivePtsDiscontinuityState::Forward { streak } => streak + 1,
                _ => 1,
            };
            if streak >= LIVE_PTS_DISCONTINUITY_STREAK_LIMIT {
                return self.resync_and_log(epoch, raw_pts_seconds, normalized, master, "forward");
            }
            self.discontinuity = LivePtsDiscontinuityState::Forward { streak };
            if let Some(suppressed) = self.drop_log.check(Instant::now()) {
                tracing::info!(
                    target: "yb_av_sync",
                    reason = "forward_discontinuity_candidate",
                    streak,
                    raw_pts_seconds,
                    normalized,
                    master,
                    pending_audio_jump,
                    suppressed,
                    "ライブ PTS 前方飛び候補を破棄"
                );
            }
            return LivePtsDecision::DropOutlier;
        }
        self.discontinuity = LivePtsDiscontinuityState::None;
        self.last_raw_pts = Some(raw_pts_seconds);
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
    catchup: &mut VideoCatchupController,
    applied_skip_nonref: &mut bool,
    draining_eof: bool,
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
                                catchup.reset(Instant::now(), "live_resync");
                                set_decoder_skip_nonref(decoder, false, applied_skip_nonref);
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
                if !draining_eof {
                    let master_seconds = shared.master_clock_seconds();
                    let paused = shared.is_playback_paused();
                    let mut guards = CatchupGuard {
                        paused,
                        cache_leading_frames,
                        hardware_output_started: *hardware_output_started,
                        draining_eof: false,
                        step_pending: false,
                    };
                    let might_need_catchup = !paused
                        && !cache_leading_frames
                        && *hardware_output_started
                        && master_seconds.is_finite()
                        && (catchup.stage() != CatchupStage::Normal
                            || master_seconds - pts_seconds > CATCHUP_STAGE1_ENTER_LAG_SECONDS);
                    if might_need_catchup {
                        guards.step_pending = shared.has_step_frame();
                    }
                    let catchup_decision =
                        catchup.observe_frame(Instant::now(), master_seconds, pts_seconds, guards);
                    set_decoder_skip_nonref(
                        decoder,
                        catchup_decision.set_discard_nonref,
                        applied_skip_nonref,
                    );
                    if catchup_decision.skip_transfer_and_push {
                        if frame_metadata != prior_metadata && !cancel.load(Ordering::Acquire) {
                            shared.update_color_metadata_for_generation(frame_metadata, generation);
                        }
                        shared.increment_dropped_frames(1);
                        if catchup_decision.enter_stage3 {
                            // 内部並べ替え・並列デコードの未読フレームを残したまま次パケットを
                            // 送ると EAGAIN による HW ゼロコピー誤脱落を招くため即座に flush する。
                            decoder.flush();
                            #[cfg(windows)]
                            if let Some(zc) = zero_copy.as_mut() {
                                zc.retire_sources_on_flush();
                            }
                            return Ok(produced_frame);
                        }
                        continue;
                    }
                } else if catchup.stage() != CatchupStage::Normal || *applied_skip_nonref {
                    catchup.reset(Instant::now(), "draining_eof");
                    set_decoder_skip_nonref(decoder, false, applied_skip_nonref);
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
