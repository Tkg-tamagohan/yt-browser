use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use crate::error::YtbError;
use crate::model::AudioSpec;

use super::null_sink::NullAudioSink;
use super::shared::PlaybackShared;
use super::{select_audio_sink, AudioSink, AudioSinkHandle};

/// バックグラウンドスレッド（Windows では MTA COM）で `select_audio_sink()` を
/// `OnceLock` 初期化する遅延音声シンク。起動時のウィンドウ作成・IPC 待受と
/// WASAPI 初期化を完全並列化する。
pub(super) struct DeferredAudioSink {
    pub(super) ready: Arc<OnceLock<Arc<dyn AudioSink>>>,
    pub(super) waiter: Arc<(Mutex<bool>, Condvar)>,
}

pub(super) struct DeferredWakeGuard(pub(super) Arc<(Mutex<bool>, Condvar)>);

impl Drop for DeferredWakeGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = crate::sync::lock_or_recover(lock);
        *done = true;
        drop(done);
        cvar.notify_all();
    }
}

impl DeferredAudioSink {
    pub(super) fn spawn() -> Arc<dyn AudioSink> {
        if std::env::var("YTB_PLAYER_AUDIO").ok().as_deref() == Some("null") {
            return Arc::new(NullAudioSink::new());
        }
        let ready: Arc<OnceLock<Arc<dyn AudioSink>>> = Arc::new(OnceLock::new());
        let waiter = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_ready = Arc::clone(&ready);
        let bg_waiter = Arc::clone(&waiter);
        if let Err(error) = thread::Builder::new()
            .name("ytb-audio-init".to_string())
            .spawn(move || {
                // select_audio_sink() がパニックした場合でも待機側を確実に起床させる。
                let _wake_guard = DeferredWakeGuard(bg_waiter);
                let sink = select_audio_sink();
                let _ = bg_ready.set(sink);
            })
        {
            tracing::warn!(%error, "音声シンク初期化スレッド起動失敗のため同期初期化へ退避");
            let _wake_guard = DeferredWakeGuard(Arc::clone(&waiter));
            let _ = ready.set(select_audio_sink());
        }
        Arc::new(Self { ready, waiter })
    }

    pub(super) fn inner(&self) -> &Arc<dyn AudioSink> {
        if let Some(sink) = self.ready.get() {
            return sink;
        }
        let (lock, cvar) = &*self.waiter;
        let mut done = crate::sync::lock_or_recover(lock);
        while !*done {
            done = crate::sync::wait_or_recover(cvar, done);
        }
        self.ready.get_or_init(|| {
            tracing::error!(
                "deferred audio sink initialization failed; falling back to NullAudioSink"
            );
            Arc::new(NullAudioSink::new())
        })
    }
}

impl AudioSink for DeferredAudioSink {
    fn spec(&self) -> AudioSpec {
        self.inner().spec()
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.inner().start(playback, on_eof)
    }

    fn supports_output_device(&self, device_name: &str) -> bool {
        if device_name == "auto" {
            return true;
        }
        self.inner().supports_output_device(device_name)
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.inner().start_on_device(playback, device_name, on_eof)
    }

    fn release_idle_stream(&self) {
        if let Some(sink) = self.ready.get() {
            sink.release_idle_stream();
        }
    }

    fn list_output_devices(&self) -> Vec<(String, String)> {
        self.inner().list_output_devices()
    }
}
