//! 再生コアで共有するデータモデル・フレームキャッシュ・ステージ別計測。
//!
//! `PLAYER_SHARED_MODULES` に属するため上位層やドメイン層を参照しない。
//! 兄弟モジュール間は非循環 DAG（`media` <- `audio`、`frame` <- `playback`、
//! `perf_stages` は独立リーフ）とする。

mod audio;
mod frame;
#[cfg(test)]
mod frame_cache_tests;
mod media;
pub mod perf_stages;
mod playback;
#[cfg(test)]
mod tests;

/// 音量パーセントの上限（%）。UI スライダー・IPC・CLI・音声描画で共有する。
pub const MAX_VOLUME_PERCENT: f64 = 130.0;

pub use audio::{
    AudioSpec, AudioTrack, OutputSampleFormat, StreamingPcmBuffer, StreamingPcmPushError,
};
pub(crate) use frame::yuv420_pixel_format_name;
pub use frame::{
    display_aspect_ratio, normalized_sample_aspect_ratio, GpuVideoFrameHandle, PlaneBuffer,
    PlaneBufferPool, RgbaFrame, TimedYuv420Frame, VideoParams, Yuv420Frame, Yuv420PlaneLayout,
};
pub use media::{
    DemuxReconnectScope, DemuxReconnectSignal, HwDecodeMode, MediaInput, PlaybackStatusBadge,
    StreamErrorStage, StreamFailure, StreamManifest, StreamSource, SubtitleStream,
};
pub use playback::{
    due_frame_tolerance, select_due_frame, select_forward_step_frame, AvSyncLogRateLimiter,
    DueFrameSelection, FrameCache, OverlayAudioDevice, OverlayLang, OverlayLoopMode,
    OverlayQualityOption, OverlaySponsorSegment, OverlaySubTrack, PlaybackControl, SidSelection,
    VideoLagLogEvent, VideoLagLogTracker, AV_SYNC_LOG_INTERVAL, VIDEO_LAG_LOG_THRESHOLD_SECONDS,
};
