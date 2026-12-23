use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg_next as ffmpeg;

use crate::demux::{
    DemuxPacketStream, DemuxStreamInfo, PreparedLiveJump, SharedPacketDemuxer,
    DEFAULT_DEMUXER_MAX_BYTES,
};
use crate::error::YtbError;
use crate::model::{HwDecodeMode, MediaInput, VideoParams};
#[cfg(windows)]
use crate::render::{D3d11DeviceProvider, D3d11SharedDeviceContext, ReentrantDeviceLock};

use super::decoder::{run_video_decoder, PreparedVideoDecoder};
use super::frame_cache::VideoPlaybackShared;
use super::hdr::{color_metadata_from_decoder, yuv420_output_format};
use super::hwdec::open_video_decoder;
#[cfg(windows)]
use super::hwdec::{
    open_d3d11_zero_copy_decoder, open_d3d12_zero_copy_decoder, D3d11ZeroCopyState, ZeroCopyState,
};
#[cfg(windows)]
use super::VIDEO_QUEUE_CAPACITY_ZERO_COPY;
use super::{cpu_video_queue_capacity, resolve_video_fps, FRAME_CACHE_CAPACITY_BYTES};

pub(super) struct DecodeTask {
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) join: JoinHandle<()>,
    pub(super) finished: mpsc::Receiver<()>,
    pub(super) hardware_copy: bool,
}

pub(super) struct FinishNotifier(pub(super) mpsc::SyncSender<()>);

impl Drop for FinishNotifier {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// シークに対応する映像 decode スレッドのハンドル。
/// Phase 2 ではシーク時に decode を停止し、目標位置から decode を再開する。
pub struct VideoPlaybackHandle {
    demuxer: Arc<SharedPacketDemuxer>,
    packet_stream: Arc<DemuxPacketStream>,
    shared: Arc<VideoPlaybackShared>,
    task: Mutex<Option<DecodeTask>>,
    operation: Mutex<()>,
    stopped: AtomicBool,
    #[cfg(windows)]
    zero_copy_device_lock: Arc<Mutex<Option<Arc<ReentrantDeviceLock>>>>,
    pub(super) hardware_copy: bool,
}

impl VideoPlaybackHandle {
    pub fn start(path: &Path, start_seconds: f64) -> Result<Self, YtbError> {
        Self::start_input(MediaInput::local(path), start_seconds, HwDecodeMode::No)
    }

    pub fn start_input(
        input: MediaInput,
        start_seconds: f64,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel(input, start_seconds, None, hwdec)
    }

    pub fn start_input_with_cancel(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_cache_capacity(
            input,
            start_seconds,
            cancel,
            hwdec,
            FRAME_CACHE_CAPACITY_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_cache_capacity(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_capacities(
            input,
            start_seconds,
            cancel,
            hwdec,
            cache_capacity_bytes,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_capacities(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            cancel,
            forward_capacity_bytes,
            true,
            false,
        )?;
        let stream = opened.video.ok_or(ffmpeg::Error::StreamNotFound)?;
        if start_seconds > 0.0 {
            opened.demuxer.seek(start_seconds)?;
        }
        Self::start_shared(
            opened.demuxer,
            stream,
            start_seconds,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            None,
        )
    }

    /// 既存 demuxer の映像ストリームへ decoder worker を接続する。
    /// Input は demuxer が一本だけ保持し、seek でも破棄しない。
    pub fn start_shared(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        #[cfg(windows)]
        {
            Self::start_shared_with_d3d11(
                demuxer,
                stream,
                start_seconds,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                pts_origin_seconds,
                None,
            )
        }
        #[cfg(not(windows))]
        {
            Self::start_shared_inner(
                demuxer,
                stream,
                start_seconds,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                pts_origin_seconds,
            )
        }
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_shared_with_d3d11(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
        shared_d3d11: Option<D3d11SharedDeviceContext>,
    ) -> Result<Self, YtbError> {
        Self::start_shared_with_d3d11_and_provider(
            demuxer,
            stream,
            start_seconds,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            pts_origin_seconds,
            shared_d3d11,
            None,
        )
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_shared_with_d3d11_and_provider(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
        shared_d3d11: Option<D3d11SharedDeviceContext>,
        device_provider: Option<D3d11DeviceProvider>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .video_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let mut zero_copy_state = None;
        let mut initial_device_lock = None;
        let (decoder, hardware_copy) = if hwdec.prefers_d3d11_zero_copy() {
            if let Some(d3d11) = shared_d3d11.filter(|ctx| ctx.supports_zero_copy()) {
                match open_d3d11_zero_copy_decoder(stream.parameters.clone(), &d3d11) {
                    Ok(decoder) => {
                        tracing::info!("d3d11va single-device zero-copy backend enabled");
                        initial_device_lock = Some(Arc::clone(d3d11.device_lock()));
                        zero_copy_state =
                            Some(ZeroCopyState::D3d11(D3d11ZeroCopyState::new(d3d11)));
                        (decoder, true)
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "d3d11va zero-copy init failed; falling back to hwdec-copy/software"
                        );
                        open_video_decoder(stream.parameters.clone(), hwdec)?
                    }
                }
            } else {
                open_video_decoder(stream.parameters.clone(), hwdec)?
            }
        } else if hwdec.prefers_d3d12_zero_copy() {
            if let Some(d3d11) = shared_d3d11.filter(|ctx| ctx.supports_zero_copy()) {
                match open_d3d12_zero_copy_decoder(stream.parameters.clone(), &d3d11) {
                    Ok((decoder, d3d12_state)) => {
                        tracing::info!("d3d12va cross-api zero-copy backend enabled");
                        initial_device_lock = Some(Arc::clone(d3d11.device_lock()));
                        zero_copy_state = Some(ZeroCopyState::D3d12(d3d12_state));
                        (decoder, true)
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "d3d12va cross-api zero-copy init failed; falling back to d3d12va-copy/software"
                        );
                        open_video_decoder(stream.parameters.clone(), hwdec)?
                    }
                }
            } else {
                tracing::info!(
                    "shared D3D11 zero-copy device unavailable; falling back from d3d12va to d3d12va-copy/software"
                );
                open_video_decoder(stream.parameters.clone(), hwdec)?
            }
        } else {
            open_video_decoder(stream.parameters.clone(), hwdec)?
        };
        let zero_copy_device_lock = Arc::new(Mutex::new(initial_device_lock));
        let fps = resolve_video_fps(
            stream.avg_frame_rate,
            stream.frame_rate,
            stream.time_base,
            stream.fps_hint,
        );
        let (sar_num, sar_den) = stream.sample_aspect_ratio;
        let params = VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        };
        let color_metadata = color_metadata_from_decoder(&decoder);
        let initial_pixel_format = yuv420_output_format(decoder.format()).pixel_format_name();
        let queue_capacity = if zero_copy_state.is_some() {
            VIDEO_QUEUE_CAPACITY_ZERO_COPY
        } else {
            cpu_video_queue_capacity(params)
        };
        let live_pts_anchor = demuxer.live_pts_anchor();
        let prepared = PreparedVideoDecoder {
            decoder: Some(decoder),
            hardware_copy,
            hwdec_mode: hwdec,
            zero_copy: zero_copy_state,
            device_provider,
            zero_copy_device_lock: Arc::clone(&zero_copy_device_lock),
            parameters: stream.parameters.clone(),
            time_base: stream.time_base,
            pts_origin_seconds: pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
            live_pts_anchor: live_pts_anchor.clone(),
        };
        let codec_name = stream.parameters.id().name();
        let _ = forward_capacity_bytes;
        let shared = Arc::new(
            VideoPlaybackShared::with_frame_capacities(
                params,
                color_metadata,
                cache_capacity_bytes,
                queue_capacity,
            )
            .with_codec_name(codec_name)
            .with_live_pts_anchor(live_pts_anchor),
        );
        shared.set_pixel_format(initial_pixel_format);
        // ゼロコピー有効時はデコーダ起動前から逆コマ送りキャッシュを無効化し、
        // 起動直後の先頭フレーム群が CPU 転記経路へ迂回する競合窓を防ぐ。
        if prepared.zero_copy.is_some() {
            shared.set_frame_cache_enabled(false);
        }
        let handle = Self {
            demuxer,
            packet_stream,
            shared,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
            zero_copy_device_lock,
            hardware_copy,
        };
        handle.spawn_decoder(prepared, start_seconds);
        Ok(handle)
    }

    #[cfg(not(windows))]
    #[allow(clippy::too_many_arguments)]
    fn start_shared_inner(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .video_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let (decoder, hardware_copy) = open_video_decoder(stream.parameters.clone(), hwdec)?;
        let fps = resolve_video_fps(
            stream.avg_frame_rate,
            stream.frame_rate,
            stream.time_base,
            stream.fps_hint,
        );
        let (sar_num, sar_den) = stream.sample_aspect_ratio;
        let params = VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        };
        let color_metadata = color_metadata_from_decoder(&decoder);
        let initial_pixel_format = yuv420_output_format(decoder.format()).pixel_format_name();
        let live_pts_anchor = demuxer.live_pts_anchor();
        let prepared = PreparedVideoDecoder {
            decoder: Some(decoder),
            hardware_copy,
            hwdec_mode: hwdec,
            parameters: stream.parameters.clone(),
            time_base: stream.time_base,
            pts_origin_seconds: pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
            live_pts_anchor: live_pts_anchor.clone(),
        };
        let codec_name = stream.parameters.id().name();
        let _ = forward_capacity_bytes;
        let shared = Arc::new(
            VideoPlaybackShared::with_frame_capacities(
                params,
                color_metadata,
                cache_capacity_bytes,
                cpu_video_queue_capacity(params),
            )
            .with_codec_name(codec_name)
            .with_live_pts_anchor(live_pts_anchor),
        );
        shared.set_pixel_format(initial_pixel_format);
        let handle = Self {
            demuxer,
            packet_stream,
            shared,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
            hardware_copy,
        };
        handle.spawn_decoder(prepared, start_seconds);
        Ok(handle)
    }

    pub fn shared(&self) -> Arc<VideoPlaybackShared> {
        Arc::clone(&self.shared)
    }

    pub(crate) fn demuxer_ptr(&self) -> *const SharedPacketDemuxer {
        Arc::as_ptr(&self.demuxer)
    }

    pub fn seek(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, false);
    }

    /// コマ送り用のパイプライン再整列。同一動画・同一接続なので
    /// フレームキャッシュを保持したまま demux 位置だけ巻き戻す。
    pub fn seek_keep_cache(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, true);
    }

    fn seek_with_cache_mode(&self, seconds: f64, keep_cache: bool) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.shared.block_decode_generation();
        if keep_cache {
            self.shared.clear_queue_keep_cache();
        } else {
            self.shared.clear();
        }
        match self.demuxer.seek_with_cache_mode(seconds, keep_cache) {
            Ok(generation) => self.shared.set_decode_generation(generation),
            Err(error) => {
                let _ = self.shared.set_error(error.to_string());
            }
        }
    }

    /// ライブ最新位置復帰に先立ち、世代書き込みを遮断して待機キューを破棄する（`last_presented` は保持）。
    /// 失敗時復旧用の直前世代を返す。停止済みの場合は `None`。
    pub fn prepare_live_jump(&self) -> Option<u64> {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let prev_generation = self.shared.decode_generation();
        self.shared.block_decode_generation();
        self.shared.clear_for_live_jump();
        Some(prev_generation)
    }

    /// 映像側 demuxer をライブ最新位置へ再接続し、新しい世代番号を返す。
    pub fn jump_to_live_demuxer(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
    ) -> Result<u64, YtbError> {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if self.stopped.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput(
                "video decoder は停止済みです".to_string(),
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
                "video decoder は停止済みです".to_string(),
            ));
        }
        self.demuxer
            .prepare_live_jump(jump_id, target_master_seconds)
    }

    /// ライブ復帰完了または失敗時復旧で書き込み許可世代を設定する。
    pub fn finish_live_jump(&self, generation: u64) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        if !self.stopped.load(Ordering::Acquire) {
            self.shared.set_decode_generation(generation);
        }
    }

    /// ブロッキング `join()` を行わずにデコード・デマクサへ停止シグナルだけを送出する。
    pub fn request_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.shared.block_decode_permanently();
        if let Some(task) = crate::sync::lock_or_recover(&self.task).as_ref() {
            task.cancel.store(true, Ordering::Release);
        }
        {
            let _queue_barrier = crate::sync::lock_or_recover(&self.shared.queue);
        }
        self.shared.wake_queue_waiters();
        #[cfg(windows)]
        if let Some(lock) = crate::sync::lock_or_recover(&self.zero_copy_device_lock).clone() {
            lock.wake_ring_waiters();
        }
        self.packet_stream.close();
        self.demuxer.request_stop();
    }

    pub fn stop(&self) {
        let _operation = crate::sync::lock_or_recover(&self.operation);
        self.stopped.store(true, Ordering::Release);
        self.stop_task();
    }

    fn spawn_decoder(&self, prepared: PreparedVideoDecoder, start_seconds: f64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = self.shared.decode_generation();
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let shared = Arc::clone(&self.shared);
            let cancel = Arc::clone(&cancel);
            let packet_stream = Arc::clone(&self.packet_stream);
            move || {
                let _finish_notifier = FinishNotifier(finish_sender);
                run_video_decoder(
                    prepared,
                    start_seconds,
                    packet_stream,
                    shared,
                    cancel,
                    generation,
                )
            }
        });
        *crate::sync::lock_or_recover(&self.task) = Some(DecodeTask {
            cancel,
            join,
            finished,
            hardware_copy: self.hardware_copy,
        });
    }

    fn stop_task(&self) {
        let task = crate::sync::lock_or_recover(&self.task).take();
        if let Some(task) = task {
            self.shared.block_decode_permanently();
            task.cancel.store(true, Ordering::Release);
            {
                let _queue_barrier = crate::sync::lock_or_recover(&self.shared.queue);
            }
            self.shared.wake_queue_waiters();
            #[cfg(windows)]
            if let Some(lock) = crate::sync::lock_or_recover(&self.zero_copy_device_lock).clone() {
                lock.wake_ring_waiters();
            }
            self.packet_stream.close();
            join_decode_task(task);
        }
    }
}

impl Drop for VideoPlaybackHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn join_decode_task(task: DecodeTask) {
    let timeout = if task.hardware_copy {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    };
    join_decode_task_with_timeout(task, timeout);
}

pub(super) fn join_decode_task_with_timeout(task: DecodeTask, timeout: Duration) {
    if task.finished.recv_timeout(timeout).is_ok() {
        let _ = task.join.join();
    } else {
        tracing::warn!(
            ?timeout,
            "video decoder thread did not stop within timeout; detaching worker thread"
        );
    }
}
