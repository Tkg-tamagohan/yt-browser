use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::audio::PlaybackShared;
use crate::ffmpeg::VideoPlaybackShared;
use crate::hdr::ToneMapping;
pub use crate::model::OverlaySubTrack;
use crate::model::{DemuxReconnectSignal, SidSelection, StreamErrorStage, StreamFailure};
use crate::render::GpuYuvRenderer;

struct WindowPlaybackState {
    video: Option<Arc<VideoPlaybackShared>>,
    audio: Option<Arc<PlaybackShared>>,
    /// (開始時刻, 基準位置, pause, duration, speed)
    fallback_clock: Option<(Instant, f64, bool, f64, f64)>,
    demux_reconnect: Option<Arc<DemuxReconnectSignal>>,
    generation: u64,
}

const WINDOW_FLAG_FULLSCREEN: u8 = 1 << 0;
const WINDOW_FLAG_MAXIMIZED: u8 = 1 << 1;
const WINDOW_FLAG_ONTOP: u8 = 1 << 2;
const WINDOW_FLAG_BORDER: u8 = 1 << 3;

/// `WindowControlState` の真偽値フィールドをロックレス参照するための軽量スナップショット。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowControlFlags {
    pub fullscreen: bool,
    pub maximized: bool,
    pub ontop: bool,
    pub border: bool,
}

impl WindowControlFlags {
    fn from_state(state: &WindowControlState) -> Self {
        Self {
            fullscreen: state.fullscreen,
            maximized: state.maximized,
            ontop: state.ontop,
            border: state.border,
        }
    }

    fn to_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.fullscreen {
            bits |= WINDOW_FLAG_FULLSCREEN;
        }
        if self.maximized {
            bits |= WINDOW_FLAG_MAXIMIZED;
        }
        if self.ontop {
            bits |= WINDOW_FLAG_ONTOP;
        }
        if self.border {
            bits |= WINDOW_FLAG_BORDER;
        }
        bits
    }

    fn from_bits(bits: u8) -> Self {
        Self {
            fullscreen: (bits & WINDOW_FLAG_FULLSCREEN) != 0,
            maximized: (bits & WINDOW_FLAG_MAXIMIZED) != 0,
            ontop: (bits & WINDOW_FLAG_ONTOP) != 0,
            border: (bits & WINDOW_FLAG_BORDER) != 0,
        }
    }
}

/// mpv 互換の窓制御状態。`geometry` は `WxH` または `WxH±x±y`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowControlState {
    pub fullscreen: bool,
    pub maximized: bool,
    pub ontop: bool,
    pub border: bool,
    pub geometry: Option<String>,
}

impl Default for WindowControlState {
    fn default() -> Self {
        Self {
            fullscreen: false,
            maximized: false,
            ontop: true,
            border: false,
            geometry: None,
        }
    }
}

/// geometry 文字列が mpv 互換形式でないことを表すエラー。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryParseError;

impl std::fmt::Display for GeometryParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid geometry")
    }
}

impl std::error::Error for GeometryParseError {}

/// `WxH±x±y` の解釈済み geometry。負の座標は mpv 同様に右・下からの距離を表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometrySpec {
    pub width: u32,
    pub height: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
}

/// mpv geometry 文字列を解釈する。空文字は「指定なし」として受理する。
pub fn parse_geometry(value: &str) -> Result<Option<GeometrySpec>, GeometryParseError> {
    if value.is_empty() {
        return Ok(None);
    }
    let position_at = value.find(['+', '-']).unwrap_or(value.len());
    let (size, position) = value.split_at(position_at);
    let (width, height) = size.split_once('x').ok_or(GeometryParseError)?;
    if width.is_empty()
        || height.is_empty()
        || !width.bytes().all(|byte| byte.is_ascii_digit())
        || !height.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(GeometryParseError);
    }
    let width = width.parse::<u32>().map_err(|_| GeometryParseError)?;
    let height = height.parse::<u32>().map_err(|_| GeometryParseError)?;
    if width == 0 || height == 0 {
        return Err(GeometryParseError);
    }
    if position.is_empty() {
        return Ok(Some(GeometrySpec {
            width,
            height,
            x: None,
            y: None,
        }));
    }
    let (x, y) = parse_signed_pair(position).ok_or(GeometryParseError)?;
    Ok(Some(GeometrySpec {
        width,
        height,
        x: Some(x),
        y: Some(y),
    }))
}

fn parse_signed_pair(value: &str) -> Option<(i32, i32)> {
    let first_sign = match value.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &value[1..];
    let digits = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let x = rest[..digits].parse::<i32>().ok()? * first_sign;
    let remainder = &rest[digits..];
    let second_sign = match remainder.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let y_digits = &remainder[1..];
    if y_digits.is_empty() || !y_digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let y = y_digits.parse::<i32>().ok()? * second_sign;
    Some((x, y))
}

/// 窓スレッドが `SessionCore` ロックを掴まずに下部バーを描画するための軽量スナップショット。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowOverlaySnapshot {
    pub lang: crate::model::OverlayLang,
    pub pause: bool,
    pub duration: Option<f64>,
    pub volume: f64,
    pub mute: bool,
    pub speed: f64,
    pub is_live: bool,
    pub sid: SidSelection,
    pub sub_tracks: Vec<OverlaySubTrack>,
    pub audio_device: String,
    pub audio_devices: Vec<crate::model::OverlayAudioDevice>,
    pub audio_devices_rev: u64,
    pub audio_devices_loaded: bool,
    pub audio_devices_loading: bool,
    pub quality_options: Vec<crate::model::OverlayQualityOption>,
    pub quality_options_rev: u64,
    pub loop_mode: crate::model::OverlayLoopMode,
    pub can_bookmark: bool,
    pub sponsor_segments: Vec<crate::model::OverlaySponsorSegment>,
    pub can_chat_popout: bool,
    pub ab_loop_a: Option<f64>,
    pub ab_loop_b: Option<f64>,
}

impl Default for WindowOverlaySnapshot {
    fn default() -> Self {
        Self {
            lang: crate::model::OverlayLang::default(),
            pause: false,
            duration: None,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            is_live: false,
            sid: SidSelection::No,
            sub_tracks: Vec::new(),
            audio_device: "auto".to_string(),
            audio_devices: Vec::new(),
            audio_devices_rev: 0,
            audio_devices_loaded: false,
            audio_devices_loading: false,
            quality_options: Vec::new(),
            quality_options_rev: 0,
            loop_mode: crate::model::OverlayLoopMode::None,
            can_bookmark: false,
            sponsor_segments: Vec::new(),
            can_chat_popout: false,
            ab_loop_a: None,
            ab_loop_b: None,
        }
    }
}

/// 窓入力から上位層へ受け渡す再生操作イベント。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowInputEvent {
    AdjustVolumeTicks(f64),
    MouseWheelTicks(f64),
    SilentFrameStep,
    SilentFrameBackStep,
    TogglePause,
    MediaPlay,
    MediaPause,
    MediaStop,
    MediaNext,
    MediaPrevious,
    RequestScreenshot,
    JumpToLive,
    SeekAbsolute(f64),
    SeekRelative(f64),
    SetVolume(f64),
    ToggleMute,
    SetSpeed(f64),
    SetSid(SidSelection),
    RefreshAudioDevices,
    SelectAudioDeviceAuto,
    SelectAudioDevice { rev: u64, index: u16 },
    SelectQuality { rev: u64, index: u16 },
    RequestCycleLoop,
    RequestCopyLink,
    RequestAddBookmark,
    RequestChatPopout,
    CycleAbLoop,
}

/// 親 IPC または CLI から指定される Windows SMTC 用のメタデータと有効状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSmtcState {
    pub enabled: bool,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub can_next: bool,
    pub can_previous: bool,
}

impl Default for WindowSmtcState {
    fn default() -> Self {
        Self {
            enabled: true,
            title: None,
            artist: None,
            can_next: false,
            can_previous: false,
        }
    }
}

/// `set-smtc-meta` IPC コマンドによる SMTC 状態の部分更新パッチ。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WindowSmtcPatch {
    pub title: Option<Option<String>>,
    pub artist: Option<Option<String>>,
    pub can_next: Option<bool>,
    pub can_previous: Option<bool>,
    pub enabled: Option<bool>,
}

type WindowInputNotify = Arc<dyn Fn() + Send + Sync>;
type WindowWakeNotify = Arc<dyn Fn() + Send + Sync>;

pub(super) const WINDOW_INPUT_QUEUE_CAPACITY: usize = 64;

/// イベントループ側で検出した窓プロパティ変更。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPropertyValue {
    Bool(bool),
    U64(u64),
}

/// 窓スレッド側の GPU 描画器初期化状態（起動順序バリア＋窓 `Arc<GpuYuvRenderer>` 共用）。
pub enum RendererReadyState {
    Pending,
    Ready(Arc<GpuYuvRenderer>),
    Unavailable,
}

/// IPC セッションと winit イベントループの間で再生対象と窓制御を受け渡す共有状態。
pub struct WindowPlaybackLink {
    state: Mutex<WindowPlaybackState>,
    window_control: Mutex<WindowControlState>,
    window_control_flags: AtomicU8,
    window_control_revision: AtomicU64,
    geometry_revision: AtomicU64,
    media_title: Mutex<Option<String>>,
    media_title_revision: AtomicU64,
    smtc_state: Mutex<WindowSmtcState>,
    smtc_revision: AtomicU64,
    is_live: AtomicBool,
    overlay_snapshot: Mutex<WindowOverlaySnapshot>,
    overlay_snapshot_revision: AtomicU64,
    seek_revision: AtomicU64,
    window_id: Mutex<Option<u64>>,
    window_mode: AtomicBool,
    session_paused_for_cache: AtomicBool,
    session_reconnecting: AtomicBool,
    demux_reconnecting: AtomicBool,
    session_playback_error: AtomicBool,
    session_eof_reached: AtomicBool,
    first_frame_pending: AtomicBool,
    video_only_playback: AtomicBool,
    window_notifications: Mutex<Vec<(&'static str, WindowPropertyValue)>>,
    shutdown: AtomicBool,
    tone_mapping: Mutex<ToneMapping>,
    hdr_compute_peak: AtomicBool,
    input_events: Mutex<VecDeque<WindowInputEvent>>,
    input_notify: Mutex<Option<WindowInputNotify>>,
    wake_notify: Mutex<Option<WindowWakeNotify>>,
    frame_wake_notify: Mutex<Option<WindowWakeNotify>>,
    state_wake_notify: Mutex<Option<WindowWakeNotify>>,
    session_notify: Mutex<Option<WindowWakeNotify>>,
    renderer_state: Mutex<RendererReadyState>,
    renderer_ready: Condvar,
    #[cfg(test)]
    renderer_waiters: AtomicUsize,
    render_failure: Mutex<Option<StreamFailure>>,
}

impl WindowPlaybackLink {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WindowPlaybackState {
                video: None,
                audio: None,
                fallback_clock: None,
                demux_reconnect: None,
                generation: 0,
            }),
            window_control: Mutex::new(WindowControlState::default()),
            window_control_flags: AtomicU8::new(
                WindowControlFlags::from_state(&WindowControlState::default()).to_bits(),
            ),
            window_control_revision: AtomicU64::new(0),
            geometry_revision: AtomicU64::new(0),
            media_title: Mutex::new(None),
            media_title_revision: AtomicU64::new(0),
            smtc_state: Mutex::new(WindowSmtcState::default()),
            smtc_revision: AtomicU64::new(0),
            is_live: AtomicBool::new(false),
            overlay_snapshot: Mutex::new(WindowOverlaySnapshot::default()),
            overlay_snapshot_revision: AtomicU64::new(0),
            seek_revision: AtomicU64::new(0),
            window_id: Mutex::new(None),
            window_mode: AtomicBool::new(false),
            session_paused_for_cache: AtomicBool::new(false),
            session_reconnecting: AtomicBool::new(false),
            demux_reconnecting: AtomicBool::new(false),
            session_playback_error: AtomicBool::new(false),
            session_eof_reached: AtomicBool::new(false),
            first_frame_pending: AtomicBool::new(true),
            video_only_playback: AtomicBool::new(false),
            window_notifications: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            tone_mapping: Mutex::new(ToneMapping::Clip),
            hdr_compute_peak: AtomicBool::new(false),
            input_events: Mutex::new(VecDeque::new()),
            input_notify: Mutex::new(None),
            wake_notify: Mutex::new(None),
            frame_wake_notify: Mutex::new(None),
            state_wake_notify: Mutex::new(None),
            session_notify: Mutex::new(None),
            renderer_state: Mutex::new(RendererReadyState::Unavailable),
            renderer_ready: Condvar::new(),
            #[cfg(test)]
            renderer_waiters: AtomicUsize::new(0),
            render_failure: Mutex::new(None),
        }
    }

    pub fn set_renderer_ready(&self, renderer: Arc<GpuYuvRenderer>) {
        self.clear_render_failure();
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        *state = RendererReadyState::Ready(renderer);
        self.renderer_ready.notify_all();
    }

    /// デバイスロスト復旧中であることを示し、旧 `Arc<GpuYuvRenderer>` の参照を手放す。
    pub fn set_renderer_recovering(&self) {
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        *state = RendererReadyState::Pending;
        self.renderer_ready.notify_all();
    }

    pub fn set_renderer_unavailable(&self) {
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        *state = RendererReadyState::Unavailable;
        self.renderer_ready.notify_all();
    }

    /// 復旧不能な描画エラーを first-write-wins で記録し、セッションを起床させる。
    pub fn report_render_failure(&self, message: String) {
        let updated = {
            let mut slot = crate::sync::lock_or_recover(&self.render_failure);
            if slot.is_none() {
                *slot = Some(StreamFailure {
                    stage: StreamErrorStage::Render,
                    message,
                });
                true
            } else {
                false
            }
        };
        if updated {
            self.notify_session();
            self.notify_window_state_change();
        }
    }

    pub fn render_failure(&self) -> Option<StreamFailure> {
        crate::sync::lock_or_recover(&self.render_failure).clone()
    }

    /// 描画エラー文字列を複製せずに失敗有無のみを返す。
    pub fn has_render_failure(&self) -> bool {
        crate::sync::lock_or_recover(&self.render_failure).is_some()
    }

    pub fn clear_render_failure(&self) {
        *crate::sync::lock_or_recover(&self.render_failure) = None;
    }

    /// `wait_for_renderer` の待機スレッドを Mutex バリア経由で起床させる。
    /// `active_load_cancel` や `shutdown` 設定直後に呼ぶことで 20ms ポーリングなしで
    /// 即座に待機解除し、Lost-Wakeup を構造的に防ぐ。
    pub fn notify_renderer_waiters(&self) {
        let _state = crate::sync::lock_or_recover(&self.renderer_state);
        drop(_state);
        self.renderer_ready.notify_all();
    }

    pub fn renderer(&self) -> Option<Arc<GpuYuvRenderer>> {
        let state = crate::sync::lock_or_recover(&self.renderer_state);
        match &*state {
            RendererReadyState::Ready(renderer) => Some(Arc::clone(renderer)),
            RendererReadyState::Pending | RendererReadyState::Unavailable => None,
        }
    }

    /// 窓モード起動時に `GpuYuvRenderer` の初期化完了をキャンセル監視付き（上限 `timeout`）で待つ。
    /// ヘッドレス時は初期状態が `Unavailable` のため待機 0 ms で `None` を返す。
    pub fn wait_for_renderer(
        &self,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Option<Arc<GpuYuvRenderer>> {
        let deadline = Instant::now() + timeout;
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        loop {
            match &*state {
                RendererReadyState::Ready(renderer) => return Some(Arc::clone(renderer)),
                RendererReadyState::Unavailable => return None,
                RendererReadyState::Pending => {}
            }
            if self.shutdown.load(Ordering::Acquire)
                || cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            #[cfg(test)]
            let _waiter_guard = RendererWaiterGuard::enter(&self.renderer_waiters);
            let (next_state, wait_result) =
                crate::sync::wait_timeout_or_recover(&self.renderer_ready, state, remaining);
            #[cfg(test)]
            drop(_waiter_guard);
            state = next_state;
            if wait_result.timed_out() {
                if let RendererReadyState::Ready(renderer) = &*state {
                    return Some(Arc::clone(renderer));
                }
                return None;
            }
        }
    }

    /// デバイスロスト復旧時に `min_exclusive_generation` より新しい世代の
    /// `GpuYuvRenderer` が公開されるまで `Condvar` で待機する（ポーリング 0）。
    /// `Unavailable`・`shutdown`・`cancel`・タイムアウト時は即時 `None` を返す。
    #[cfg(windows)]
    pub fn wait_for_newer_renderer(
        &self,
        min_exclusive_generation: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Option<Arc<GpuYuvRenderer>> {
        let deadline = Instant::now() + timeout;
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        loop {
            match &*state {
                RendererReadyState::Ready(renderer)
                    if renderer.device_generation() > min_exclusive_generation =>
                {
                    return Some(Arc::clone(renderer));
                }
                RendererReadyState::Unavailable => return None,
                RendererReadyState::Pending | RendererReadyState::Ready(_) => {}
            }
            if self.shutdown.load(Ordering::Acquire)
                || cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            #[cfg(test)]
            self.renderer_waiters.fetch_add(1, Ordering::Release);
            let (next_state, wait_result) =
                crate::sync::wait_timeout_or_recover(&self.renderer_ready, state, remaining);
            #[cfg(test)]
            self.renderer_waiters.fetch_sub(1, Ordering::Release);
            state = next_state;
            if wait_result.timed_out() {
                if let RendererReadyState::Ready(renderer) = &*state {
                    if renderer.device_generation() > min_exclusive_generation {
                        return Some(Arc::clone(renderer));
                    }
                }
                return None;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn renderer_waiter_count(&self) -> usize {
        self.renderer_waiters.load(Ordering::Acquire)
    }

    pub fn set_hdr_options(&self, tone_mapping: ToneMapping, hdr_compute_peak: bool) {
        self.set_hdr_options_no_wake(tone_mapping, hdr_compute_peak);
        self.notify_wake();
    }

    pub(crate) fn set_hdr_options_no_wake(
        &self,
        tone_mapping: ToneMapping,
        hdr_compute_peak: bool,
    ) {
        *crate::sync::lock_or_recover(&self.tone_mapping) = tone_mapping;
        self.hdr_compute_peak
            .store(hdr_compute_peak, Ordering::Release);
    }

    pub fn hdr_options(&self) -> (ToneMapping, bool) {
        (
            *crate::sync::lock_or_recover(&self.tone_mapping),
            self.hdr_compute_peak.load(Ordering::Acquire),
        )
    }

    /// 入力イベント到着を上位層へ知らせるコールバックを登録する。
    pub fn set_input_notify(&self, callback: Option<WindowInputNotify>) {
        *crate::sync::lock_or_recover(&self.input_notify) = callback;
    }

    /// イベントループを即時起床させるコールバックを登録する。
    pub fn set_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *crate::sync::lock_or_recover(&self.wake_notify) = callback;
    }

    /// 映像フレーム到着時にイベントループの起床スケジュール再評価だけを促すコールバックを登録する。
    pub(super) fn set_frame_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *crate::sync::lock_or_recover(&self.frame_wake_notify) = callback;
    }

    /// 再生状態変化（キャッシュ待機・EOF 等）時に再描画を伴わずイベントループを再評価させるコールバックを登録する。
    pub(crate) fn set_state_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *crate::sync::lock_or_recover(&self.state_wake_notify) = callback;
    }

    pub fn set_session_notify(&self, callback: Option<WindowWakeNotify>) {
        *crate::sync::lock_or_recover(&self.session_notify) = callback;
    }

    pub(crate) fn notify_window_state_change(&self) {
        if let Some(callback) = crate::sync::lock_or_recover(&self.state_wake_notify).clone() {
            callback();
        }
    }

    /// セッション側の `paused-for-cache` 状態を共有し、キャッシュ復帰フレーム到着時にのみ
    /// セッションを即時起床できるようにする。値変化時は窓イベントループへ再描画なし起床を送る。
    pub fn set_session_paused_for_cache(&self, paused_for_cache: bool) {
        if self.set_session_paused_for_cache_no_wake(paused_for_cache) {
            self.notify_window_state_change();
        }
    }

    pub(crate) fn set_session_paused_for_cache_no_wake(&self, paused_for_cache: bool) -> bool {
        self.session_paused_for_cache
            .swap(paused_for_cache, Ordering::AcqRel)
            != paused_for_cache
    }

    pub fn session_paused_for_cache(&self) -> bool {
        self.session_paused_for_cache.load(Ordering::Acquire)
    }

    /// セッション側の再解決（再接続）試行中状態を共有し、値変化時は再描画なし起床を送る。
    pub fn set_session_reconnecting(&self, reconnecting: bool) {
        if self
            .session_reconnecting
            .swap(reconnecting, Ordering::AcqRel)
            != reconnecting
        {
            self.notify_window_state_change();
        }
    }

    pub fn session_reconnecting(&self) -> bool {
        self.session_reconnecting.load(Ordering::Acquire)
    }

    /// 指定世代の `demux` 再接続シグナルを登録し、現在値をキャッシュへ同期する。
    /// 世代不一致時は無視し、値変化時のみロック解放後に状態起床を送る。
    pub fn set_demux_reconnect_signal(
        &self,
        generation: u64,
        signal: Option<Arc<DemuxReconnectSignal>>,
    ) {
        if self.set_demux_reconnect_signal_no_wake(generation, signal) {
            self.notify_window_state_change();
        }
    }

    pub(crate) fn set_demux_reconnect_signal_no_wake(
        &self,
        generation: u64,
        signal: Option<Arc<DemuxReconnectSignal>>,
    ) -> bool {
        let mut state = crate::sync::lock_or_recover(&self.state);
        if state.generation != generation {
            return false;
        }
        let active = signal.as_ref().is_some_and(|s| s.is_active());
        state.demux_reconnect = signal;
        self.demux_reconnecting.swap(active, Ordering::AcqRel) != active
    }

    /// 指定世代の `demux` 再接続シグナルから現在値を再評価し、キャッシュを同期する。
    /// 世代不一致時は無視し、値変化時のみロック解放後に状態起床を送る。
    pub fn sync_demux_reconnecting(&self, generation: u64) {
        let changed = {
            let state = crate::sync::lock_or_recover(&self.state);
            if state.generation != generation {
                return;
            }
            let active = state
                .demux_reconnect
                .as_ref()
                .is_some_and(|s| s.is_active());
            self.demux_reconnecting.swap(active, Ordering::AcqRel) != active
        };
        if changed {
            self.notify_window_state_change();
        }
    }

    /// `demux` 内部再接続エピソード実行中キャッシュをロックレス参照する。
    pub fn demux_reconnecting(&self) -> bool {
        self.demux_reconnecting.load(Ordering::Acquire)
    }

    /// セッション側の終端再生エラー状態を共有し、値変化時は再描画なし起床を送る。
    pub fn set_session_playback_error(&self, has_error: bool) {
        if self
            .session_playback_error
            .swap(has_error, Ordering::AcqRel)
            != has_error
        {
            self.notify_window_state_change();
        }
    }

    pub fn session_playback_error(&self) -> bool {
        self.session_playback_error.load(Ordering::Acquire)
    }

    /// セッション側の `eof-reached` 状態を共有し、値変化時は窓イベントループへ再描画なし起床を送る。
    pub fn set_session_eof_reached(&self, eof_reached: bool) {
        if self.set_session_eof_reached_no_wake(eof_reached) {
            self.notify_window_state_change();
        }
    }

    pub(crate) fn set_session_eof_reached_no_wake(&self, eof_reached: bool) -> bool {
        self.session_eof_reached.swap(eof_reached, Ordering::AcqRel) != eof_reached
    }

    pub fn session_eof_reached(&self) -> bool {
        self.session_eof_reached.load(Ordering::Acquire)
    }

    pub fn wake(&self) {
        self.notify_wake();
    }

    pub(super) fn notify_session(&self) {
        if let Some(callback) = crate::sync::lock_or_recover(&self.session_notify).clone() {
            callback();
        }
    }

    pub(super) fn notify_wake(&self) {
        self.notify_session();
        for callback in [crate::sync::lock_or_recover(&self.wake_notify).clone()]
            .into_iter()
            .flatten()
        {
            callback();
        }
    }

    pub(super) fn notify_frame_arrival(&self) {
        // 定常再生中のフレーム到着では窓イベントループのみ起床させ、セッション側への
        // 60Hz 起床を分離する。ただしキャッシュ復帰待ち・ヘッドレス映像のみ EOF 待機・
        // ロード/シーク直後の初回フレーム到着時はセッションを即時起床させる。
        let paused_for_cache = self.session_paused_for_cache.load(Ordering::Acquire);
        let video_only_eof_wait =
            !self.is_window_mode() && self.video_only_playback.load(Ordering::Acquire);
        let first_frame_pending = self.first_frame_pending.swap(false, Ordering::AcqRel);
        if paused_for_cache || video_only_eof_wait || first_frame_pending {
            self.notify_session();
        }
        let frame_cb = crate::sync::lock_or_recover(&self.frame_wake_notify).clone();
        if let Some(callback) = frame_cb {
            callback();
            return;
        }
        let wake_cb = crate::sync::lock_or_recover(&self.wake_notify).clone();
        if let Some(callback) = wake_cb {
            callback();
        }
    }

    pub(crate) fn playback_paused(&self) -> bool {
        crate::sync::lock_or_recover(&self.state)
            .fallback_clock
            .map(|(_, _, paused, _, _)| paused)
            .unwrap_or(true)
    }

    pub(crate) fn push_input_event(&self, event: WindowInputEvent) {
        {
            let mut events = crate::sync::lock_or_recover(&self.input_events);
            let mut coalesced = false;
            match event {
                WindowInputEvent::AdjustVolumeTicks(ticks) => {
                    if !ticks.is_finite() || ticks == 0.0 {
                        return;
                    }
                    for queued in events.iter_mut().rev() {
                        match queued {
                            WindowInputEvent::AdjustVolumeTicks(pending) => {
                                if pending.is_finite() {
                                    let sum = *pending + ticks;
                                    if sum.is_finite() {
                                        *pending = sum;
                                        coalesced = true;
                                    }
                                }
                                break;
                            }
                            // 途中に絶対音量設定や再生中音量変更になり得るホイール操作がある場合は因果順序を壊さないよう合算を打ち切る。
                            WindowInputEvent::SetVolume(_)
                            | WindowInputEvent::MouseWheelTicks(_) => break,
                            _ => {}
                        }
                    }
                }
                WindowInputEvent::MouseWheelTicks(ticks) => {
                    if !ticks.is_finite() || ticks == 0.0 {
                        return;
                    }
                    for queued in events.iter_mut().rev() {
                        match queued {
                            WindowInputEvent::MouseWheelTicks(pending) => {
                                if pending.is_finite()
                                    && (*pending == 0.0 || pending.signum() == ticks.signum())
                                {
                                    let sum = *pending + ticks;
                                    if sum.is_finite() {
                                        *pending = sum;
                                        coalesced = true;
                                    }
                                }
                                break;
                            }
                            // 一時停止・再生・音量・シーク・スクショの境界を跨ぐとホイール解釈（コマ送り/音量）や因果順序が崩れるため打ち切る。
                            WindowInputEvent::TogglePause
                            | WindowInputEvent::MediaPlay
                            | WindowInputEvent::MediaPause
                            | WindowInputEvent::MediaStop
                            | WindowInputEvent::SilentFrameStep
                            | WindowInputEvent::SilentFrameBackStep
                            | WindowInputEvent::RequestScreenshot
                            | WindowInputEvent::JumpToLive
                            | WindowInputEvent::AdjustVolumeTicks(_)
                            | WindowInputEvent::SetVolume(_)
                            | WindowInputEvent::SeekAbsolute(_)
                            | WindowInputEvent::SeekRelative(_) => break,
                            _ => {}
                        }
                    }
                }
                WindowInputEvent::JumpToLive => {
                    // 既存の JumpToLive を除去して末尾へ積み直し、
                    // [JumpToLive, TogglePause, JumpToLive] のような因果順序を保持しつつ重複を抑止する。
                    events.retain(|queued| !matches!(queued, WindowInputEvent::JumpToLive));
                }
                WindowInputEvent::SeekAbsolute(_) => {
                    // シークドラッグ中の旧位置イベントを落とし、最新の目標位置だけを残す。
                    events.retain(|queued| !matches!(queued, WindowInputEvent::SeekAbsolute(_)));
                }
                WindowInputEvent::SetVolume(_) => {
                    // 音量スライダードラッグ中の旧値イベントを落とし、最新の目標音量だけを残す。
                    events.retain(|queued| !matches!(queued, WindowInputEvent::SetVolume(_)));
                }
                _ => {}
            }
            if !coalesced {
                if events.len() >= WINDOW_INPUT_QUEUE_CAPACITY {
                    events.pop_front();
                }
                events.push_back(event);
            }
        }
        let callback = crate::sync::lock_or_recover(&self.input_notify).clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub fn drain_input_events(&self) -> Vec<WindowInputEvent> {
        crate::sync::lock_or_recover(&self.input_events)
            .drain(..)
            .collect()
    }

    pub fn set_playback(
        self: &Arc<Self>,
        video: Option<Arc<VideoPlaybackShared>>,
        audio: Option<Arc<PlaybackShared>>,
        start_seconds: f64,
        duration_seconds: f64,
        generation: u64,
    ) {
        if self.set_playback_no_wake(video, audio, start_seconds, duration_seconds, generation) {
            self.notify_wake();
        }
    }

    pub(crate) fn set_playback_no_wake(
        self: &Arc<Self>,
        video: Option<Arc<VideoPlaybackShared>>,
        audio: Option<Arc<PlaybackShared>>,
        start_seconds: f64,
        duration_seconds: f64,
        generation: u64,
    ) -> bool {
        let has_video = video.is_some();
        let has_audio = audio.is_some();
        let video_for_notify = video.clone();
        let mut state = crate::sync::lock_or_recover(&self.state);
        if generation < state.generation {
            return false;
        }
        state.generation = generation;
        state.video = video;
        state.audio = audio;
        state.fallback_clock = Some((Instant::now(), start_seconds, false, duration_seconds, 1.0));
        state.demux_reconnect = None;
        self.demux_reconnecting.store(false, Ordering::Release);
        drop(state);
        self.video_only_playback
            .store(has_video && !has_audio, Ordering::Release);
        self.first_frame_pending.store(has_video, Ordering::Release);
        self.session_eof_reached.store(false, Ordering::Release);
        self.session_reconnecting.store(false, Ordering::Release);
        self.session_playback_error.store(false, Ordering::Release);
        self.clear_render_failure();
        self.seek_revision.fetch_add(1, Ordering::AcqRel);
        if let Some(video) = video_for_notify {
            let weak = Arc::downgrade(self);
            video.set_frame_arrival_notify(Some(Arc::new(move || {
                if let Some(link) = weak.upgrade() {
                    link.notify_frame_arrival();
                }
            })));
            let weak_state = Arc::downgrade(self);
            video.set_session_state_notify(Some(Arc::new(move || {
                if let Some(link) = weak_state.upgrade() {
                    link.notify_session();
                }
            })));
        }
        true
    }

    pub fn notify_seek(&self, seconds: f64, generation: u64) {
        let mut state = crate::sync::lock_or_recover(&self.state);
        if generation != state.generation {
            return;
        }
        if let Some((instant, base, _, duration, _)) = state.fallback_clock.as_mut() {
            *instant = Instant::now();
            *base = clamp_media_seconds(seconds, *duration);
        }
        let has_video = state.video.is_some();
        drop(state);
        if has_video {
            self.first_frame_pending.store(true, Ordering::Release);
        }
        self.seek_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    /// シーク完了・再生切替ごとに進む世代番号を返す。
    pub fn seek_revision(&self) -> u64 {
        self.seek_revision.load(Ordering::Acquire)
    }

    /// 倍速をフォールバッククロックへ反映する。位置の連続性を保つため基準を畳み込む。
    pub fn set_speed(&self, speed: f64) {
        self.set_speed_no_wake(speed);
        self.notify_wake();
    }

    pub(crate) fn set_speed_no_wake(&self, speed: f64) -> bool {
        if let Some((instant, base, paused, duration, current)) =
            crate::sync::lock_or_recover(&self.state)
                .fallback_clock
                .as_mut()
        {
            if !*paused {
                *base = clamp_media_seconds(
                    *base + instant.elapsed().as_secs_f64() * (*current).max(0.0),
                    *duration,
                );
                *instant = Instant::now();
            }
            *current = speed;
            return true;
        }
        false
    }

    pub fn set_paused(&self, paused: bool) {
        if self.set_paused_no_wake(paused) {
            self.notify_wake();
        }
    }

    pub(crate) fn set_paused_no_wake(&self, paused: bool) -> bool {
        let mut fallback_changed = false;
        if let Some((instant, base, current, duration, speed)) =
            crate::sync::lock_or_recover(&self.state)
                .fallback_clock
                .as_mut()
        {
            if paused != *current {
                if paused {
                    *base = clamp_media_seconds(
                        *base + instant.elapsed().as_secs_f64() * (*speed).max(0.0),
                        *duration,
                    );
                } else {
                    *instant = Instant::now();
                }
                *current = paused;
                fallback_changed = true;
            }
        }
        let snapshot_changed = {
            let mut snap = crate::sync::lock_or_recover(&self.overlay_snapshot);
            if snap.pause != paused {
                snap.pause = paused;
                self.overlay_snapshot_revision
                    .fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        fallback_changed || snapshot_changed
    }

    pub fn fallback_seconds(&self) -> f64 {
        crate::sync::lock_or_recover(&self.state)
            .fallback_clock
            .map(|(instant, base, paused, _duration, speed)| {
                if paused {
                    base
                } else {
                    base + instant.elapsed().as_secs_f64() * speed.max(0.0)
                }
            })
            .unwrap_or(0.0)
    }

    pub fn playback_speed(&self) -> f64 {
        crate::sync::lock_or_recover(&self.state)
            .fallback_clock
            .map(|(_, _, _, _, speed)| speed)
            .unwrap_or(1.0)
    }

    pub fn playback(
        &self,
    ) -> (
        Option<Arc<VideoPlaybackShared>>,
        Option<Arc<PlaybackShared>>,
        u64,
    ) {
        let state = crate::sync::lock_or_recover(&self.state);
        (state.video.clone(), state.audio.clone(), state.generation)
    }

    pub fn clear_playback(&self, generation: u64) {
        let mut state = crate::sync::lock_or_recover(&self.state);
        state.generation = state.generation.max(generation);
        state.video = None;
        state.audio = None;
        state.fallback_clock = None;
        state.demux_reconnect = None;
        self.demux_reconnecting.store(false, Ordering::Release);
        drop(state);
        self.video_only_playback.store(false, Ordering::Release);
        self.first_frame_pending.store(false, Ordering::Release);
        self.session_paused_for_cache
            .store(false, Ordering::Release);
        self.session_reconnecting.store(false, Ordering::Release);
        self.session_playback_error.store(false, Ordering::Release);
        self.session_eof_reached.store(false, Ordering::Release);
        self.clear_render_failure();
        self.seek_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    fn store_window_control_flags(&self, control: &WindowControlState) {
        self.window_control_flags.store(
            WindowControlFlags::from_state(control).to_bits(),
            Ordering::Release,
        );
    }

    pub fn window_control_flags(&self) -> WindowControlFlags {
        WindowControlFlags::from_bits(self.window_control_flags.load(Ordering::Acquire))
    }

    pub fn configure_window_control(&self, state: WindowControlState) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            *control = state;
            self.store_window_control_flags(&control);
        }
        self.geometry_revision.fetch_add(1, Ordering::AcqRel);
        self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    pub fn window_control_revision(&self) -> u64 {
        self.window_control_revision.load(Ordering::Acquire)
    }

    pub fn geometry_revision(&self) -> u64 {
        self.geometry_revision.load(Ordering::Acquire)
    }

    fn bump_window_control_revision(&self) {
        self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    fn remove_pending_window_notification_locked(
        &self,
        property: &'static str,
        _control: &mut WindowControlState,
    ) {
        crate::sync::lock_or_recover(&self.window_notifications)
            .retain(|(queued, _)| *queued != property);
    }

    pub fn window_control_state(&self) -> WindowControlState {
        crate::sync::lock_or_recover(&self.window_control).clone()
    }

    #[cfg(test)]
    pub(super) fn is_window_control_unlocked_for_test(&self) -> bool {
        self.window_control.try_lock().is_ok()
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.fullscreen = fullscreen;
            self.store_window_control_flags(&control);
            self.remove_pending_window_notification_locked("fullscreen", &mut control);
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        }
        self.notify_wake();
    }

    pub fn set_maximized(&self, maximized: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.maximized = maximized;
            self.store_window_control_flags(&control);
            self.remove_pending_window_notification_locked("window-maximized", &mut control);
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        }
        self.notify_wake();
    }

    pub fn set_ontop(&self, ontop: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.ontop = ontop;
            self.store_window_control_flags(&control);
            self.remove_pending_window_notification_locked("ontop", &mut control);
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        }
        self.notify_wake();
    }

    /// 窓 UI 起点でフルスクリーン状態を切り替え、IPC observer 通知もキューする。
    pub fn set_fullscreen_from_ui(&self, fullscreen: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.fullscreen = fullscreen;
            self.store_window_control_flags(&control);
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
            let mut notifications = crate::sync::lock_or_recover(&self.window_notifications);
            notifications.retain(|(queued, _)| *queued != "fullscreen");
            notifications.push(("fullscreen", WindowPropertyValue::Bool(fullscreen)));
        }
        self.notify_session();
        self.notify_wake();
    }

    /// 窓 UI 起点で常時最前面状態を切り替え、IPC observer 通知もキューする。
    pub fn set_ontop_from_ui(&self, ontop: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.ontop = ontop;
            self.store_window_control_flags(&control);
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
            let mut notifications = crate::sync::lock_or_recover(&self.window_notifications);
            notifications.retain(|(queued, _)| *queued != "ontop");
            notifications.push(("ontop", WindowPropertyValue::Bool(ontop)));
        }
        self.notify_session();
        self.notify_wake();
    }

    pub fn set_media_title(&self, title: Option<String>) {
        if self.set_media_title_no_wake(title) {
            self.notify_wake();
        }
    }

    pub(crate) fn set_media_title_no_wake(&self, title: Option<String>) -> bool {
        let mut current = crate::sync::lock_or_recover(&self.media_title);
        if *current != title {
            *current = title;
            self.media_title_revision.fetch_add(1, Ordering::AcqRel);
            true
        } else {
            false
        }
    }

    pub fn media_title(&self) -> Option<String> {
        crate::sync::lock_or_recover(&self.media_title).clone()
    }

    /// `media_title` の更新世代番号を返す。
    pub fn media_title_revision(&self) -> u64 {
        self.media_title_revision.load(Ordering::Acquire)
    }

    /// SMTC の有効状態を更新し、変化時のみ再描画を伴わない状態変化起床を送る。
    pub fn set_smtc_enabled(&self, enabled: bool) {
        self.update_smtc_state(WindowSmtcPatch {
            enabled: Some(enabled),
            ..WindowSmtcPatch::default()
        });
    }

    /// SMTC メタデータ・前後曲可否・有効状態を部分更新し、変化時のみ `StateChanged` 起床を送る。
    pub fn update_smtc_state(&self, patch: WindowSmtcPatch) {
        let changed = {
            let mut current = crate::sync::lock_or_recover(&self.smtc_state);
            let before = current.clone();
            if let Some(title) = patch.title {
                current.title = title;
            }
            if let Some(artist) = patch.artist {
                current.artist = artist;
            }
            if let Some(can_next) = patch.can_next {
                current.can_next = can_next;
            }
            if let Some(can_previous) = patch.can_previous {
                current.can_previous = can_previous;
            }
            if let Some(enabled) = patch.enabled {
                current.enabled = enabled;
            }
            if *current != before {
                self.smtc_revision.fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        if changed {
            self.notify_window_state_change();
        }
    }

    /// 現在の SMTC 補足状態のスナップショットを返す。
    pub fn smtc_state(&self) -> WindowSmtcState {
        crate::sync::lock_or_recover(&self.smtc_state).clone()
    }

    /// SMTC 補足状態の更新世代番号を返す。
    pub fn smtc_revision(&self) -> u64 {
        self.smtc_revision.load(Ordering::Acquire)
    }

    pub fn set_is_live(&self, is_live: bool) {
        if self.set_is_live_no_wake(is_live) {
            self.notify_wake();
        }
    }

    pub(crate) fn set_is_live_no_wake(&self, is_live: bool) -> bool {
        let changed = self.is_live.swap(is_live, Ordering::AcqRel) != is_live;
        let snapshot_changed = {
            let mut snap = crate::sync::lock_or_recover(&self.overlay_snapshot);
            if snap.is_live != is_live {
                snap.is_live = is_live;
                self.overlay_snapshot_revision
                    .fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        changed || snapshot_changed
    }

    pub fn is_live(&self) -> bool {
        self.is_live.load(Ordering::Acquire)
    }

    /// オーバーレイ描画用スナップショットの現在値を取得する。
    pub fn overlay_snapshot(&self) -> WindowOverlaySnapshot {
        crate::sync::lock_or_recover(&self.overlay_snapshot).clone()
    }

    /// オーバーレイ描画用スナップショットの更新世代を返す。
    pub fn overlay_snapshot_revision(&self) -> u64 {
        self.overlay_snapshot_revision.load(Ordering::Acquire)
    }

    fn update_overlay_snapshot_inner<F>(&self, update: F) -> bool
    where
        F: FnOnce(&mut WindowOverlaySnapshot),
    {
        let mut snap = crate::sync::lock_or_recover(&self.overlay_snapshot);
        let before = snap.clone();
        update(&mut snap);
        let live_flag = snap.is_live;
        if *snap != before {
            self.is_live.store(live_flag, Ordering::Release);
            self.overlay_snapshot_revision
                .fetch_add(1, Ordering::AcqRel);
            true
        } else {
            false
        }
    }

    /// オーバーレイ描画用スナップショットを更新し、変化があった場合のみ世代を進めて窓を起床する。
    pub fn update_overlay_snapshot<F>(&self, update: F)
    where
        F: FnOnce(&mut WindowOverlaySnapshot),
    {
        if self.update_overlay_snapshot_inner(update) {
            self.notify_wake();
        }
    }

    /// オーバーレイ描画用スナップショットを更新し、変化があった場合のみ世代を進めて
    /// 再描画なし起床（`WindowUserEvent::StateChanged`）を送る（M5 アイドル起床保護）。
    pub fn update_overlay_snapshot_state_changed<F>(&self, update: F)
    where
        F: FnOnce(&mut WindowOverlaySnapshot),
    {
        if self.update_overlay_snapshot_inner(update) {
            self.notify_window_state_change();
        }
    }

    pub fn set_border(&self, border: bool) {
        {
            let mut control = crate::sync::lock_or_recover(&self.window_control);
            control.border = border;
            self.store_window_control_flags(&control);
        }
        self.bump_window_control_revision();
    }

    pub fn set_geometry(&self, geometry: Option<String>) {
        crate::sync::lock_or_recover(&self.window_control).geometry = geometry;
        self.geometry_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_window_control_revision();
    }

    pub fn set_window_id(&self, window_id: u64) {
        let mut current = crate::sync::lock_or_recover(&self.window_id);
        if *current != Some(window_id) {
            *current = Some(window_id);
            self.queue_window_notification("window-id", WindowPropertyValue::U64(window_id));
        }
    }

    /// OS 側で検出した fullscreen/maximized を、IPC 側の control revision が
    /// 変わっていない場合だけ反映する。返り値は実際に反映できたかどうか。
    pub fn sync_window_mode_if_revision(
        &self,
        fullscreen: bool,
        maximized: bool,
        expected_revision: u64,
    ) -> bool {
        let mut control = crate::sync::lock_or_recover(&self.window_control);
        if self.window_control_revision() != expected_revision {
            return false;
        }
        let changed = {
            let mut notifications = crate::sync::lock_or_recover(&self.window_notifications);
            let mut changed = false;
            if control.fullscreen != fullscreen {
                control.fullscreen = fullscreen;
                notifications.retain(|(queued, _)| *queued != "fullscreen");
                notifications.push(("fullscreen", WindowPropertyValue::Bool(fullscreen)));
                changed = true;
            }
            if control.maximized != maximized {
                control.maximized = maximized;
                notifications.retain(|(queued, _)| *queued != "window-maximized");
                notifications.push(("window-maximized", WindowPropertyValue::Bool(maximized)));
                changed = true;
            }
            changed
        };
        if changed {
            self.store_window_control_flags(&control);
        }
        drop(control);
        if changed {
            self.notify_session();
        }
        true
    }

    pub fn queue_window_notification(&self, property: &'static str, value: WindowPropertyValue) {
        let mut notifications = crate::sync::lock_or_recover(&self.window_notifications);
        notifications.retain(|(queued, _)| *queued != property);
        notifications.push((property, value));
        drop(notifications);
        self.notify_session();
    }

    pub fn drain_window_notifications(&self) -> Vec<(&'static str, WindowPropertyValue)> {
        std::mem::take(&mut *crate::sync::lock_or_recover(
            &self.window_notifications,
        ))
    }

    pub fn window_id(&self) -> Option<u64> {
        *crate::sync::lock_or_recover(&self.window_id)
    }

    pub fn set_window_mode(&self, enabled: bool) {
        self.window_mode.store(enabled, Ordering::Release);
        let mut state = crate::sync::lock_or_recover(&self.renderer_state);
        if enabled && matches!(*state, RendererReadyState::Unavailable) {
            *state = RendererReadyState::Pending;
        } else if !enabled && matches!(*state, RendererReadyState::Pending) {
            *state = RendererReadyState::Unavailable;
            self.renderer_ready.notify_all();
        }
    }

    pub fn is_window_mode(&self) -> bool {
        self.window_mode.load(Ordering::Acquire)
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.notify_renderer_waiters();
        self.notify_wake();
        crate::sync::lock_or_recover(&self.input_notify).take();
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

fn clamp_media_seconds(seconds: f64, duration: f64) -> f64 {
    if duration.is_finite() && duration > 0.0 {
        seconds.min(duration)
    } else {
        seconds
    }
}

impl Default for WindowPlaybackLink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
struct RendererWaiterGuard<'a>(&'a AtomicUsize);

#[cfg(test)]
impl<'a> RendererWaiterGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Release);
        Self(counter)
    }
}

#[cfg(test)]
impl Drop for RendererWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
mod opt03_tests {
    use super::*;
    use std::thread;

    const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
    const WAKE_DEADLINE: Duration = Duration::from_secs(5);
    const ENTER_WAIT_DEADLINE: Duration = Duration::from_secs(10);

    fn wait_until_renderer_waiter_enters(link: &WindowPlaybackLink) {
        let deadline = Instant::now() + ENTER_WAIT_DEADLINE;
        while link.renderer_waiter_count() == 0 && Instant::now() < deadline {
            // 高負荷時に waiter スレッドへ確実に CPU を譲り、状態到達を確定させる。
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            link.renderer_waiter_count() >= 1,
            "waiter スレッドが Condvar 待機へ到達すること"
        );
    }

    #[test]
    fn player_opt_03_wait_for_renderer_wakes_immediately_on_cancel_and_shutdown() {
        // 1) active_load_cancel + notify_renderer_waiters() でタイムアウト上限を待たずに起床する
        let link = Arc::new(WindowPlaybackLink::new());
        link.set_window_mode(true);
        let cancel = Arc::new(AtomicBool::new(false));
        let waiter_link = Arc::clone(&link);
        let waiter_cancel = Arc::clone(&cancel);
        let waiter = thread::spawn(move || {
            waiter_link.wait_for_renderer(WAIT_TIMEOUT, Some(&waiter_cancel))
        });
        wait_until_renderer_waiter_enters(&link);
        let notified = Instant::now();
        cancel.store(true, Ordering::Release);
        link.notify_renderer_waiters();
        assert!(waiter.join().unwrap().is_none());
        let elapsed = notified.elapsed();
        assert_eq!(link.renderer_waiter_count(), 0);
        assert!(
            elapsed < WAKE_DEADLINE,
            "cancel + notify_renderer_waiters でタイムアウト上限 ({WAIT_TIMEOUT:?}) より十分早く起床すること: {elapsed:?}"
        );

        // 2) request_shutdown() でも notify_renderer_waiters() 経由でタイムアウト上限を待たずに起床する
        let link2 = Arc::new(WindowPlaybackLink::new());
        link2.set_window_mode(true);
        let waiter_link2 = Arc::clone(&link2);
        let waiter2 = thread::spawn(move || waiter_link2.wait_for_renderer(WAIT_TIMEOUT, None));
        wait_until_renderer_waiter_enters(&link2);
        let notified2 = Instant::now();
        link2.request_shutdown();
        assert!(waiter2.join().unwrap().is_none());
        let elapsed2 = notified2.elapsed();
        assert_eq!(link2.renderer_waiter_count(), 0);
        assert!(
            elapsed2 < WAKE_DEADLINE,
            "request_shutdown でタイムアウト上限 ({WAIT_TIMEOUT:?}) より十分早く起床すること: {elapsed2:?}"
        );
    }
}
