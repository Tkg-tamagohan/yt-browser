use std::sync::Arc;
use std::thread::JoinHandle;

use cpal::traits::HostTrait;

use crate::error::YtbError;
use crate::model::AudioSpec;

mod callback;
mod cpal_sink;
mod deferred;
mod device;
mod null_sink;
mod shared;
#[cfg(test)]
mod tests;

pub use cpal_sink::CpalAudioSink;
pub use null_sink::NullAudioSink;
pub use shared::{ContiguousScratch, PlaybackShared, SpeedResampleState};

use device::{output_device_description, output_device_name};

#[cfg(test)]
use crate::model::{AudioTrack, PlaybackControl, StreamingPcmBuffer};
#[cfg(test)]
use callback::{
    fill_from_active_binding, fill_from_active_binding_with_state, fill_output,
    mapped_input_sample, CallbackFadeState, CPAL_PAUSE_FADEOUT_MS,
};
#[cfg(test)]
use cpal::{FromSample, Sample};
#[cfg(test)]
use cpal_sink::{run_cpal_control_loop, CpalStreamControl, PersistentCpalSlot};
#[cfg(test)]
use deferred::{DeferredAudioSink, DeferredWakeGuard};
#[cfg(test)]
use device::{backend_device_name, wasapi_mpv_device_name};
#[cfg(test)]
use shared::{
    make_wake_notifier, notify_cpal_wake, ActiveAudioBinding, AtomicPlaybackControl,
    PendingEofSlot, SPEED_SCRATCH_PREALLOC_FRAMES,
};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(test)]
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

/// 音声出力バックエンドの共通境界。
pub trait AudioSink: Send + Sync {
    fn spec(&self) -> AudioSpec;
    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError>;

    /// 出力先名がこのシンクで解釈できるかを返す。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto"
    }

    /// 実行時の出力先指定でストリームを開始する。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        if device_name == "auto" {
            self.start(playback, on_eof)
        } else {
            Err(YtbError::InvalidInput(format!(
                "この音声シンクでは出力デバイスを選択できません: {device_name}"
            )))
        }
    }

    /// 連続遷移向けに温存している未バインドの出力ストリームがあれば解放する。
    /// 無メディア停止（`fail_load` / `quit` / 破棄）でデバイスを拘束し続けないために呼ぶ。
    fn release_idle_stream(&self) {}

    /// 利用可能な音声出力デバイス `(name, description)` を列挙する。
    /// `NullAudioSink` 等の非実機シンクは空ベクタを返し、OS オーディオへ触れない。
    fn list_output_devices(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// 音声出力シンクの再生ハンドル。
/// 温存可能なバックエンドでは `detach_for_transition()` でストリームを破棄せずに無音化し、
/// 通常の停止・終了時は `stop_and_join()` と `AudioSink::release_idle_stream()` で確実に解放する。
pub struct AudioSinkHandle {
    pub(super) join: Option<JoinHandle<()>>,
    pub(super) detach: Option<Box<dyn FnOnce() + Send>>,
}

impl AudioSinkHandle {
    /// 連続遷移（`loadfile` / `load-manifest` 差し替え）向けにバインディングだけを解除する。
    /// 温存ストリームを持たないシンクでは何もしない（後続の `stop_and_join()` で回収される）。
    pub fn detach_for_transition(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
    }

    pub fn stop_and_join(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for AudioSinkHandle {
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach();
        }
    }
}

/// 自動選択または環境変数指定に応じた音声シンクを作る。
pub fn select_audio_sink() -> Arc<dyn AudioSink> {
    if std::env::var("YTB_PLAYER_AUDIO").ok().as_deref() == Some("null") {
        return Arc::new(NullAudioSink::new());
    }
    match CpalAudioSink::new() {
        Ok(sink) => Arc::new(sink),
        Err(error) => {
            tracing::warn!(%error, "実音声デバイスを使えないため NullAudioSink へ退避");
            Arc::new(NullAudioSink::new())
        }
    }
}

/// 起動クリティカルパスをブロックせずに音声シンクをバックグラウンド初期化する。
pub fn select_audio_sink_deferred() -> Arc<dyn AudioSink> {
    deferred::DeferredAudioSink::spawn()
}

/// CPAL 経由で利用可能な音声出力デバイス `(name, description)` を列挙する。
pub(crate) fn enumerate_cpal_output_devices() -> Vec<(String, String)> {
    let mut devices_out = Vec::new();
    let host = cpal::default_host();
    if let Ok(devices) = host.output_devices() {
        for device in devices {
            let name = output_device_name(&device);
            let description = output_device_description(&device);
            devices_out.push((name, description));
        }
    }
    devices_out
}

/// mpv `--audio-device=help` 互換の列挙文字列を返す。
pub fn audio_device_help() -> String {
    let mut output =
        String::from("List of detected audio devices:\n  'auto' (Autoselect device)\n");
    for (name, description) in enumerate_cpal_output_devices() {
        output.push_str(&format!("  '{name}' ({description})\n"));
    }
    output
}
