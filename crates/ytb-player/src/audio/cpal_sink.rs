use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{HostTrait, StreamTrait};

use crate::error::YtbError;
use crate::model::{AudioSpec, OutputSampleFormat};

use super::callback::build_cpal_stream;
use super::device::{find_output_device, output_config_for_device};
use super::shared::{
    make_wake_notifier, notify_cpal_wake, ActiveAudioBinding, PendingEofSlot, PlaybackShared,
    CPAL_SILENCE_DRAIN_CALLBACKS,
};
use super::{AudioSink, AudioSinkHandle};

/// 一時停止・EOF・デタッチ通知後に `stream.pause()` を遅延させる無音ドレイン猶予。
/// 67ms 程度の連続動画切替ではストリームを止めずに温存しつつ、EOF 末尾 10〜20ms の
/// 音切れと WASAPI バッファ内旧音声残留を同時に防ぐ。
const CPAL_SILENCE_DRAIN_GRACE: Duration = Duration::from_millis(80);
/// コールバック周期が長い環境でも確実に `stream.pause()` へ移行するための猶予上限。
const CPAL_SILENCE_DRAIN_MAX_GRACE: Duration = Duration::from_millis(100);

/// 同一デバイス・同一 `AudioSpec` の連続遷移で再利用する CPAL 出力スロット。
pub(super) struct PersistentCpalSlot {
    pub(super) device_name: String,
    pub(super) spec: AudioSpec,
    pub(super) binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    pub(super) stop_stream: Arc<AtomicBool>,
    pub(super) stream_failed: Arc<AtomicBool>,
    pub(super) silent_callbacks: Arc<AtomicU32>,
    pub(super) pending_eof: Arc<PendingEofSlot>,
    pub(super) wake: Arc<(Mutex<bool>, Condvar)>,
    pub(super) join: Option<JoinHandle<()>>,
}

impl PersistentCpalSlot {
    pub(super) fn is_reusable_for(&self, device_name: &str, spec: AudioSpec) -> bool {
        self.device_name == device_name
            && self.spec == spec
            && !self.stop_stream.load(Ordering::Acquire)
            && !self.stream_failed.load(Ordering::Acquire)
    }

    pub(super) fn bind(
        &self,
        binding_id: u64,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> AudioSinkHandle {
        let output_epoch = playback.output_epoch();
        playback.set_state_notify(Some(make_wake_notifier(&self.wake)));
        self.silent_callbacks.store(0, Ordering::Release);
        {
            let mut guard = crate::sync::lock_or_recover(&self.binding);
            self.pending_eof.clear();
            if let Some(previous) = guard.replace(ActiveAudioBinding {
                binding_id,
                playback,
                output_epoch,
                on_eof: Arc::new(Mutex::new(on_eof)),
            }) {
                previous.playback.set_state_notify(None);
            }
        }
        notify_cpal_wake(&self.wake);
        let binding = Arc::clone(&self.binding);
        let detach_pending_eof = Arc::clone(&self.pending_eof);
        let detach_wake = Arc::clone(&self.wake);
        AudioSinkHandle {
            join: None,
            detach: Some(Box::new(move || {
                let detached = {
                    let mut guard = crate::sync::lock_or_recover(&binding);
                    if guard.as_ref().is_some_and(|b| b.binding_id == binding_id) {
                        detach_pending_eof.clear();
                        if let Some(prev) = guard.take() {
                            prev.playback.set_state_notify(None);
                        }
                        true
                    } else {
                        false
                    }
                };
                if detached {
                    notify_cpal_wake(&detach_wake);
                }
            })),
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        crate::sync::lock_or_recover(&self.binding).is_none()
    }

    fn shutdown(&mut self) {
        {
            let mut guard = crate::sync::lock_or_recover(&self.binding);
            self.pending_eof.clear();
            if let Some(prev) = guard.take() {
                prev.playback.set_state_notify(None);
            }
        }
        self.stop_stream.store(true, Ordering::Release);
        notify_cpal_wake(&self.wake);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for PersistentCpalSlot {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// cpal の既定出力デバイスを使うシンク。
/// 同一出力デバイスかつ同一 `AudioSpec` の連続遷移では `cpal::Stream` を温存し、
/// コールバック参照先のみを差し替えることで WASAPI 再初期化遅延を抑える。
pub struct CpalAudioSink {
    spec: AudioSpec,
    active_slot: Mutex<Option<PersistentCpalSlot>>,
    next_binding_id: AtomicU64,
}

impl CpalAudioSink {
    pub fn new() -> Result<Self, YtbError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
        })?;
        let (spec, _) = output_config_for_device(&device)?;
        Ok(Self {
            spec,
            active_slot: Mutex::new(None),
            next_binding_id: AtomicU64::new(1),
        })
    }
}

impl Drop for CpalAudioSink {
    fn drop(&mut self) {
        let mut slot = crate::sync::lock_or_recover(&self.active_slot);
        if let Some(mut active) = slot.take() {
            active.shutdown();
        }
    }
}

impl AudioSink for CpalAudioSink {
    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.start_on_device(playback, "auto", on_eof)
    }

    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto" || find_output_device(device_name).is_ok()
    }

    fn list_output_devices(&self) -> Vec<(String, String)> {
        super::enumerate_cpal_output_devices()
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        let binding_id = self.next_binding_id.fetch_add(1, Ordering::Relaxed);
        let mut active_guard = crate::sync::lock_or_recover(&self.active_slot);
        if let Some(slot) = active_guard.as_ref() {
            if slot.is_reusable_for(device_name, playback.track.spec) {
                return Ok(slot.bind(binding_id, playback, on_eof));
            }
        }
        if let Some(mut previous) = active_guard.take() {
            previous.shutdown();
        }
        let device = if device_name == "auto" {
            cpal::default_host()
                .default_output_device()
                .ok_or_else(|| {
                    YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
                })?
        } else {
            find_output_device(device_name)?
        };
        let (spec, sample_format) = output_config_for_device(&device)?;
        let (slot, handle) = start_persistent_cpal_output(
            device_name.to_string(),
            device,
            spec,
            sample_format,
            binding_id,
            playback,
            on_eof,
        )?;
        *active_guard = Some(slot);
        Ok(handle)
    }

    fn release_idle_stream(&self) {
        let mut active_guard = crate::sync::lock_or_recover(&self.active_slot);
        if active_guard
            .as_ref()
            .is_some_and(PersistentCpalSlot::is_idle)
        {
            if let Some(mut slot) = active_guard.take() {
                slot.shutdown();
            }
        }
    }
}

fn start_persistent_cpal_output(
    device_name: String,
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding_id: u64,
    playback: Arc<PlaybackShared>,
    on_eof: Box<dyn Fn(u64) + Send>,
) -> Result<(PersistentCpalSlot, AudioSinkHandle), YtbError> {
    let output_epoch = playback.output_epoch();
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stream_failed = Arc::new(AtomicBool::new(false));
    let silent_callbacks = Arc::new(AtomicU32::new(0));
    let pending_eof = Arc::new(PendingEofSlot::new());
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    playback.set_state_notify(Some(make_wake_notifier(&wake)));
    let binding = Arc::new(Mutex::new(Some(ActiveAudioBinding {
        binding_id,
        playback,
        output_epoch,
        on_eof: Arc::new(Mutex::new(on_eof)),
    })));
    let (startup_tx, startup_rx) = sync_channel(1);
    let join = thread::spawn({
        let device_name = device_name.clone();
        let binding = Arc::clone(&binding);
        let stop_stream = Arc::clone(&stop_stream);
        let stream_failed = Arc::clone(&stream_failed);
        let silent_callbacks = Arc::clone(&silent_callbacks);
        let pending_eof = Arc::clone(&pending_eof);
        let wake = Arc::clone(&wake);
        move || {
            run_cpal_sink(
                device_name,
                device,
                spec,
                sample_format,
                binding,
                stop_stream,
                stream_failed,
                silent_callbacks,
                pending_eof,
                wake,
                startup_tx,
            );
        }
    });
    match startup_rx.recv() {
        Ok(Ok(())) => {
            let detach_binding = Arc::clone(&binding);
            let detach_pending_eof = Arc::clone(&pending_eof);
            let detach_wake = Arc::clone(&wake);
            let handle = AudioSinkHandle {
                join: None,
                detach: Some(Box::new(move || {
                    let detached = {
                        let mut guard = crate::sync::lock_or_recover(&detach_binding);
                        if guard.as_ref().is_some_and(|b| b.binding_id == binding_id) {
                            detach_pending_eof.clear();
                            if let Some(prev) = guard.take() {
                                prev.playback.set_state_notify(None);
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if detached {
                        notify_cpal_wake(&detach_wake);
                    }
                })),
            };
            let slot = PersistentCpalSlot {
                device_name,
                spec,
                binding,
                stop_stream,
                stream_failed,
                silent_callbacks,
                pending_eof,
                wake,
                join: Some(join),
            };
            Ok((slot, handle))
        }
        Ok(Err(error)) => {
            if let Some(prev) = crate::sync::lock_or_recover(&binding).take() {
                prev.playback.set_state_notify(None);
            }
            let _ = join.join();
            Err(error)
        }
        Err(_) => {
            if let Some(prev) = crate::sync::lock_or_recover(&binding).take() {
                prev.playback.set_state_notify(None);
            }
            let _ = join.join();
            Err(YtbError::InvalidInput(
                "音声出力スレッドが開始前に終了しました".to_string(),
            ))
        }
    }
}

fn should_stream_be_inactive(binding: &Mutex<Option<ActiveAudioBinding>>) -> bool {
    let guard = crate::sync::lock_or_recover(binding);
    let Some(active) = guard.as_ref() else {
        return true;
    };
    let control = active.playback.control();
    control.stop
        || control.output_epoch != active.output_epoch
        || control.paused
        || active.playback.is_eof()
}

#[allow(clippy::too_many_arguments)]
fn build_cpal_stream_for_format(
    device: &cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
) -> Result<cpal::Stream, YtbError> {
    let config = cpal::StreamConfig {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    match sample_format {
        OutputSampleFormat::F32 => build_cpal_stream::<f32>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::I16 => build_cpal_stream::<i16>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::U16 => build_cpal_stream::<u16>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
        OutputSampleFormat::I32 => build_cpal_stream::<i32>(
            device,
            config,
            binding,
            stream_failed,
            callback_failed,
            silent_callbacks,
            pending_eof,
            wake,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_cpal_stream_with_auto_fallback(
    device_name: &str,
    binding: &Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: &Arc<AtomicBool>,
    callback_failed: &Arc<AtomicBool>,
    silent_callbacks: &Arc<AtomicU32>,
    pending_eof: &Arc<PendingEofSlot>,
    wake: &Arc<(Mutex<bool>, Condvar)>,
) -> Result<cpal::Stream, YtbError> {
    let mut candidates: Vec<(&str, cpal::Device)> = Vec::new();
    if device_name != "auto" {
        if let Ok(device) = find_output_device(device_name) {
            candidates.push((device_name, device));
        }
    }
    if let Some(default_device) = cpal::default_host().default_output_device() {
        candidates.push(("auto", default_device));
    }
    let mut last_error = None;
    for (candidate_name, device) in candidates {
        match output_config_for_device(&device).and_then(|(spec, sample_format)| {
            let stream = build_cpal_stream_for_format(
                &device,
                spec,
                sample_format,
                Arc::clone(binding),
                Arc::clone(stream_failed),
                Arc::clone(callback_failed),
                Arc::clone(silent_callbacks),
                Arc::clone(pending_eof),
                Arc::clone(wake),
            )?;
            stream.play().map_err(|error| {
                YtbError::InvalidInput(format!("音声出力を再開できません: {error}"))
            })?;
            Ok(stream)
        }) {
            Ok(stream) => {
                if candidate_name != device_name {
                    tracing::warn!(
                        %device_name,
                        "再開時の stream.play() 失敗後に auto 既定音声出力へ退避して再構築しました"
                    );
                }
                return Ok(stream);
            }
            Err(error) => {
                last_error = Some(error);
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())))
}

pub(super) trait CpalStreamControl {
    fn pause_stream(&mut self) -> Result<(), String>;
    fn play_stream(&mut self) -> Result<(), String>;
    fn rebuild_after_play_failure(&mut self) -> Result<(), String>;
}

struct LiveCpalStreamControl {
    device_name: String,
    stream: Option<cpal::Stream>,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stream_failed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl CpalStreamControl for LiveCpalStreamControl {
    fn pause_stream(&mut self) -> Result<(), String> {
        let Some(stream) = self.stream.as_ref() else {
            return Err("stream already dropped".to_string());
        };
        stream.pause().map_err(|error| error.to_string())
    }

    fn play_stream(&mut self) -> Result<(), String> {
        let Some(stream) = self.stream.as_ref() else {
            return Err("stream already dropped".to_string());
        };
        stream.play().map_err(|error| error.to_string())
    }

    fn rebuild_after_play_failure(&mut self) -> Result<(), String> {
        // 旧ストリームを必ず解放してから再構築（必要なら auto 退避）を試みる。
        self.stream.take();
        self.callback_failed.store(false, Ordering::Release);
        let rebuilt = rebuild_cpal_stream_with_auto_fallback(
            &self.device_name,
            &self.binding,
            &self.stream_failed,
            &self.callback_failed,
            &self.silent_callbacks,
            &self.pending_eof,
            &self.wake,
        )
        .map_err(|error| error.to_string())?;
        self.stream = Some(rebuilt);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_cpal_control_loop(
    controller: &mut impl CpalStreamControl,
    binding: &Mutex<Option<ActiveAudioBinding>>,
    stop_stream: &AtomicBool,
    stream_failed: &AtomicBool,
    callback_failed: &AtomicBool,
    silent_callbacks: &AtomicU32,
    pending_eof: &PendingEofSlot,
    wake: &(Mutex<bool>, Condvar),
    drain_grace: Duration,
    drain_max_grace: Duration,
    drain_callbacks: u32,
) {
    let mut stream_paused = false;
    let mut inactive_since: Option<Instant> = None;
    let mut last_dispatched_eof: Option<(u64, u64)> = None;
    let (lock, cvar) = wake;

    loop {
        // RT コールバックからオフロードされた EOF 通知を制御スレッド側で実行する。
        // post / clear / take をすべて binding ロック保持下で排他して torn read を防ぎ、
        // binding / wake ロックを解放した状態でコールバックを呼び出す。
        if pending_eof.is_pending() {
            let pending_callback = {
                let guard = crate::sync::lock_or_recover(binding);
                pending_eof.take().and_then(|(pending_binding_id, epoch)| {
                    if last_dispatched_eof == Some((pending_binding_id, epoch)) {
                        return None;
                    }
                    guard
                        .as_ref()
                        .filter(|active| active.binding_id == pending_binding_id)
                        .map(|active| (pending_binding_id, epoch, Arc::clone(&active.on_eof)))
                })
            };
            if let Some((pending_binding_id, epoch, on_eof)) = pending_callback {
                last_dispatched_eof = Some((pending_binding_id, epoch));
                (crate::sync::lock_or_recover(&on_eof))(epoch);
            }
        }
        if stop_stream.load(Ordering::Acquire) || callback_failed.load(Ordering::Acquire) {
            break;
        }
        let inactive = should_stream_be_inactive(binding);
        if inactive {
            if !stream_paused {
                let start = *inactive_since.get_or_insert_with(Instant::now);
                let elapsed = start.elapsed();
                let silent = silent_callbacks.load(Ordering::Acquire);
                let drained = (elapsed >= drain_grace && silent >= drain_callbacks)
                    || elapsed >= drain_max_grace;
                if drained {
                    // wake ロック解放状態で stream.pause() を実行し、エラーコールバックとの相互デッドロックを防ぐ。
                    if let Err(error) = controller.pause_stream() {
                        tracing::warn!(%error, "cpal stream.pause() に失敗したため再構築へ移行");
                        stream_failed.store(true, Ordering::Release);
                        break;
                    }
                    stream_paused = true;
                    inactive_since = None;
                }
            }
        } else {
            inactive_since = None;
            if stream_paused {
                // wake ロック解放状態で stream.play() を実行する。
                if let Err(error) = controller.play_stream() {
                    tracing::warn!(%error, "cpal stream.play() に失敗したため stream_failed を立てて再構築へ移行");
                    stream_failed.store(true, Ordering::Release);
                    if let Err(rebuild_error) = controller.rebuild_after_play_failure() {
                        tracing::warn!(error = %rebuild_error, "cpal ストリーム再構築に失敗");
                        break;
                    }
                }
                stream_paused = false;
                silent_callbacks.store(0, Ordering::Release);
            }
        }

        let mut signaled = crate::sync::lock_or_recover(lock);
        if stop_stream.load(Ordering::Acquire) || callback_failed.load(Ordering::Acquire) {
            break;
        }
        if *signaled || pending_eof.is_pending() {
            *signaled = false;
            continue;
        }
        if let Some(start) = inactive_since {
            let target_grace = if silent_callbacks.load(Ordering::Acquire) >= drain_callbacks {
                drain_grace
            } else {
                drain_max_grace
            };
            if let Some(remaining) = target_grace.checked_sub(start.elapsed()) {
                let (next, _) = crate::sync::wait_timeout_or_recover(cvar, signaled, remaining);
                signaled = next;
                *signaled = false;
            }
        } else {
            signaled = crate::sync::wait_or_recover(cvar, signaled);
            *signaled = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cpal_sink(
    device_name: String,
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    binding: Arc<Mutex<Option<ActiveAudioBinding>>>,
    stop_stream: Arc<AtomicBool>,
    stream_failed: Arc<AtomicBool>,
    silent_callbacks: Arc<AtomicU32>,
    pending_eof: Arc<PendingEofSlot>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    startup_tx: std::sync::mpsc::SyncSender<Result<(), YtbError>>,
) {
    let callback_failed = Arc::new(AtomicBool::new(false));
    let stream = match build_cpal_stream_for_format(
        &device,
        spec,
        sample_format,
        Arc::clone(&binding),
        Arc::clone(&stream_failed),
        Arc::clone(&callback_failed),
        Arc::clone(&silent_callbacks),
        Arc::clone(&pending_eof),
        Arc::clone(&wake),
    ) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = startup_tx.send(Err(error));
            return;
        }
    };
    if let Err(error) = stream.play() {
        let _ = startup_tx.send(Err(YtbError::InvalidInput(format!(
            "音声出力を開始できません: {error}"
        ))));
        return;
    }
    let _ = startup_tx.send(Ok(()));
    let mut controller = LiveCpalStreamControl {
        device_name,
        stream: Some(stream),
        binding: Arc::clone(&binding),
        stream_failed: Arc::clone(&stream_failed),
        callback_failed: Arc::clone(&callback_failed),
        silent_callbacks: Arc::clone(&silent_callbacks),
        pending_eof: Arc::clone(&pending_eof),
        wake: Arc::clone(&wake),
    };
    run_cpal_control_loop(
        &mut controller,
        &binding,
        &stop_stream,
        &stream_failed,
        &callback_failed,
        &silent_callbacks,
        &pending_eof,
        &wake,
        CPAL_SILENCE_DRAIN_GRACE,
        CPAL_SILENCE_DRAIN_MAX_GRACE,
        CPAL_SILENCE_DRAIN_CALLBACKS,
    );
    drop(controller);
}
