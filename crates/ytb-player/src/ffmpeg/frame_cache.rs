use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::demux::LivePtsAnchor;
use crate::hdr::{measure_peak_nits, VideoColorMetadata};
use crate::model::{
    select_due_frame, select_forward_step_frame, FrameCache, StreamErrorStage, StreamFailure,
    TimedYuv420Frame, VideoParams,
};

#[cfg(test)]
use super::{FRAME_CACHE_CAPACITY_BYTES, VIDEO_QUEUE_CAPACITY_CPU};

type FrameArrivalNotify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct PresentedFrame {
    frame: TimedYuv420Frame,
    /// 直近 `take_due_frame()` 提示の壁時計時刻。`clear_for_live_jump()` では暗転回避のため
    /// `frame` を保持しつつ `None` へ戻し、再開直後の枯渇検知遅延を防ぐ。
    presented_at: Option<Instant>,
}

/// decode 済み映像フレームの有界キューと EOF 状態。
pub(super) struct VideoQueueState {
    pub(super) frames: VecDeque<TimedYuv420Frame>,
    frame_metadata: std::collections::HashMap<u64, VideoColorMetadata>,
}

impl VideoQueueState {
    pub(super) fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            frame_metadata: std::collections::HashMap::new(),
        }
    }

    pub(super) fn clear_and_shrink(&mut self) {
        self.frames.clear();
        self.frame_metadata.clear();
        if self.frames.capacity() > 8 {
            self.frames.shrink_to(8);
        }
    }

    pub(super) fn take_metadata_for(
        &mut self,
        frame_id: u64,
        dropped: usize,
    ) -> Option<VideoColorMetadata> {
        let meta = self.frame_metadata.remove(&frame_id);
        if dropped > 0 && !self.frame_metadata.is_empty() {
            self.frame_metadata
                .retain(|id, _| self.frames.iter().any(|f| f.frame_id() == *id));
        }
        meta
    }
}

pub struct VideoPlaybackShared {
    pub(super) queue: Mutex<VideoQueueState>,
    pub(super) queue_space_available: Condvar,
    queue_bytes: AtomicU64,
    pub(super) queue_capacity_frames: AtomicUsize,
    params: VideoParams,
    codec_name: &'static str,
    eof_reached: AtomicBool,
    dropped_frames: AtomicU64,
    error: Mutex<Option<StreamFailure>>,
    frame_cache: Mutex<FrameCache>,
    pub(super) frame_cache_enabled: AtomicBool,
    step_frame: Mutex<Option<TimedYuv420Frame>>,
    last_presented: Mutex<Option<PresentedFrame>>,
    pub(super) color_metadata: Mutex<VideoColorMetadata>,
    decode_color_metadata: Mutex<VideoColorMetadata>,
    pub(super) pixel_format: Mutex<&'static str>,
    pub(super) decode_write: Mutex<u64>,
    last_active_decode_generation: AtomicU64,
    transfer_epoch: AtomicU64,
    decode_transfer_epoch: AtomicU64,
    pub(super) hdr_compute_peak: AtomicBool,
    last_gpu_async_peak_nits: Mutex<Option<(u64, u64, f64)>>,
    pub(super) frame_arrival_notify: Mutex<Option<FrameArrivalNotify>>,
    pub(super) session_state_notify: Mutex<Option<FrameArrivalNotify>>,
    live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    master_clock_bits: AtomicU64,
    playback_paused: AtomicBool,
}

impl VideoPlaybackShared {
    #[cfg(test)]
    pub(super) fn new(params: VideoParams, color_metadata: VideoColorMetadata) -> Self {
        Self::with_cache_capacity(params, color_metadata, FRAME_CACHE_CAPACITY_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn with_cache_capacity(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
    ) -> Self {
        Self::with_frame_capacities(
            params,
            color_metadata,
            cache_capacity_bytes,
            VIDEO_QUEUE_CAPACITY_CPU,
        )
    }

    pub(super) fn with_frame_capacities(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
        queue_capacity_frames: usize,
    ) -> Self {
        Self {
            queue: Mutex::new(VideoQueueState::new()),
            queue_space_available: Condvar::new(),
            queue_bytes: AtomicU64::new(0),
            queue_capacity_frames: AtomicUsize::new(queue_capacity_frames.max(1)),
            params,
            codec_name: "",
            eof_reached: AtomicBool::new(false),
            dropped_frames: AtomicU64::new(0),
            error: Mutex::new(None),
            frame_cache: Mutex::new(FrameCache::new(cache_capacity_bytes)),
            frame_cache_enabled: AtomicBool::new(true),
            step_frame: Mutex::new(None),
            last_presented: Mutex::new(None),
            color_metadata: Mutex::new(color_metadata),
            decode_color_metadata: Mutex::new(color_metadata),
            pixel_format: Mutex::new("yuv420p"),
            decode_write: Mutex::new(0),
            last_active_decode_generation: AtomicU64::new(0),
            transfer_epoch: AtomicU64::new(0),
            decode_transfer_epoch: AtomicU64::new(0),
            hdr_compute_peak: AtomicBool::new(false),
            last_gpu_async_peak_nits: Mutex::new(None),
            frame_arrival_notify: Mutex::new(None),
            session_state_notify: Mutex::new(None),
            live_pts_anchor: None,
            master_clock_bits: AtomicU64::new(f64::NAN.to_bits()),
            playback_paused: AtomicBool::new(false),
        }
    }

    pub(super) fn with_codec_name(mut self, codec_name: &'static str) -> Self {
        self.codec_name = codec_name;
        self
    }

    pub(super) fn with_live_pts_anchor(mut self, anchor: Option<Arc<LivePtsAnchor>>) -> Self {
        self.live_pts_anchor = anchor;
        self
    }

    /// 逆コマ送り用フレームキャッシュへの常時蓄積を有効・無効化する。
    /// 通常再生時は無効にして 16 MiB 相当の未圧縮フレーム常駐を防ぎ、
    /// コマ送り開始時だけオンデマンドで有効化する。
    pub fn set_frame_cache_enabled(&self, enabled: bool) {
        self.frame_cache_enabled.store(enabled, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn is_frame_cache_enabled(&self) -> bool {
        self.frame_cache_enabled.load(Ordering::Acquire)
    }

    /// 逆コマ送り用フレームキャッシュを破棄し、内部バッファ容量も解放する。
    pub fn clear_frame_cache(&self) {
        crate::sync::lock_or_recover(&self.frame_cache).clear();
    }

    /// 逆コマ送り用フレームキャッシュを無効化して破棄し、ゼロコピー経路へ復帰する。
    pub fn disable_and_clear_frame_cache(&self) {
        self.set_frame_cache_enabled(false);
        self.clear_frame_cache();
    }

    /// 未圧縮映像キューの上限枚数を返す。
    pub fn queue_capacity_frames(&self) -> usize {
        self.queue_capacity_frames.load(Ordering::Acquire).max(1)
    }

    /// 未圧縮映像キューの待機スレッドを起床させる。
    pub fn wake_queue_waiters(&self) {
        self.queue_space_available.notify_all();
    }

    pub fn color_metadata(&self) -> VideoColorMetadata {
        *crate::sync::lock_or_recover(&self.color_metadata)
    }

    pub fn ensure_measured_peak_nits(&self, frame: &TimedYuv420Frame) -> Option<f64> {
        if self.hdr_compute_peak() && !frame.frame.is_gpu_zero_copy() {
            let metadata = self.color_metadata();
            return frame
                .measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame.measured_peak_nits()
    }

    /// 伝達特性（`HdrTransfer`）が変化するたびに単調増加するエポックを返す。
    pub fn transfer_epoch(&self) -> u64 {
        self.transfer_epoch.load(Ordering::Acquire)
    }

    /// 連続再生中の GPU ゼロコピー非同期ピーク計測値（`display_peak_nits`）を
    /// 現行デコード世代および伝達特性エポックと紐付けて記録する。
    /// フレーム個別キャッシュ（`exact_for_frame` 専用）とは分離して保持し、
    /// `video-params.measured-peak-nits` 参照時のフォールバックのみに使用する。
    pub fn record_gpu_async_peak_nits(
        &self,
        decode_generation: u64,
        transfer_epoch: u64,
        nits: f64,
    ) {
        if !self.hdr_compute_peak() {
            return;
        }
        let Some(_guard) = self.decode_write_guard(decode_generation) else {
            return;
        };
        if !self.color_metadata().is_hdr() || transfer_epoch != self.transfer_epoch() {
            return;
        }
        *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) =
            Some((decode_generation, transfer_epoch, nits));
    }

    pub fn measured_peak_nits(&self) -> Option<f64> {
        // step_frame / last_presented は短いロック区間で clone して即解放し、
        // decode_write や color_metadata との逆順ロック（AB-BA デッドロック）を防ぐ。
        let step_frame = crate::sync::lock_or_recover(&self.step_frame).clone();
        if let Some(frame) = step_frame {
            return self.ensure_measured_peak_nits(&frame);
        }
        let last_presented = crate::sync::lock_or_recover(&self.last_presented)
            .as_ref()
            .map(|presented| presented.frame.clone());
        if let Some(frame) = last_presented {
            if let Some(peak) = self.ensure_measured_peak_nits(&frame) {
                return Some(peak);
            }
            if self.hdr_compute_peak()
                && frame.frame.is_gpu_zero_copy()
                && self.color_metadata().is_hdr()
            {
                let current_gen = self.decode_generation();
                let current_epoch = self.transfer_epoch();
                if let Some((recorded_gen, recorded_epoch, nits)) =
                    *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits)
                {
                    if recorded_gen == current_gen
                        && recorded_epoch == current_epoch
                        && recorded_epoch == frame.transfer_epoch()
                    {
                        return Some(nits);
                    }
                }
            }
            return None;
        }
        None
    }

    pub fn set_hdr_compute_peak(&self, enabled: bool) {
        self.hdr_compute_peak.store(enabled, Ordering::Release);
        if !enabled {
            *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
        }
    }

    pub fn hdr_compute_peak(&self) -> bool {
        self.hdr_compute_peak.load(Ordering::Acquire)
    }

    pub fn set_frame_arrival_notify(&self, callback: Option<FrameArrivalNotify>) {
        *crate::sync::lock_or_recover(&self.frame_arrival_notify) = callback;
    }

    pub fn set_session_state_notify(&self, callback: Option<FrameArrivalNotify>) {
        *crate::sync::lock_or_recover(&self.session_state_notify) = callback;
    }

    pub(super) fn notify_frame_arrival(&self) {
        let callback = crate::sync::lock_or_recover(&self.frame_arrival_notify).clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub(super) fn notify_session_state(&self) {
        let callback = crate::sync::lock_or_recover(&self.session_state_notify).clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// 表示対象になったフレームだけ HDR ピークを遅延計測し、clone 間キャッシュへ保存する。
    /// GPU ゼロコピーフレームは CPU 平面が空のため、ここでは計測せず窓描画側の `cs_5_0` 計測へ委ねる。
    pub(super) fn prepare_display_frame(&self, frame: TimedYuv420Frame) -> TimedYuv420Frame {
        if self.hdr_compute_peak() && !frame.frame.is_gpu_zero_copy() {
            let metadata = self.color_metadata();
            frame.measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame
    }

    pub(super) fn decode_color_metadata(&self) -> VideoColorMetadata {
        *crate::sync::lock_or_recover(&self.decode_color_metadata)
    }

    pub(super) fn update_color_metadata(&self, metadata: VideoColorMetadata) {
        let decode_transfer_changed = {
            let mut decode_current = crate::sync::lock_or_recover(&self.decode_color_metadata);
            let changed = decode_current.transfer != metadata.transfer;
            *decode_current = metadata;
            changed
        };
        let next_epoch = if decode_transfer_changed {
            self.decode_transfer_epoch.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.decode_transfer_epoch.load(Ordering::Acquire)
        };
        self.apply_presented_frame_metadata(metadata, next_epoch);
    }

    pub(super) fn apply_presented_frame_metadata(
        &self,
        metadata: VideoColorMetadata,
        frame_epoch: u64,
    ) {
        let transfer_changed = {
            let mut current = crate::sync::lock_or_recover(&self.color_metadata);
            let changed = current.transfer != metadata.transfer;
            *current = metadata;
            changed
        };
        let prev_epoch = self.transfer_epoch.swap(frame_epoch, Ordering::AcqRel);
        if transfer_changed || prev_epoch != frame_epoch {
            *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
        }
    }

    /// デコード先行フレーム用の色メタデータと伝達特性エポックを確定する。
    /// キューに残っている旧区間の表示フレームへ先走りしないよう、ここでは表示側
    /// `color_metadata` / `transfer_epoch` を上書きせず、デコード側状態だけを進める。
    pub(super) fn assign_decode_frame_metadata_for_generation(
        &self,
        metadata: VideoColorMetadata,
        generation: u64,
    ) -> Option<u64> {
        let _guard = self.decode_write_guard(generation)?;
        let transfer_changed = {
            let mut decode_current = crate::sync::lock_or_recover(&self.decode_color_metadata);
            let changed = decode_current.transfer != metadata.transfer;
            *decode_current = metadata;
            changed
        };
        let epoch = if transfer_changed {
            self.decode_transfer_epoch.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.decode_transfer_epoch.load(Ordering::Acquire)
        };
        Some(epoch)
    }

    pub(crate) fn decode_generation(&self) -> u64 {
        *crate::sync::lock_or_recover(&self.decode_write)
    }

    pub(super) fn block_decode_generation(&self) {
        let mut write = crate::sync::lock_or_recover(&self.decode_write);
        if *write != u64::MAX {
            self.last_active_decode_generation
                .store(*write, Ordering::Release);
        }
        *write = u64::MAX;
    }

    pub(super) fn block_decode_permanently(&self) {
        let mut write = crate::sync::lock_or_recover(&self.decode_write);
        self.last_active_decode_generation
            .store(u64::MAX, Ordering::Release);
        *write = u64::MAX;
    }

    pub(super) fn set_decode_generation(&self, generation: u64) {
        let mut write = crate::sync::lock_or_recover(&self.decode_write);
        if self.last_active_decode_generation.load(Ordering::Acquire) == u64::MAX {
            return;
        }
        *write = generation;
        if generation != u64::MAX {
            self.last_active_decode_generation
                .store(generation, Ordering::Release);
        }
    }

    pub(super) fn advance_decode_generation_from_worker(&self, next_generation: u64) {
        let mut write = crate::sync::lock_or_recover(&self.decode_write);
        if *write == u64::MAX {
            if next_generation > self.last_active_decode_generation.load(Ordering::Acquire) {
                *write = next_generation;
                self.last_active_decode_generation
                    .store(next_generation, Ordering::Release);
            }
        } else if next_generation > *write {
            *write = next_generation;
            self.last_active_decode_generation
                .store(next_generation, Ordering::Release);
        }
    }

    pub(super) fn decode_write_guard(
        &self,
        generation: u64,
    ) -> Option<std::sync::MutexGuard<'_, u64>> {
        let guard = crate::sync::lock_or_recover(&self.decode_write);
        (*guard == generation).then_some(guard)
    }

    pub(super) fn update_color_metadata_for_generation(
        &self,
        metadata: VideoColorMetadata,
        generation: u64,
    ) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.update_color_metadata(metadata);
    }

    pub(super) fn cache_only_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.cache_only_frame(frame);
    }

    pub(super) fn push_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.push_frame(frame);
    }

    /// ライブ不連続再同期時にデコーダスレッドから待機フレームキューだけを世代排他付きで破棄する。
    /// セッション制御用の `error`・`eof_reached`・`step_frame`・`last_presented` は保持する。
    pub(super) fn flush_pending_queue_for_generation(&self, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        let presented_meta = self.color_metadata();
        *crate::sync::lock_or_recover(&self.decode_color_metadata) = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
    }

    pub(super) fn push_frame_with_metadata_for_generation(
        &self,
        frame: TimedYuv420Frame,
        metadata: VideoColorMetadata,
        generation: u64,
    ) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.push_frame_with_metadata(frame, Some(metadata));
    }

    pub(super) fn set_eof_for_generation(&self, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.set_eof();
    }

    pub(super) fn set_error_for_generation(&self, error: String, generation: u64) -> bool {
        self.set_failure_for_generation(StreamErrorStage::Demux, error, generation)
    }

    pub(super) fn set_decode_error_for_generation(&self, error: String, generation: u64) -> bool {
        self.set_failure_for_generation(StreamErrorStage::Decode, error, generation)
    }

    fn set_failure_for_generation(
        &self,
        stage: StreamErrorStage,
        message: String,
        generation: u64,
    ) -> bool {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return false;
        };
        self.set_failure(stage, message)
    }

    /// 逆コマ送り用キャッシュから目標時刻以前で最も近いフレームを返す。
    pub fn cache_lookup(&self, target: f64, tolerance: f64) -> Option<TimedYuv420Frame> {
        crate::sync::lock_or_recover(&self.frame_cache)
            .lookup(target, tolerance)
            .cloned()
    }

    /// キャッシュ内フレーム数。逆コマ送りの検証と診断に使う。
    pub fn cache_len(&self) -> usize {
        crate::sync::lock_or_recover(&self.frame_cache).len()
    }

    /// キャッシュの総バイト数。メモリ上限の検証と診断に使う。
    pub fn cache_total_bytes(&self) -> usize {
        crate::sync::lock_or_recover(&self.frame_cache).total_bytes()
    }

    /// 指定時刻に表示されるフレームを返す。
    /// シーク直後の初回デコードだけ上限付きで待ち、容量 eviction 時は提示済みフレームへ退避する。
    pub fn frame_for_screenshot(&self, position_seconds: f64) -> Option<TimedYuv420Frame> {
        let tolerance = self.params.frame_interval() * 0.5;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(frame) = self.frame_at_position(position_seconds, tolerance) {
                return Some(frame);
            }
            if self.error().is_some() || self.is_eof() || Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn frame_at_position(
        &self,
        target: f64,
        tolerance: f64,
    ) -> Option<TimedYuv420Frame> {
        let step_frame = crate::sync::lock_or_recover(&self.step_frame).clone();
        if let Some(frame) = step_frame {
            return Some(self.prepare_display_frame(frame));
        }
        let cache_frame = crate::sync::lock_or_recover(&self.frame_cache)
            .lookup(target, tolerance)
            .cloned();
        let (queue_frame, has_future_frame) = {
            let queue = crate::sync::lock_or_recover(&self.queue);
            (
                queue
                    .frames
                    .iter()
                    .filter(|frame| frame.pts_seconds <= target + tolerance)
                    .max_by(|a, b| {
                        a.pts_seconds
                            .partial_cmp(&b.pts_seconds)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .cloned(),
                queue
                    .frames
                    .iter()
                    .any(|frame| frame.pts_seconds > target + tolerance),
            )
        };
        let candidate = match (cache_frame, queue_frame) {
            (Some(cache), Some(queue)) => {
                if cache.pts_seconds >= queue.pts_seconds {
                    Some(cache)
                } else {
                    Some(queue)
                }
            }
            (Some(frame), None) | (None, Some(frame)) => Some(frame),
            (None, None) => None,
        };
        if let Some(frame) = candidate {
            let reached = (frame.pts_seconds - target).abs() <= tolerance
                || self.is_eof()
                || has_future_frame;
            if reached {
                return Some(self.prepare_display_frame(frame));
            }
        }
        let last_presented = crate::sync::lock_or_recover(&self.last_presented)
            .as_ref()
            .map(|presented| presented.frame.clone());
        last_presented.map(|frame| self.prepare_display_frame(frame))
    }

    /// コマ送りで提示するフレームを差し込む。次の take_due_frame で最優先される。
    pub fn present_step_frame(&self, frame: TimedYuv420Frame) {
        *crate::sync::lock_or_recover(&self.pixel_format) = frame.frame.pixel_format_name();
        *crate::sync::lock_or_recover(&self.step_frame) = Some(frame);
        self.notify_frame_arrival();
    }

    pub fn has_step_frame(&self) -> bool {
        crate::sync::lock_or_recover(&self.step_frame).is_some()
    }

    /// 現在画面へ提示中（または差し込み済み `step_frame`）のフレーム PTS を返す。
    /// 複数ロックを同時に保持しないリーフロック規律を守る。
    pub fn presented_pts_seconds(&self) -> Option<f64> {
        self.presented_pts_and_time().map(|(pts, _)| pts)
    }

    /// 現在画面へ提示中（または差し込み済み `step_frame`）のフレーム PTS と、
    /// 直近 `take_due_frame()` 提示の壁時計時刻を単一ロックで返す。
    /// `step_frame` は未消費のため壁時計時刻は `None` とする。
    pub fn presented_pts_and_time(&self) -> Option<(f64, Option<Instant>)> {
        if let Some(pts) = crate::sync::lock_or_recover(&self.step_frame)
            .as_ref()
            .map(|frame| frame.pts_seconds)
        {
            return Some((pts, None));
        }
        crate::sync::lock_or_recover(&self.last_presented)
            .as_ref()
            .map(|presented| (presented.frame.pts_seconds, presented.presented_at))
    }

    /// `target + tolerance` 以下で最も現在位置に近いフレーム PTS を返す。
    /// `frame_cache` が無効な通常再生中でも `step_frame`・`queue`・`last_presented` から
    /// 表示中フレームの PTS を取得できる。
    pub fn latest_pts_at_or_before(&self, target: f64, tolerance: f64) -> Option<f64> {
        let limit = target + tolerance;
        let mut best: Option<f64> = None;
        let mut consider = |pts: f64| {
            if pts <= limit && best.is_none_or(|current| pts > current) {
                best = Some(pts);
            }
        };
        if let Some(frame) = crate::sync::lock_or_recover(&self.step_frame).as_ref() {
            consider(frame.pts_seconds);
        }
        if let Some(frame) =
            crate::sync::lock_or_recover(&self.frame_cache).lookup(target, tolerance)
        {
            consider(frame.pts_seconds);
        }
        {
            let queue = crate::sync::lock_or_recover(&self.queue);
            for frame in queue.frames.iter() {
                consider(frame.pts_seconds);
            }
        }
        if let Some(presented) = crate::sync::lock_or_recover(&self.last_presented).as_ref() {
            consider(presented.frame.pts_seconds);
        }
        best
    }

    pub fn front_pts_seconds(&self) -> Option<f64> {
        crate::sync::lock_or_recover(&self.queue)
            .frames
            .front()
            .map(|frame| frame.pts_seconds)
    }

    pub(super) fn release_queue_bytes(&self, bytes: usize) {
        self.queue_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used.saturating_sub(bytes as u64))
            })
            .ok();
    }

    #[allow(dead_code)]
    pub(super) fn queue_bytes(&self) -> usize {
        usize::try_from(self.queue_bytes.load(Ordering::Acquire)).unwrap_or(usize::MAX)
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    pub fn codec_name(&self) -> &'static str {
        self.codec_name
    }

    pub fn queue_len(&self) -> usize {
        crate::sync::lock_or_recover(&self.queue).frames.len()
    }

    pub fn is_eof(&self) -> bool {
        self.eof_reached.load(Ordering::Acquire)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Acquire)
    }

    pub(super) fn increment_dropped_frames(&self, count: u64) {
        if count > 0 {
            self.dropped_frames.fetch_add(count, Ordering::AcqRel);
        }
    }

    /// 映像デコーダの追いつき制御向けに最新の音声マスター時刻と一時停止状態をロックレス更新する。
    /// 非有限値は `NaN` として格納し、追いつき制御を Stage 0（無効）へ倒す。
    pub fn update_master_clock(&self, master_seconds: f64, paused: bool) {
        let sanitized = if master_seconds.is_finite() {
            master_seconds
        } else {
            f64::NAN
        };
        self.master_clock_bits
            .store(sanitized.to_bits(), Ordering::Release);
        self.playback_paused.store(paused, Ordering::Release);
    }

    pub fn master_clock_seconds(&self) -> f64 {
        f64::from_bits(self.master_clock_bits.load(Ordering::Acquire))
    }

    pub fn is_playback_paused(&self) -> bool {
        self.playback_paused.load(Ordering::Acquire)
    }

    pub(super) fn clear_master_clock(&self) {
        self.master_clock_bits
            .store(f64::NAN.to_bits(), Ordering::Release);
    }

    pub fn pixel_format(&self) -> &'static str {
        *crate::sync::lock_or_recover(&self.pixel_format)
    }

    pub(super) fn set_pixel_format(&self, pixel_format: &'static str) -> bool {
        let mut current = crate::sync::lock_or_recover(&self.pixel_format);
        if *current == pixel_format {
            return false;
        }
        *current = pixel_format;
        true
    }

    pub fn failure(&self) -> Option<StreamFailure> {
        crate::sync::lock_or_recover(&self.error).clone()
    }

    /// エラー文字列を複製せずに失敗有無のみを返す。
    pub fn has_failure(&self) -> bool {
        crate::sync::lock_or_recover(&self.error).is_some()
    }

    pub fn error(&self) -> Option<String> {
        self.failure().map(|failure| failure.message)
    }

    /// 非表示窓では redraw が走らないため、保留されたコマ送り枠と
    /// 期限到来した通常キューを続けて消費し、復帰時へ残す最新表示だけを返す。
    pub fn take_latest_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        let first = self.take_due_frame(master_seconds)?;
        Some(self.take_due_frame(master_seconds).unwrap_or(first))
    }

    /// 指定した `master_seconds` 時点で `take_due_frame()` が消費可能なフレームを持つかを
    /// キューから取り出さずに判定する。DXGI スロット待機前の事前判定に使用する。
    pub fn has_due_frame(&self, master_seconds: f64) -> bool {
        if self.has_step_frame() {
            return true;
        }
        if !master_seconds.is_finite() {
            return false;
        }
        let tolerance = crate::model::due_frame_tolerance(self.params.frame_interval());
        crate::sync::lock_or_recover(&self.queue)
            .frames
            .front()
            .is_some_and(|frame| frame.pts_seconds <= master_seconds + tolerance)
    }

    /// 音声マスタークロックに追いついた最新フレームを取り出す。
    /// 表示できなかった古いフレーム数を dropped_frames へ加算する。
    /// コマ送りで差し込まれたフレームはマスタークロックより優先される。
    pub fn take_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        if let Some(anchor) = &self.live_pts_anchor {
            anchor.update_master_seconds(master_seconds);
        }
        let step_frame = crate::sync::lock_or_recover(&self.step_frame).take();
        if let Some(frame) = step_frame {
            let frame = self.prepare_display_frame(frame);
            *crate::sync::lock_or_recover(&self.last_presented) = Some(PresentedFrame {
                frame: frame.clone(),
                presented_at: Some(Instant::now()),
            });
            return Some(frame);
        }
        let (selection, popped_meta) = {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            let selection = select_due_frame(
                &mut queue.frames,
                master_seconds,
                self.params.frame_interval(),
            )?;
            let meta = queue
                .take_metadata_for(selection.frame.frame_id(), selection.dropped_before_present);
            (selection, meta)
        };
        if selection.dropped_before_present > 0 {
            self.dropped_frames
                .fetch_add(selection.dropped_before_present as u64, Ordering::AcqRel);
        }
        let frame_bytes = selection.frame.frame.plane_bytes();
        self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
        self.queue_space_available.notify_all();
        if let Some(meta) = popped_meta {
            self.apply_presented_frame_metadata(meta, selection.frame.transfer_epoch());
        }
        let frame = self.prepare_display_frame(selection.frame);
        *crate::sync::lock_or_recover(&self.last_presented) = Some(PresentedFrame {
            frame: frame.clone(),
            presented_at: Some(Instant::now()),
        });
        Some(frame)
    }

    pub fn cache_capacity_bytes(&self) -> usize {
        crate::sync::lock_or_recover(&self.frame_cache).capacity_bytes()
    }

    /// 前進コマ送り用に、既にデコード済みの次フレームを queue から取り出す。
    /// 取得できた場合は demux/decoder へ一切制御を送らない。
    pub fn take_forward_step_frame(&self, target_seconds: f64) -> Option<TimedYuv420Frame> {
        let (selection, popped_meta) = {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            let selection = select_forward_step_frame(
                &mut queue.frames,
                target_seconds,
                self.params.frame_interval(),
            );
            let meta = selection.as_ref().and_then(|sel| {
                queue.take_metadata_for(sel.frame.frame_id(), sel.dropped_before_present)
            });
            (selection, meta)
        };
        if let Some(selection) = &selection {
            let frame_bytes = selection.frame.frame.plane_bytes();
            self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
            self.queue_space_available.notify_all();
            if let Some(meta) = popped_meta {
                self.apply_presented_frame_metadata(meta, selection.frame.transfer_epoch());
            }
        }
        selection.map(|selection| selection.frame)
    }

    /// 表示キューを通さずキャッシュへだけ積む。シーク目標より前の
    /// GOP 先行フレームを逆コマ送り用に保持するために使う。
    pub fn cache_only_frame(&self, frame: TimedYuv420Frame) {
        if self.frame_cache_enabled.load(Ordering::Acquire) {
            crate::sync::lock_or_recover(&self.frame_cache).push(frame);
        }
    }

    /// 表示キューと step フレームだけをクリアし、フレームキャッシュは保持する。
    /// コマ送りのパイプライン再整列用。通常のシークでは使わない。
    pub fn clear_queue_keep_cache(&self) {
        {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        *crate::sync::lock_or_recover(&self.step_frame) = None;
        *crate::sync::lock_or_recover(&self.last_presented) = None;
        *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
        let presented_meta = self.color_metadata();
        *crate::sync::lock_or_recover(&self.decode_color_metadata) = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *crate::sync::lock_or_recover(&self.error) = None;
    }

    /// D3D11 デバイスロスト時に待機キュー・`step_frame`・`last_presented` に残る
    /// GPU ゼロコピーフレーム参照を破棄し、旧 `ID3D11Device` の COM 参照を解放する。
    /// `clear_queue_keep_cache()` と異なり、セッション制御用の `eof_reached` と `error` は保持する。
    pub fn evict_gpu_frames_on_device_lost(&self) {
        {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        {
            let mut step = crate::sync::lock_or_recover(&self.step_frame);
            if step
                .as_ref()
                .is_some_and(|frame| frame.frame.is_gpu_zero_copy())
            {
                *step = None;
            }
        }
        {
            let mut last = crate::sync::lock_or_recover(&self.last_presented);
            if last
                .as_ref()
                .is_some_and(|presented| presented.frame.frame.is_gpu_zero_copy())
            {
                *last = None;
            }
        }
        *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
    }

    #[cfg(test)]
    pub(crate) fn push_test_frame_for_pacing(&self, frame: TimedYuv420Frame) {
        self.push_frame(frame);
    }

    pub(super) fn push_frame(&self, frame: TimedYuv420Frame) {
        self.push_frame_with_metadata(frame, None);
    }

    pub(super) fn push_frame_with_metadata(
        &self,
        frame: TimedYuv420Frame,
        metadata: Option<VideoColorMetadata>,
    ) {
        let pixel_format_changed = self.set_pixel_format(frame.frame.pixel_format_name());
        self.queue_bytes
            .fetch_add(frame.frame.plane_bytes() as u64, Ordering::AcqRel);
        if self.frame_cache_enabled.load(Ordering::Acquire) {
            crate::sync::lock_or_recover(&self.frame_cache).push(frame.clone());
        }
        let frame_id = frame.frame_id();
        let frame_epoch = frame.transfer_epoch();
        let woke_empty_queue = {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            let was_empty = queue.frames.is_empty();
            if let Some(meta) = metadata {
                queue.frame_metadata.insert(frame_id, meta);
            }
            queue.frames.push_back(frame);
            was_empty
        };
        if woke_empty_queue {
            if let Some(meta) = metadata {
                let not_presented_yet =
                    crate::sync::lock_or_recover(&self.last_presented).is_none();
                if not_presented_yet {
                    self.apply_presented_frame_metadata(meta, frame_epoch);
                }
            }
            self.notify_frame_arrival();
        }
        if pixel_format_changed {
            self.notify_session_state();
        }
    }

    pub(super) fn clear(&self) {
        {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        crate::sync::lock_or_recover(&self.frame_cache).clear();
        *crate::sync::lock_or_recover(&self.step_frame) = None;
        *crate::sync::lock_or_recover(&self.last_presented) = None;
        *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
        let presented_meta = self.color_metadata();
        *crate::sync::lock_or_recover(&self.decode_color_metadata) = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *crate::sync::lock_or_recover(&self.error) = None;
        self.clear_master_clock();
    }

    /// ライブ最新位置復帰向けのキュー破棄。
    /// 待機フレームキュー・キャッシュ・`step_frame` を破棄しつつ、`last_presented` を保持して
    /// 再接続完了までの再生窓の暗転を防ぐ。
    pub(super) fn clear_for_live_jump(&self) {
        {
            let mut queue = crate::sync::lock_or_recover(&self.queue);
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        // ライブ再生中にコマ送り等で有効化されたキャッシュフラグを戻し、
        // 再開後の D3D11VA ゼロコピー経路が無効化されたまま残留するのを防ぐ。
        self.set_frame_cache_enabled(false);
        crate::sync::lock_or_recover(&self.frame_cache).clear();
        *crate::sync::lock_or_recover(&self.step_frame) = None;
        *crate::sync::lock_or_recover(&self.last_gpu_async_peak_nits) = None;
        if let Some(last) = crate::sync::lock_or_recover(&self.last_presented).as_mut() {
            last.presented_at = None;
        }
        let presented_meta = self.color_metadata();
        *crate::sync::lock_or_recover(&self.decode_color_metadata) = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *crate::sync::lock_or_recover(&self.error) = None;
        self.clear_master_clock();
    }

    pub(super) fn set_eof(&self) {
        if !self.eof_reached.swap(true, Ordering::AcqRel) {
            self.notify_session_state();
        }
    }

    pub(crate) fn set_error(&self, error: String) -> bool {
        self.set_failure(StreamErrorStage::Demux, error)
    }

    #[cfg(test)]
    pub(crate) fn set_decode_error_for_test(&self, error: String) {
        let _ = self.set_failure(StreamErrorStage::Decode, error);
    }

    /// 一次原因を保護するため先勝ちでエラーを格納し、初回格納時のみ `true` を返す。
    fn set_failure(&self, stage: StreamErrorStage, message: String) -> bool {
        let stored = {
            let mut guard = crate::sync::lock_or_recover(&self.error);
            if guard.is_none() {
                *guard = Some(StreamFailure { stage, message });
                true
            } else {
                false
            }
        };
        if stored {
            self.notify_session_state();
        }
        stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pm03_set_decode_generation_respects_permanent_block() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 30.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.block_decode_generation();
        shared.set_decode_generation(2);
        assert_eq!(shared.decode_generation(), 2);

        shared.block_decode_permanently();
        shared.set_decode_generation(3);
        assert_eq!(shared.decode_generation(), u64::MAX);
        assert_eq!(
            shared.last_active_decode_generation.load(Ordering::Acquire),
            u64::MAX
        );
    }
}
