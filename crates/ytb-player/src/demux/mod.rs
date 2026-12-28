mod control;
mod open;
mod queue;
mod reconnect;
#[cfg(test)]
mod tests;

#[cfg(test)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::error::{
    is_permanent_http_client_error_message, is_permanent_http_ffmpeg_error,
    redact_manifest_error_text, YtbError,
};
use crate::model::{DemuxReconnectSignal, MediaInput};

pub use control::PreparedLiveJump;
use control::{
    broadcast_eof, broadcast_error, clear_interrupt_if_no_pending, current_stream_pts,
    max_stream_pts, note_packet_position, process_control, resume_position_after_reopen,
    DemuxControl, LiveJumpTwoPhase,
};
pub(crate) use open::{
    apply_direct_manifest_probe_options, audio_stream_sub_capacity, is_hls_stream_source,
};
pub use open::{
    ffmpeg_input_options, open_audio_input, open_media_input, open_media_input_with_cancel,
    probe_stream_types, probe_stream_types_input, probe_stream_types_input_with_cancel,
    DemuxStreamInfo,
};
use open::{is_premature_remote_eof, open_media_input_with_interrupts};
pub use queue::{DemuxEvent, DemuxPacketStream, LivePtsAnchor};
pub(crate) use queue::{DemuxLiveConfig, SharedPacketMemory, StreamCapacityLimits};
use reconnect::{attempt_reconnect_episode, ReconnectEpisodeOutcome, ReconnectTracker};

pub const DEFAULT_DEMUXER_MAX_BYTES: usize = 48 * 1024 * 1024;
pub const AUDIO_SUB_CAPACITY_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(super) const DEMUX_CONTROL_CHANNEL_CAPACITY: usize = 32;
const OVERFLOW_EXTRA_BYTES: usize = 4 * 1024 * 1024;
pub(super) const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;
pub(super) const RECONNECT_BACKOFF_POLL_INTERVAL: Duration = Duration::from_millis(20);
pub(super) const LIVE_JUMP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn is_remote_http_location(location: &str) -> bool {
    open::is_remote_http_location(location)
}

pub(super) fn valid_stream_duration(duration: i64, time_base: ffmpeg::Rational) -> f64 {
    if duration <= 0 || duration == ffmpeg::ffi::AV_NOPTS_VALUE {
        return 0.0;
    }
    let seconds = duration as f64 * f64::from(time_base);
    if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    }
}

#[cfg(test)]
pub(crate) fn ffmpeg_executable_for_test() -> PathBuf {
    tests::ffmpeg_executable()
}

/// 開いた入力、選択ストリーム、常駐 demuxer をまとめたオープン結果。
pub struct OpenedDemuxer {
    pub demuxer: Arc<SharedPacketDemuxer>,
    pub video: Option<DemuxStreamInfo>,
    pub audio: Option<DemuxStreamInfo>,
    pub duration_seconds: f64,
}

#[cfg(test)]
pub(super) type AfterReopenForReconnectHook = Arc<dyn Fn(&DemuxThreadState) + Send + Sync>;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlWaitPoint {
    EofRecv,
    TryRecvDrain,
    BeforeReconnectRecvTimeout,
    ReconnectRecvTimeout,
}

#[cfg(test)]
pub(super) type ControlWaitHook = Arc<dyn Fn(&DemuxThreadState, ControlWaitPoint) + Send + Sync>;

pub(super) struct DemuxThreadState {
    pub(super) input: MediaInput,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) interrupt: Arc<AtomicBool>,
    pub(super) pending_controls: Arc<AtomicUsize>,
    pub(super) generation: Arc<AtomicU64>,
    pub(super) video_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    pub(super) audio_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    pub(super) origin_seconds: f64,
    pub(super) duration_seconds: f64,
    pub(super) is_live: bool,
    pub(super) forward_capacity_bytes: usize,
    pub(super) video_time_base: Option<ffmpeg::Rational>,
    pub(super) audio_time_base: Option<ffmpeg::Rational>,
    pub(super) last_seek_target_seconds: Mutex<f64>,
    /// 定常経路の PTS 更新は `run_demux_thread` の `local_positions` で行い、
    /// 本フィールドはシーク・再接続境界での同期リセットとテスト検証用に保持する。
    pub(super) stream_positions: Mutex<(Option<f64>, Option<f64>)>,
    pub(super) reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
    #[cfg(test)]
    pub(super) after_reopen_for_reconnect_hook: Option<AfterReopenForReconnectHook>,
    #[cfg(test)]
    pub(super) after_reopen_for_seek_hook: Option<AfterReopenForReconnectHook>,
    #[cfg(test)]
    pub(super) control_wait_hook: Option<ControlWaitHook>,
}

/// 単一 Input 接続を維持し、映像・音声 packet queue へ振り分ける常駐 demuxer。
pub struct SharedPacketDemuxer {
    control_tx: mpsc::SyncSender<DemuxControl>,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    pending_controls: Arc<AtomicUsize>,
    generation: Arc<AtomicU64>,
    origin_seconds: f64,
    live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    memory: Arc<SharedPacketMemory>,
    video_queue: Option<Arc<DemuxPacketStream>>,
    audio_queue: Option<Arc<DemuxPacketStream>>,
    streams: Vec<Arc<DemuxPacketStream>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl SharedPacketDemuxer {
    pub fn open(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
    ) -> Result<OpenedDemuxer, YtbError> {
        Self::open_with_selection(input, external_cancel, forward_capacity_bytes, true, true)
    }

    /// 必要なストリームだけを購読する入力オープン。片側 decoder だけを使う
    /// 経路で未消費キューへ packet を蓄積しないようにする。
    pub fn open_with_selection(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        want_video: bool,
        want_audio: bool,
    ) -> Result<OpenedDemuxer, YtbError> {
        Self::open_with_selection_and_live(
            input,
            external_cancel,
            forward_capacity_bytes,
            want_video,
            want_audio,
            DemuxLiveConfig::default(),
        )
    }

    pub(crate) fn open_with_selection_and_live(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        want_video: bool,
        want_audio: bool,
        live: DemuxLiveConfig,
    ) -> Result<OpenedDemuxer, YtbError> {
        let memory = Arc::new(SharedPacketMemory::new(forward_capacity_bytes));
        let audio_limit =
            (!want_video && want_audio).then(|| audio_stream_sub_capacity(forward_capacity_bytes));
        Self::open_with_selection_and_memory(
            input,
            external_cancel,
            forward_capacity_bytes,
            memory,
            want_video,
            want_audio,
            StreamCapacityLimits {
                video: None,
                audio: audio_limit,
            },
            live,
        )
    }

    /// 共有 `SharedPacketMemory` と任意ストリーム単位上限を指定して入力を開く。
    /// DASH の分離映像・音声ストリーム間で単一パケット予算を共有するために使う。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_selection_and_memory(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        memory: Arc<SharedPacketMemory>,
        want_video: bool,
        want_audio: bool,
        stream_capacities: StreamCapacityLimits,
        live: DemuxLiveConfig,
    ) -> Result<OpenedDemuxer, YtbError> {
        let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let interrupt = Arc::new(AtomicBool::new(false));
        let ictx =
            open_media_input_with_interrupts(&input, Arc::clone(&cancel), Arc::clone(&interrupt))?;
        let video = want_video
            .then(|| {
                ictx.streams()
                    .best(Type::Video)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let audio = want_audio
            .then(|| {
                ictx.streams()
                    .best(Type::Audio)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let duration_seconds = if live.is_live {
            0.0
        } else if ictx.duration() > 0 {
            ictx.duration() as f64 / AV_TIME_BASE_SECONDS
        } else {
            let video_duration = video
                .as_ref()
                .map(|stream| valid_stream_duration(stream.duration, stream.time_base))
                .unwrap_or(0.0);
            let audio_duration = audio
                .as_ref()
                .map(|stream| valid_stream_duration(stream.duration, stream.time_base))
                .unwrap_or(0.0);
            video_duration.max(audio_duration)
        };
        let origin_seconds = [video.as_ref(), audio.as_ref()]
            .into_iter()
            .flatten()
            .map(DemuxStreamInfo::start_seconds)
            .reduce(if duration_seconds > 0.0 {
                f64::min
            } else {
                f64::max
            })
            .unwrap_or(0.0);
        let video_queue = video.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(
                    Arc::clone(&memory),
                    stream_capacities.video,
                )),
            )
        });
        let audio_queue = audio.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(
                    Arc::clone(&memory),
                    stream_capacities.audio,
                )),
            )
        });
        let video_stream = video_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let audio_stream = audio_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let mut streams = Vec::new();
        if let Some((_, queue)) = &video_queue {
            streams.push(Arc::clone(queue));
        }
        if let Some((_, queue)) = &audio_queue {
            streams.push(Arc::clone(queue));
        }
        let (control_tx, control_rx) = mpsc::sync_channel(DEMUX_CONTROL_CHANNEL_CAPACITY);
        let pending_controls = Arc::new(AtomicUsize::new(0));
        let generation = Arc::new(AtomicU64::new(0));
        let state = DemuxThreadState {
            input,
            cancel: Arc::clone(&cancel),
            interrupt: Arc::clone(&interrupt),
            pending_controls: Arc::clone(&pending_controls),
            generation: Arc::clone(&generation),
            video_stream,
            audio_stream,
            origin_seconds,
            duration_seconds,
            is_live: live.is_live,
            forward_capacity_bytes,
            video_time_base: video.as_ref().map(|stream| stream.time_base),
            audio_time_base: audio.as_ref().map(|stream| stream.time_base),
            last_seek_target_seconds: Mutex::new(0.0),
            stream_positions: Mutex::new((None, None)),
            reconnect_signal: live.reconnect_signal,
            #[cfg(test)]
            after_reopen_for_reconnect_hook: None,
            #[cfg(test)]
            after_reopen_for_seek_hook: None,
            #[cfg(test)]
            control_wait_hook: None,
        };
        let join = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
        let demuxer = Arc::new(Self {
            control_tx,
            cancel,
            interrupt,
            pending_controls,
            generation,
            origin_seconds,
            live_pts_anchor: live.live_pts_anchor,
            memory,
            video_queue: video_queue.map(|(_, queue)| queue),
            audio_queue: audio_queue.map(|(_, queue)| queue),
            streams,
            join: Mutex::new(Some(join)),
        });
        Ok(OpenedDemuxer {
            demuxer,
            video,
            audio,
            duration_seconds,
        })
    }

    pub fn video_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.video_queue.as_ref().map(Arc::clone)
    }

    pub fn audio_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.audio_queue.as_ref().map(Arc::clone)
    }

    pub fn generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    pub fn origin_seconds(&self) -> f64 {
        self.origin_seconds
    }

    pub fn live_pts_anchor(&self) -> Option<Arc<LivePtsAnchor>> {
        self.live_pts_anchor.clone()
    }

    /// 既存接続上で seek し、decoder 側へ ordered flush event を配信する。
    /// 直近と同じ目標への重複要求は 1 回の demux seek に統合する。
    pub fn seek(&self, target_seconds: f64) -> Result<u64, YtbError> {
        self.seek_with_cache_mode(target_seconds, false)
    }

    fn rollback_failed_enqueue(&self) {
        self.pending_controls.fetch_sub(1, Ordering::SeqCst);
        if !self.cancel.load(Ordering::SeqCst) {
            let _ = clear_interrupt_if_no_pending(&self.interrupt, &self.pending_controls);
            // 解除途中で request_stop() が cancel/interrupt を立てた場合も停止割り込みを消さない。
            if self.cancel.load(Ordering::SeqCst) {
                self.interrupt.store(true, Ordering::SeqCst);
            }
        }
    }

    fn enqueue_control(&self, control: DemuxControl) -> Result<(), YtbError> {
        // worker が制御を先に処理し終えてから interrupt が立つと、
        // 解除不能なスリープループに残る。pending_controls 加算と interrupt 通知は必ず制御投入より先に行う。
        self.pending_controls.fetch_add(1, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        match self.control_tx.try_send(control) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                self.rollback_failed_enqueue();
                Err(YtbError::InvalidInput(
                    "demuxer 制御チャネルが満杯です".into(),
                ))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.rollback_failed_enqueue();
                Err(YtbError::InvalidInput(
                    "demuxer 制御チャネルが閉じています".into(),
                ))
            }
        }
    }

    pub fn seek_with_cache_mode(
        &self,
        target_seconds: f64,
        cache_leading_frames: bool,
    ) -> Result<u64, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        // 共有 generation は投入拒否時・シーク失敗時の世代不一致窓や巻き戻し競合を避けるため、
        // JumpToLive と同様に demux ワーカースレッドの適用確定時にのみ採番する。
        self.enqueue_control(DemuxControl::Seek {
            target_seconds,
            cache_leading_frames,
            ack: ack_tx,
        })?;
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        let result = ack_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| YtbError::InvalidInput("demuxer seek がタイムアウトしました".into()))?;
        let generation = result.map_err(YtbError::InvalidInput)?;
        Ok(generation)
    }

    /// ライブ配信の既存入力を再オープンして最新位置へ復帰し、
    /// 各ストリームの旧パケットキューを破棄したうえで `DemuxEvent::LiveJump` を配信する。
    pub fn jump_to_live(&self, jump_id: u64, target_master_seconds: f64) -> Result<u64, YtbError> {
        self.jump_to_live_with_timeout(jump_id, target_master_seconds, LIVE_JUMP_TIMEOUT)
    }

    pub(crate) fn jump_to_live_with_timeout(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
        timeout: Duration,
    ) -> Result<u64, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let (ack_tx, ack_rx) = mpsc::channel();
        self.enqueue_control(DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted: Arc::clone(&aborted),
            ack: ack_tx,
            two_phase: None,
        })?;
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        let result = match ack_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                // タイムアウト時は進行中の reopen_input へ中断を通知し、遅延完了した
                // LiveJump が後追いでコミットされるのを防ぐ。
                aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.memory.wake();
                for stream in &self.streams {
                    stream.wake();
                }
                return Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰がタイムアウトしました".into(),
                ));
            }
        };
        result.map_err(YtbError::InvalidInput)
    }

    /// 2 相コミットでライブ復帰の準備（`reopen_input` のみ）を完了させる。
    /// split DASH で映像・音声双方の `reopen_input` 成功を確認してから一括確定するために使う。
    pub fn prepare_live_jump(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
    ) -> Result<PreparedLiveJump, YtbError> {
        self.prepare_live_jump_with_timeout(jump_id, target_master_seconds, LIVE_JUMP_TIMEOUT)
    }

    pub(crate) fn prepare_live_jump_with_timeout(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
        timeout: Duration,
    ) -> Result<PreparedLiveJump, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let (ack_tx, ack_rx) = mpsc::channel();
        let (commit_tx, commit_rx) = mpsc::channel();
        let (commit_ack_tx, commit_ack_rx) = mpsc::channel();
        self.enqueue_control(DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted: Arc::clone(&aborted),
            ack: ack_tx,
            two_phase: Some(LiveJumpTwoPhase {
                commit_rx,
                commit_ack: commit_ack_tx,
            }),
        })?;
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        match ack_rx.recv_timeout(timeout) {
            Ok(Ok(_)) => Ok(PreparedLiveJump {
                aborted,
                interrupt: Arc::clone(&self.interrupt),
                memory: Arc::clone(&self.memory),
                streams: self.streams.clone(),
                commit_tx: Some(commit_tx),
                commit_ack_rx,
            }),
            Ok(Err(error)) => Err(YtbError::InvalidInput(error)),
            Err(_) => {
                aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.memory.wake();
                for stream in &self.streams {
                    stream.wake();
                }
                Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰がタイムアウトしました".into(),
                ))
            }
        }
    }

    /// ブロッキング `join()` を行わずに停止フラグと起床だけを送出する。
    /// 連続切替時の `previous_teardown` オーバーラップで旧接続を即座に中断するために使う。
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        // 有界制御チャネルが満杯でも停止経路でブロックしないよう try_send とする。
        // cancel=true は上で確定済みのため、worker は既存キューを処理せず即終了する。
        let _ = self.control_tx.try_send(DemuxControl::Stop);
        self.memory.wake();
        for stream in &self.streams {
            stream.close();
        }
    }

    pub fn stop(&self) {
        self.request_stop();
        let join = crate::sync::lock_or_recover(&self.join).take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

impl Drop for SharedPacketDemuxer {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(join) = crate::sync::lock_or_recover(&self.join).take() {
            let _ = join.join();
        }
    }
}

fn run_demux_thread(
    mut ictx: Input,
    state: DemuxThreadState,
    control_rx: mpsc::Receiver<DemuxControl>,
) {
    let mut eof = false;
    let mut local_positions: (Option<f64>, Option<f64>) = (None, None);
    let mut reconnect = ReconnectTracker::default();
    loop {
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            match control_rx.recv() {
                Ok(control) => {
                    #[cfg(test)]
                    if let Some(hook) = state.control_wait_hook.as_ref() {
                        hook(&state, ControlWaitPoint::EofRecv);
                    }
                    if state.cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if process_control(&mut ictx, &state, control, &mut eof, &mut local_positions)
                        || eof
                    {
                        reconnect.reset_all();
                    }
                }
                Err(_) => return,
            }
            continue;
        }
        let mut received_any_control = false;
        while let Ok(control) = control_rx.try_recv() {
            #[cfg(test)]
            if let Some(hook) = state.control_wait_hook.as_ref() {
                hook(&state, ControlWaitPoint::TryRecvDrain);
            }
            if state.cancel.load(Ordering::Acquire) {
                return;
            }
            received_any_control = true;
            if process_control(&mut ictx, &state, control, &mut eof, &mut local_positions) || eof {
                reconnect.reset_all();
            }
        }
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            continue;
        }
        if reconnect.needs_reopen && !eof {
            // バックオフ中断直後の送信側 `interrupt.store(true)` と `control_tx.send` の隙間を吸収する。
            if !received_any_control {
                #[cfg(test)]
                if let Some(hook) = state.control_wait_hook.as_ref() {
                    hook(&state, ControlWaitPoint::BeforeReconnectRecvTimeout);
                }
                match control_rx.recv_timeout(RECONNECT_BACKOFF_POLL_INTERVAL) {
                    Ok(control) => {
                        #[cfg(test)]
                        if let Some(hook) = state.control_wait_hook.as_ref() {
                            hook(&state, ControlWaitPoint::ReconnectRecvTimeout);
                        }
                        if state.cancel.load(Ordering::Acquire) {
                            return;
                        }
                        if process_control(
                            &mut ictx,
                            &state,
                            control,
                            &mut eof,
                            &mut local_positions,
                        ) || eof
                        {
                            reconnect.reset_all();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            if state.cancel.load(Ordering::Acquire) {
                return;
            }
            if !reconnect.needs_reopen || eof {
                continue;
            }
            if !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls) {
                thread::yield_now();
                continue;
            }
            let origin_error = reconnect
                .pending_origin_error
                .clone()
                .unwrap_or_else(|| "入力読み取りが中断されました".to_string());
            let resume_target = reconnect.resume_target_for_pending(
                current_stream_pts(local_positions),
                resume_position_after_reopen(&state, local_positions),
            );
            let episode = reconnect.episodes.max(1);
            match attempt_reconnect_episode(
                &mut ictx,
                &state,
                &origin_error,
                resume_target,
                episode,
            ) {
                ReconnectEpisodeOutcome::Reconnected => {
                    local_positions = (None, None);
                    reconnect.needs_reopen = false;
                    reconnect.pending_origin_error = None;
                }
                ReconnectEpisodeOutcome::Interrupted => {
                    reconnect.needs_reopen = true;
                }
                ReconnectEpisodeOutcome::Cancelled => return,
                ReconnectEpisodeOutcome::Failed => {
                    reconnect.needs_reopen = false;
                    reconnect.pending_origin_error = None;
                    reconnect.clear_premature_eof_recheck();
                    eof = true;
                }
            }
            continue;
        }
        // 未処理の制御要求（send 進行中を含む）と競合して interrupt を消すと
        // 直後の push_packet 待機で Lost-Wakeup が起きるため、pending_controls を SeqCst で再確認する。
        if !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls) {
            thread::yield_now();
            continue;
        }
        let mut packet = Packet::empty();
        match packet.read(&mut ictx) {
            Ok(()) => {
                let index = packet.stream();
                let target = if state
                    .video_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.video_stream.as_ref().map(|(_, queue)| queue)
                } else if state
                    .audio_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.audio_stream.as_ref().map(|(_, queue)| queue)
                } else {
                    None
                };
                if let Some(queue) = target {
                    note_packet_position(&state, &mut local_positions, index, &packet);
                    if reconnect.premature_eof_recheck_pending {
                        reconnect
                            .note_premature_eof_recheck_progress(max_stream_pts(local_positions));
                    }
                    reconnect
                        .note_packet_progress(state.is_live, current_stream_pts(local_positions));
                    // 片側キューのバックプレッシャで他方ストリームを読めなくなる
                    // 循環待ちを避ける。相手キューが空の間だけ通常上限の 4 倍まで
                    // 読み進め、音声 clock が進めば映像キュー側の解放へ繋げる。
                    let other_queue = if state.video_stream.as_ref().is_some_and(
                        |(stream_index, target_queue)| {
                            *stream_index == index && Arc::ptr_eq(target_queue, queue)
                        },
                    ) {
                        state.audio_stream.as_ref().map(|(_, queue)| queue.as_ref())
                    } else {
                        state.video_stream.as_ref().map(|(_, queue)| queue.as_ref())
                    };
                    let overflow_bytes = state
                        .forward_capacity_bytes
                        .saturating_add(OVERFLOW_EXTRA_BYTES);
                    let other_starving =
                        other_queue.is_some_and(DemuxPacketStream::is_empty_atomic);
                    let overflow_capacity = other_starving.then_some(overflow_bytes);
                    let peer_overflow = other_queue.map(|peer| (peer, overflow_bytes));
                    if !queue.push_packet(
                        packet,
                        &state.cancel,
                        &state.interrupt,
                        overflow_capacity,
                        peer_overflow,
                    ) && state.cancel.load(Ordering::Acquire)
                    {
                        return;
                    }
                }
            }
            Err(ffmpeg::Error::Eof) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let is_remote = is_remote_http_location(&state.input.location);
                let current_pts = current_stream_pts(local_positions);
                let latest_position = current_pts
                    .unwrap_or_else(|| resume_position_after_reopen(&state, local_positions))
                    .max(0.0);
                // 複合コンテナで片側トラック（例: 音声）だけ先に終わっても、他方トラックが
                // コンテナ終端付近まで読めていれば真の EOF のため max_stream_pts で判定する。
                let eof_position = max_stream_pts(local_positions)
                    .unwrap_or_else(|| resume_position_after_reopen(&state, local_positions))
                    .max(0.0);
                let premature = is_premature_remote_eof(
                    is_remote,
                    state.is_live,
                    state.duration_seconds,
                    eof_position,
                );
                if !premature || reconnect.premature_eof_recheck_pending {
                    // 正常な終端、または premature EOF 再接続後のシーク再読込で
                    // 前回 EOF 位置より先へ進めず再び EOF になった場合は
                    // 真の短尺トラック終端として正常 EOF を確定する。
                    reconnect.clear_premature_eof_recheck();
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                tracing::warn!(
                    stage = "demux",
                    latest_position = eof_position,
                    duration_seconds = state.duration_seconds,
                    "リモート入力が終端手前で EOF を返したため再接続を試行します"
                );
                let origin_error = format!(
                    "リモート入力が終端手前 ({eof_position:.1}s / {:.1}s) で EOF に達しました",
                    state.duration_seconds
                );
                let Some(resume_target) = reconnect.begin_episode(current_pts, latest_position)
                else {
                    tracing::warn!(
                        stage = "demux",
                        episodes = reconnect.episodes,
                        latest_position = eof_position,
                        duration_seconds = state.duration_seconds,
                        "premature EOF による demux 再接続エピソード上限に達しました"
                    );
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {origin_error}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                };
                reconnect.begin_premature_eof_recheck(eof_position);
                match attempt_reconnect_episode(
                    &mut ictx,
                    &state,
                    &origin_error,
                    resume_target,
                    reconnect.episodes,
                ) {
                    ReconnectEpisodeOutcome::Reconnected => {
                        local_positions = (None, None);
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                    }
                    ReconnectEpisodeOutcome::Interrupted => {
                        reconnect.needs_reopen = true;
                        reconnect.pending_origin_error = Some(origin_error);
                    }
                    ReconnectEpisodeOutcome::Cancelled => return,
                    ReconnectEpisodeOutcome::Failed => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                        reconnect.clear_premature_eof_recheck();
                        eof = true;
                    }
                }
            }
            Err(ffmpeg::Error::InvalidData) => {}
            Err(error) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let error_text = redact_manifest_error_text(&error.to_string());
                let current_pts = current_stream_pts(local_positions);
                let latest_position = current_pts
                    .unwrap_or_else(|| resume_position_after_reopen(&state, local_positions))
                    .max(0.0);
                let eof_position = max_stream_pts(local_positions)
                    .unwrap_or_else(|| resume_position_after_reopen(&state, local_positions))
                    .max(0.0);
                // 評価順: near_eof -> 確定 HTTP 4xx -> 非リモート即エラー -> reconnect_episodes 上限
                let near_eof = !state.is_live
                    && state.duration_seconds.is_finite()
                    && state.duration_seconds > 0.0
                    && eof_position >= (state.duration_seconds - 0.3).max(0.0);
                if near_eof {
                    // HTTP サーバによっては最終バイト直後の close が read error として
                    // surface する。既に終端まで読めているなら再接続せず EOF として扱う。
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                if is_permanent_http_ffmpeg_error(&error)
                    || is_permanent_http_client_error_message(&error_text)
                {
                    tracing::warn!(
                        stage = "demux",
                        error = %error_text,
                        "確定 HTTP 4xx エラーを受信したため同一 URL バックオフ再接続を省略します"
                    );
                    broadcast_error(&state, error_text);
                    eof = true;
                    continue;
                }
                if !is_remote_http_location(&state.input.location) {
                    tracing::warn!(
                        stage = "demux",
                        error = %error_text,
                        "非リモート入力の読み取り失敗のため再接続を省略します"
                    );
                    broadcast_error(&state, format!("入力読み取りに失敗: {error_text}"));
                    eof = true;
                    continue;
                }
                let Some(resume_target) = reconnect.begin_episode(current_pts, latest_position)
                else {
                    tracing::warn!(
                        stage = "demux",
                        episodes = reconnect.episodes,
                        error = %error_text,
                        "demux 再接続エピソード上限に達しました"
                    );
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {error_text}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                };
                match attempt_reconnect_episode(
                    &mut ictx,
                    &state,
                    &error_text,
                    resume_target,
                    reconnect.episodes,
                ) {
                    ReconnectEpisodeOutcome::Reconnected => {
                        local_positions = (None, None);
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                    }
                    ReconnectEpisodeOutcome::Interrupted => {
                        reconnect.needs_reopen = true;
                        reconnect.pending_origin_error = Some(error_text);
                    }
                    ReconnectEpisodeOutcome::Cancelled => return,
                    ReconnectEpisodeOutcome::Failed => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                        eof = true;
                    }
                }
            }
        }
    }
}
