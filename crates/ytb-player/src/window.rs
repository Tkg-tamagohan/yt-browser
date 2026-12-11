use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState};
use winit::monitor::MonitorHandle;
#[cfg(not(windows))]
use winit::window::ResizeDirection;
use winit::window::{CursorIcon, Fullscreen, Window, WindowId, WindowLevel};

use crate::audio::PlaybackShared;
use crate::error::YtbError;
use crate::ffmpeg::VideoPlaybackShared;
use crate::hdr::{
    select_hdr_surface, HdrSurfaceOutput, RenderTargetFormat, SurfaceColorSpaceKind, ToneMapping,
};
#[cfg(not(windows))]
use crate::hdr::{SurfaceCapabilitiesInfo, SurfaceFormatCapability};
use crate::model::{due_frame_tolerance, TimedYuv420Frame};
use crate::overlay::{
    hit_test_window, is_pos_in_window, title_bar_height_px, HitZone, ResizeEdge, TitleBarButton,
    TitleBarOverlayCache, TitleBarVisualKey, RIGHT_CLICK_SLOP_LOGICAL, TITLE_BAR_HEIGHT_LOGICAL,
};
#[cfg(not(windows))]
use crate::render::surface_output_kind;
#[cfg(windows)]
use crate::render::D3d11WindowSurface;
use crate::render::{GpuYuvRenderer, OverlayQuad, RenderColorOptions, SurfaceDrawResult};

struct WindowPlaybackState {
    video: Option<Arc<VideoPlaybackShared>>,
    audio: Option<Arc<PlaybackShared>>,
    /// (開始時刻, 基準位置, pause, duration, speed)
    fallback_clock: Option<(Instant, f64, bool, f64, f64)>,
    generation: u64,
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

/// 窓入力から上位層へ受け渡す再生操作イベント。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowInputEvent {
    AdjustVolumeTicks(f64),
    SilentFrameStep,
    SilentFrameBackStep,
    TogglePause,
}

type WindowInputNotify = Arc<dyn Fn() + Send + Sync>;
type WindowWakeNotify = Arc<dyn Fn() + Send + Sync>;

const WINDOW_INPUT_QUEUE_CAPACITY: usize = 64;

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
    window_control_revision: AtomicU64,
    geometry_revision: AtomicU64,
    media_title: Mutex<Option<String>>,
    window_id: Mutex<Option<u64>>,
    window_mode: AtomicBool,
    window_notifications: Mutex<Vec<(&'static str, WindowPropertyValue)>>,
    shutdown: AtomicBool,
    tone_mapping: Mutex<ToneMapping>,
    hdr_compute_peak: AtomicBool,
    input_events: Mutex<VecDeque<WindowInputEvent>>,
    input_notify: Mutex<Option<WindowInputNotify>>,
    wake_notify: Mutex<Option<WindowWakeNotify>>,
    frame_wake_notify: Mutex<Option<WindowWakeNotify>>,
    session_notify: Mutex<Option<WindowWakeNotify>>,
    renderer_state: Mutex<RendererReadyState>,
    renderer_ready: Condvar,
}

impl WindowPlaybackLink {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WindowPlaybackState {
                video: None,
                audio: None,
                fallback_clock: None,
                generation: 0,
            }),
            window_control: Mutex::new(WindowControlState::default()),
            window_control_revision: AtomicU64::new(0),
            geometry_revision: AtomicU64::new(0),
            media_title: Mutex::new(None),
            window_id: Mutex::new(None),
            window_mode: AtomicBool::new(false),
            window_notifications: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            tone_mapping: Mutex::new(ToneMapping::Clip),
            hdr_compute_peak: AtomicBool::new(false),
            input_events: Mutex::new(VecDeque::new()),
            input_notify: Mutex::new(None),
            wake_notify: Mutex::new(None),
            frame_wake_notify: Mutex::new(None),
            session_notify: Mutex::new(None),
            renderer_state: Mutex::new(RendererReadyState::Unavailable),
            renderer_ready: Condvar::new(),
        }
    }

    pub fn set_renderer_ready(&self, renderer: Arc<GpuYuvRenderer>) {
        let mut state = self
            .renderer_state
            .lock()
            .expect("renderer ready state poisoned");
        *state = RendererReadyState::Ready(renderer);
        self.renderer_ready.notify_all();
    }

    pub fn set_renderer_unavailable(&self) {
        let mut state = self
            .renderer_state
            .lock()
            .expect("renderer ready state poisoned");
        *state = RendererReadyState::Unavailable;
        self.renderer_ready.notify_all();
    }

    pub fn renderer(&self) -> Option<Arc<GpuYuvRenderer>> {
        let state = self
            .renderer_state
            .lock()
            .expect("renderer ready state poisoned");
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
        let mut state = self
            .renderer_state
            .lock()
            .expect("renderer ready state poisoned");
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
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(20));
            let (next_state, _) = self
                .renderer_ready
                .wait_timeout(state, wait_for)
                .expect("renderer ready state poisoned");
            state = next_state;
        }
    }

    pub fn set_hdr_options(&self, tone_mapping: ToneMapping, hdr_compute_peak: bool) {
        *self.tone_mapping.lock().expect("tone mapping poisoned") = tone_mapping;
        self.hdr_compute_peak
            .store(hdr_compute_peak, Ordering::Release);
        self.notify_wake();
    }

    pub fn hdr_options(&self) -> (ToneMapping, bool) {
        (
            *self.tone_mapping.lock().expect("tone mapping poisoned"),
            self.hdr_compute_peak.load(Ordering::Acquire),
        )
    }

    /// 入力イベント到着を上位層へ知らせるコールバックを登録する。
    pub fn set_input_notify(&self, callback: Option<WindowInputNotify>) {
        *self
            .input_notify
            .lock()
            .expect("window input notify poisoned") = callback;
    }

    /// イベントループを即時起床させるコールバックを登録する。
    pub fn set_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *self
            .wake_notify
            .lock()
            .expect("window wake notify poisoned") = callback;
    }

    /// 映像フレーム到着時にイベントループの起床スケジュール再評価だけを促すコールバックを登録する。
    fn set_frame_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *self
            .frame_wake_notify
            .lock()
            .expect("window frame wake notify poisoned") = callback;
    }

    pub fn set_session_notify(&self, callback: Option<WindowWakeNotify>) {
        *self
            .session_notify
            .lock()
            .expect("window session notify poisoned") = callback;
    }

    pub fn wake(&self) {
        self.notify_wake();
    }

    fn notify_session(&self) {
        if let Some(callback) = self
            .session_notify
            .lock()
            .expect("window session notify poisoned")
            .clone()
        {
            callback();
        }
    }

    fn notify_wake(&self) {
        self.notify_session();
        for callback in [self
            .wake_notify
            .lock()
            .expect("window wake notify poisoned")
            .clone()]
        .into_iter()
        .flatten()
        {
            callback();
        }
    }

    fn notify_frame_arrival(&self) {
        self.notify_session();
        let frame_cb = self
            .frame_wake_notify
            .lock()
            .expect("window frame wake notify poisoned")
            .clone();
        if let Some(callback) = frame_cb {
            callback();
            return;
        }
        let wake_cb = self
            .wake_notify
            .lock()
            .expect("window wake notify poisoned")
            .clone();
        if let Some(callback) = wake_cb {
            callback();
        }
    }

    fn playback_paused(&self) -> bool {
        self.state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .map(|(_, _, paused, _, _)| paused)
            .unwrap_or(true)
    }

    pub(crate) fn push_input_event(&self, event: WindowInputEvent) {
        {
            let mut events = self
                .input_events
                .lock()
                .expect("window input events poisoned");
            let mut coalesced = false;
            if let WindowInputEvent::AdjustVolumeTicks(ticks) = event {
                if let Some(WindowInputEvent::AdjustVolumeTicks(pending)) = events
                    .iter_mut()
                    .rev()
                    .find(|queued| matches!(queued, WindowInputEvent::AdjustVolumeTicks(_)))
                {
                    *pending += ticks;
                    coalesced = true;
                }
            }
            if !coalesced {
                if events.len() >= WINDOW_INPUT_QUEUE_CAPACITY {
                    events.pop_front();
                }
                events.push_back(event);
            }
        }
        let callback = self
            .input_notify
            .lock()
            .expect("window input notify poisoned")
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub fn drain_input_events(&self) -> Vec<WindowInputEvent> {
        self.input_events
            .lock()
            .expect("window input events poisoned")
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
        let mut state = self.state.lock().expect("window playback state poisoned");
        if generation < state.generation {
            return;
        }
        state.generation = generation;
        state.video = video;
        state.audio = audio;
        state.fallback_clock = Some((Instant::now(), start_seconds, false, duration_seconds, 1.0));
        drop(state);
        if let Some(video) = self.playback().0 {
            let weak = Arc::downgrade(self);
            video.set_frame_arrival_notify(Some(Arc::new(move || {
                if let Some(link) = weak.upgrade() {
                    link.notify_frame_arrival();
                }
            })));
        }
        self.notify_wake();
    }

    pub fn notify_seek(&self, seconds: f64, generation: u64) {
        let mut state = self.state.lock().expect("window playback state poisoned");
        if generation != state.generation {
            return;
        }
        if let Some((instant, base, _, duration, _)) = state.fallback_clock.as_mut() {
            *instant = Instant::now();
            *base = clamp_media_seconds(seconds, *duration);
        }
        self.notify_wake();
    }

    /// 倍速をフォールバッククロックへ反映する。位置の連続性を保つため基準を畳み込む。
    pub fn set_speed(&self, speed: f64) {
        if let Some((instant, base, paused, duration, current)) = self
            .state
            .lock()
            .expect("window playback state poisoned")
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
        }
        self.notify_wake();
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some((instant, base, current, duration, speed)) = self
            .state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .as_mut()
        {
            if paused == *current {
                return;
            }
            if paused {
                *base = clamp_media_seconds(
                    *base + instant.elapsed().as_secs_f64() * (*speed).max(0.0),
                    *duration,
                );
            } else {
                *instant = Instant::now();
            }
            *current = paused;
        }
        self.notify_wake();
    }

    pub fn fallback_seconds(&self) -> f64 {
        self.state
            .lock()
            .expect("window playback state poisoned")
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
        self.state
            .lock()
            .expect("window playback state poisoned")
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
        let state = self.state.lock().expect("window playback state poisoned");
        (state.video.clone(), state.audio.clone(), state.generation)
    }

    pub fn clear_playback(&self, generation: u64) {
        let mut state = self.state.lock().expect("window playback state poisoned");
        state.generation = state.generation.max(generation);
        state.video = None;
        state.audio = None;
        state.fallback_clock = None;
        drop(state);
        self.notify_wake();
    }

    pub fn configure_window_control(&self, state: WindowControlState) {
        *self.window_control.lock().expect("window control poisoned") = state;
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
        self.window_notifications
            .lock()
            .expect("window notifications poisoned")
            .retain(|(queued, _)| *queued != property);
    }

    pub fn window_control_state(&self) -> WindowControlState {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .clone()
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        let mut control = self.window_control.lock().expect("window control poisoned");
        control.fullscreen = fullscreen;
        self.bump_window_control_revision();
        self.remove_pending_window_notification_locked("fullscreen", &mut control);
    }

    pub fn set_maximized(&self, maximized: bool) {
        let mut control = self.window_control.lock().expect("window control poisoned");
        control.maximized = maximized;
        self.bump_window_control_revision();
        self.remove_pending_window_notification_locked("window-maximized", &mut control);
    }

    pub fn set_ontop(&self, ontop: bool) {
        let mut control = self.window_control.lock().expect("window control poisoned");
        control.ontop = ontop;
        self.bump_window_control_revision();
        self.remove_pending_window_notification_locked("ontop", &mut control);
    }

    /// 窓 UI 起点でフルスクリーン状態を切り替え、IPC observer 通知もキューする。
    pub fn set_fullscreen_from_ui(&self, fullscreen: bool) {
        {
            let mut control = self.window_control.lock().expect("window control poisoned");
            control.fullscreen = fullscreen;
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
            let mut notifications = self
                .window_notifications
                .lock()
                .expect("window notifications poisoned");
            notifications.retain(|(queued, _)| *queued != "fullscreen");
            notifications.push(("fullscreen", WindowPropertyValue::Bool(fullscreen)));
        }
        self.notify_session();
        self.notify_wake();
    }

    /// 窓 UI 起点で常時最前面状態を切り替え、IPC observer 通知もキューする。
    pub fn set_ontop_from_ui(&self, ontop: bool) {
        {
            let mut control = self.window_control.lock().expect("window control poisoned");
            control.ontop = ontop;
            self.window_control_revision.fetch_add(1, Ordering::AcqRel);
            let mut notifications = self
                .window_notifications
                .lock()
                .expect("window notifications poisoned");
            notifications.retain(|(queued, _)| *queued != "ontop");
            notifications.push(("ontop", WindowPropertyValue::Bool(ontop)));
        }
        self.notify_session();
        self.notify_wake();
    }

    pub fn set_media_title(&self, title: Option<String>) {
        let mut current = self.media_title.lock().expect("media title poisoned");
        if *current != title {
            *current = title;
            drop(current);
            self.notify_wake();
        }
    }

    pub fn media_title(&self) -> Option<String> {
        self.media_title
            .lock()
            .expect("media title poisoned")
            .clone()
    }

    pub fn set_border(&self, border: bool) {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .border = border;
        self.bump_window_control_revision();
    }

    pub fn set_geometry(&self, geometry: Option<String>) {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .geometry = geometry;
        self.geometry_revision.fetch_add(1, Ordering::AcqRel);
        self.bump_window_control_revision();
    }

    pub fn set_window_id(&self, window_id: u64) {
        let mut current = self.window_id.lock().expect("window id poisoned");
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
        let mut control = self.window_control.lock().expect("window control poisoned");
        if self.window_control_revision() != expected_revision {
            return false;
        }
        let changed = {
            let mut notifications = self
                .window_notifications
                .lock()
                .expect("window notifications poisoned");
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
        drop(control);
        if changed {
            self.notify_session();
        }
        true
    }

    pub fn queue_window_notification(&self, property: &'static str, value: WindowPropertyValue) {
        let mut notifications = self
            .window_notifications
            .lock()
            .expect("window notifications poisoned");
        notifications.retain(|(queued, _)| *queued != property);
        notifications.push((property, value));
        drop(notifications);
        self.notify_session();
    }

    pub fn drain_window_notifications(&self) -> Vec<(&'static str, WindowPropertyValue)> {
        std::mem::take(
            &mut *self
                .window_notifications
                .lock()
                .expect("window notifications poisoned"),
        )
    }

    pub fn window_id(&self) -> Option<u64> {
        *self.window_id.lock().expect("window id poisoned")
    }

    pub fn set_window_mode(&self, enabled: bool) {
        self.window_mode.store(enabled, Ordering::Release);
        let mut state = self
            .renderer_state
            .lock()
            .expect("renderer ready state poisoned");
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
        self.notify_wake();
        self.input_notify
            .lock()
            .expect("window input notify poisoned")
            .take();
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

fn select_geometry_monitor(
    event_loop: &ActiveEventLoop,
    window: &Window,
    screen_index: Option<usize>,
) -> Option<MonitorHandle> {
    let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    resolve_preferred_monitor(
        false,
        window.current_monitor(),
        screen_index.and_then(|index| monitors.get(index).cloned()),
        monitors.into_iter().next(),
    )
}

/// 実行時のフルスクリーン切替や geometry 再適用（一括整列等）向けのモニター選択。
/// 起動時指定（`--screen`）より現在ウィンドウが表示中のモニターを優先し、
/// 取得できない場合のみ起動時指定・先頭モニターへフォールバックする。
fn select_current_monitor(
    event_loop: &ActiveEventLoop,
    window: &Window,
    screen_index: Option<usize>,
) -> Option<MonitorHandle> {
    let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    resolve_preferred_monitor(
        true,
        window.current_monitor(),
        screen_index.and_then(|index| monitors.get(index).cloned()),
        monitors.into_iter().next(),
    )
}

/// 初期配置か実行時操作かに応じて優先するモニターを選ぶ純粋ヘルパ。
fn resolve_preferred_monitor<T>(
    prefer_current: bool,
    current_monitor: Option<T>,
    configured_monitor: Option<T>,
    fallback_monitor: Option<T>,
) -> Option<T> {
    if prefer_current {
        current_monitor.or(configured_monitor).or(fallback_monitor)
    } else {
        configured_monitor.or(current_monitor).or(fallback_monitor)
    }
}

fn resolve_geometry_position(spec: GeometrySpec, monitor: &MonitorHandle) -> PhysicalPosition<i32> {
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let width = i64::from(spec.width);
    let height = i64::from(spec.height);
    let monitor_x = i64::from(monitor_position.x);
    let monitor_y = i64::from(monitor_position.y);
    let monitor_width = i64::from(monitor_size.width);
    let monitor_height = i64::from(monitor_size.height);
    let x = match spec.x {
        Some(x) if x >= 0 => monitor_x + i64::from(x),
        Some(x) => monitor_x + monitor_width - width + i64::from(x),
        None => monitor_x + (monitor_width - width).max(0) / 2,
    };
    let y = match spec.y {
        Some(y) if y >= 0 => monitor_y + i64::from(y),
        Some(y) => monitor_y + monitor_height - height + i64::from(y),
        None => monitor_y + (monitor_height - height).max(0) / 2,
    };
    PhysicalPosition::new(
        x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    )
}

#[cfg(windows)]
fn apply_geometry_to_window(window: &Window, spec: GeometrySpec, monitor: Option<&MonitorHandle>) {
    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
    if spec.x.is_some() || spec.y.is_some() {
        if let Some(monitor) = monitor {
            window.set_outer_position(resolve_geometry_position(spec, monitor));
        }
    }
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "64"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    window
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "32"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    u64::from(window)
}

fn numeric_window_id(window: &Window) -> Option<u64> {
    let raw = window.window_handle().ok()?.as_raw();
    match raw {
        #[cfg(windows)]
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as u64),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xlib(handle) => Some(xlib_window_id(handle.window)),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xcb(handle) => Some(u64::from(handle.window.get())),
        _ => None,
    }
}

fn mouse_wheel_volume_ticks(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y / 30.0,
    }
}

fn unmodified_frame_step_key(key: &str, modifiers: ModifiersState) -> Option<WindowInputEvent> {
    if !modifiers.is_empty() {
        return None;
    }
    match key {
        "," => Some(WindowInputEvent::SilentFrameBackStep),
        "." => Some(WindowInputEvent::SilentFrameStep),
        _ => None,
    }
}

/// ボーダーレス再生窓の最小短辺（論理 px）。
pub const MIN_SHORT_EDGE_LOGICAL: f64 = 160.0;

/// 物理スクリーン座標上の矩形（左上座標と幅高さ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

fn sanitize_dar(dar: f64) -> f64 {
    if dar.is_finite() && dar > 0.01 && dar < 100.0 {
        dar
    } else {
        16.0 / 9.0
    }
}

fn sanitize_scale(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.1 {
        scale_factor
    } else {
        1.0
    }
}

fn dar_client_height_bounds(
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
    frame_extra: (i32, i32),
) -> (f64, f64) {
    let dar = sanitize_dar(dar);
    let scale = sanitize_scale(scale_factor);
    let min_short = (MIN_SHORT_EDGE_LOGICAL * scale).round().max(1.0);
    let mut min_h = if dar >= 1.0 {
        min_short
    } else {
        min_short / dar
    };
    let max_h = if let Some(work) = work_area {
        let avail_w = f64::from((work.width - frame_extra.0.max(0)).max(1));
        let avail_h = f64::from((work.height - frame_extra.1.max(0)).max(1));
        avail_h.min(avail_w / dar).max(1.0)
    } else {
        f64::MAX
    };
    if min_h > max_h {
        min_h = max_h;
    }
    (min_h, max_h)
}

/// 比例アンカー方式による非モーダル移動のウィンドウ左上座標を算出する。
/// 異 DPI モニター跨ぎで OS がウィンドウ寸法を変更しても、開始時の掴み比率を維持してピンポンを防ぐ。
pub fn compute_proportional_move_position(
    cursor_px: (i32, i32),
    grab_ratio: (f64, f64),
    current_window_size_px: (i32, i32),
) -> (i32, i32) {
    let rx = grab_ratio.0.clamp(0.0, 1.0);
    let ry = grab_ratio.1.clamp(0.0, 1.0);
    let new_x = (f64::from(cursor_px.0) - rx * f64::from(current_window_size_px.0)).round() as i32;
    let new_y = (f64::from(cursor_px.1) - ry * f64::from(current_window_size_px.1)).round() as i32;
    (new_x, new_y)
}

/// 8 方向 DAR 固定リサイズの新しい外枠矩形を算出する。
///
/// - 4 辺（East / West / North / South）: 対向辺を固定し直交軸の中心を維持する。
/// - 4 隅（NE / NW / SE / SW）: 対向角を固定し `(raw_w, raw_h)` を DAR 対角ベクトル `(dar, 1.0)` へ直交射影する。
/// - 最小短辺 `MIN_SHORT_EDGE_LOGICAL` と作業領域内接上限へクランプし、`--border=yes` 時は外枠差分を加減算する。
#[allow(clippy::too_many_arguments)]
pub fn compute_dar_resize_rect(
    edge: ResizeEdge,
    start_outer: PixelRect,
    frame_extra: (i32, i32),
    start_cursor: (i32, i32),
    cursor: (i32, i32),
    dar: f64,
    scale_factor: f64,
    work_area: PixelRect,
) -> PixelRect {
    let dar = sanitize_dar(dar);
    let extra_w = f64::from(frame_extra.0.max(0));
    let extra_h = f64::from(frame_extra.1.max(0));
    let start_cw = (f64::from(start_outer.width) - extra_w).max(1.0);
    let start_ch = (f64::from(start_outer.height) - extra_h).max(1.0);
    let dx = f64::from(cursor.0 - start_cursor.0);
    let dy = f64::from(cursor.1 - start_cursor.1);

    let raw_ch = match edge {
        ResizeEdge::East => (start_cw + dx) / dar,
        ResizeEdge::West => (start_cw - dx) / dar,
        ResizeEdge::South => start_ch + dy,
        ResizeEdge::North => start_ch - dy,
        ResizeEdge::SouthEast => {
            let rw = start_cw + dx;
            let rh = start_ch + dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::SouthWest => {
            let rw = start_cw - dx;
            let rh = start_ch + dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::NorthEast => {
            let rw = start_cw + dx;
            let rh = start_ch - dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::NorthWest => {
            let rw = start_cw - dx;
            let rh = start_ch - dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
    };

    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, Some(work_area), frame_extra);
    let ch = raw_ch.clamp(min_h, max_h);
    let cw = ch * dar;

    let out_w = (cw + extra_w).round().max(1.0) as i32;
    let out_h = (ch + extra_h).round().max(1.0) as i32;

    let start_right = start_outer.x + start_outer.width;
    let start_bottom = start_outer.y + start_outer.height;
    let cx = f64::from(start_outer.x) + f64::from(start_outer.width) * 0.5;
    let cy = f64::from(start_outer.y) + f64::from(start_outer.height) * 0.5;

    let (x, y) = match edge {
        ResizeEdge::East => (start_outer.x, (cy - f64::from(out_h) * 0.5).round() as i32),
        ResizeEdge::West => (
            start_right - out_w,
            (cy - f64::from(out_h) * 0.5).round() as i32,
        ),
        ResizeEdge::South => ((cx - f64::from(out_w) * 0.5).round() as i32, start_outer.y),
        ResizeEdge::North => (
            (cx - f64::from(out_w) * 0.5).round() as i32,
            start_bottom - out_h,
        ),
        ResizeEdge::SouthEast => (start_outer.x, start_outer.y),
        ResizeEdge::SouthWest => (start_right - out_w, start_outer.y),
        ResizeEdge::NorthEast => (start_outer.x, start_bottom - out_h),
        ResizeEdge::NorthWest => (start_right - out_w, start_bottom - out_h),
    };

    PixelRect {
        x,
        y,
        width: out_w,
        height: out_h,
    }
}

/// 基準面積 `reference_area_px` と対象 DAR からクライアント寸法 `(w, h)` を算出する。
pub fn compute_size_for_reference_area(
    reference_area_px: f64,
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
    frame_extra: (i32, i32),
) -> (u32, u32) {
    let dar = sanitize_dar(dar);
    let area = if reference_area_px.is_finite() && reference_area_px > 1.0 {
        reference_area_px
    } else {
        480.0 * 270.0
    };
    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, work_area, frame_extra);
    let ch = (area / dar).sqrt().clamp(min_h, max_h);
    let cw = ch * dar;
    (cw.round().max(1.0) as u32, ch.round().max(1.0) as u32)
}

/// 現在左上座標を基準に、作業領域の右端・下端はみ出しのみをクランプする。
pub fn clamp_position_right_bottom(
    pos: (i32, i32),
    outer_size: (i32, i32),
    work_area: PixelRect,
) -> (i32, i32) {
    let max_x = work_area.x + work_area.width - outer_size.0;
    let max_y = work_area.y + work_area.height - outer_size.1;
    let x = if pos.0 > max_x {
        max_x.max(work_area.x)
    } else {
        pos.0
    };
    let y = if pos.1 > max_y {
        max_y.max(work_area.y)
    } else {
        pos.1
    };
    (x, y)
}

/// 非 Windows 環境の `WindowEvent::Resized` 用 DAR 補正寸法を算出する。
///
/// 変更された軸（水平辺のみ・垂直辺のみ・両軸同時）に応じて基準軸を選び、
/// 最小短辺 `MIN_SHORT_EDGE_LOGICAL` および作業領域内接上限へクランプした `(cw, ch)` を返す。
/// 既に DAR と上下限を満たす場合は `None` を返す。
pub fn compute_non_windows_dar_corrected_size(
    prev_size: Option<(u32, u32)>,
    new_size: (u32, u32),
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
) -> Option<(u32, u32)> {
    if new_size.0 == 0 || new_size.1 == 0 {
        return None;
    }
    let dar = sanitize_dar(dar);
    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, work_area, (0, 0));
    let expected_w = (f64::from(new_size.1) * dar).round().max(1.0) as u32;
    let h_f = f64::from(new_size.1);
    let within_bounds = h_f + 1.0 >= min_h && h_f - 1.0 <= max_h;
    if expected_w.abs_diff(new_size.0) <= 2 && within_bounds {
        return None;
    }
    let raw_ch = match prev_size {
        Some((pw, ph)) => {
            let dw = new_size.0.abs_diff(pw);
            let dh = new_size.1.abs_diff(ph);
            if dw > 0 && dh == 0 {
                f64::from(new_size.0) / dar
            } else if dh > 0 && dw == 0 {
                f64::from(new_size.1)
            } else {
                (f64::from(new_size.0) * dar + f64::from(new_size.1)) / (dar * dar + 1.0)
            }
        }
        None => (f64::from(new_size.0) * dar + f64::from(new_size.1)) / (dar * dar + 1.0),
    };
    let ch = raw_ch.clamp(min_h, max_h);
    let cw = (ch * dar).round().max(1.0) as u32;
    let ch = ch.round().max(1.0) as u32;
    ((cw, ch) != new_size).then_some((cw, ch))
}

/// 右クリック一時停止の押下〜解放状態機械（タイトルバー抑止・5 px スロップ判定）。
#[derive(Debug, Default, Clone, Copy)]
pub struct RightClickPauseTracker {
    press_origin_logical: Option<(f64, f64)>,
}

impl RightClickPauseTracker {
    pub fn on_press(&mut self, zone: HitZone, pos_logical: (f64, f64), left_drag_active: bool) {
        if !left_drag_active && zone == HitZone::VideoCanvas {
            self.press_origin_logical = Some(pos_logical);
        } else {
            self.press_origin_logical = None;
        }
    }

    pub fn on_move(&mut self, pos_logical: (f64, f64)) {
        if let Some(origin) = self.press_origin_logical {
            if (pos_logical.0 - origin.0).hypot(pos_logical.1 - origin.1) > RIGHT_CLICK_SLOP_LOGICAL
            {
                self.press_origin_logical = None;
            }
        }
    }

    pub fn on_release(
        &mut self,
        zone: HitZone,
        pos_logical: (f64, f64),
        left_drag_active: bool,
    ) -> bool {
        let Some(origin) = self.press_origin_logical.take() else {
            return false;
        };
        if left_drag_active || zone != HitZone::VideoCanvas {
            return false;
        }
        (pos_logical.0 - origin.0).hypot(pos_logical.1 - origin.1) <= RIGHT_CLICK_SLOP_LOGICAL
    }

    pub fn cancel(&mut self) {
        self.press_origin_logical = None;
    }
}

fn cursor_icon_for_hit(hit: HitZone) -> CursorIcon {
    match hit {
        HitZone::Resize(ResizeEdge::North | ResizeEdge::South) => CursorIcon::NsResize,
        HitZone::Resize(ResizeEdge::East | ResizeEdge::West) => CursorIcon::EwResize,
        HitZone::Resize(ResizeEdge::NorthEast | ResizeEdge::SouthWest) => CursorIcon::NeswResize,
        HitZone::Resize(ResizeEdge::NorthWest | ResizeEdge::SouthEast) => CursorIcon::NwseResize,
        HitZone::TitleBarButton(_) => CursorIcon::Pointer,
        HitZone::TitleBarDrag | HitZone::VideoCanvas => CursorIcon::Default,
    }
}

#[cfg(not(windows))]
fn resize_edge_to_winit(edge: ResizeEdge) -> ResizeDirection {
    match edge {
        ResizeEdge::North => ResizeDirection::North,
        ResizeEdge::South => ResizeDirection::South,
        ResizeEdge::East => ResizeDirection::East,
        ResizeEdge::West => ResizeDirection::West,
        ResizeEdge::NorthEast => ResizeDirection::NorthEast,
        ResizeEdge::NorthWest => ResizeDirection::NorthWest,
        ResizeEdge::SouthEast => ResizeDirection::SouthEast,
        ResizeEdge::SouthWest => ResizeDirection::SouthWest,
    }
}

#[cfg(windows)]
fn win32_hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

#[cfg(windows)]
fn win32_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: 有効なスタック上の POINT へのポインタを渡すだけ。
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
    (ok != 0).then_some((pt.x, pt.y))
}

#[cfg(windows)]
fn win32_window_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<PixelRect> {
    let mut rect = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: 有効な HWND とスタック上の RECT ポインタを渡す。
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) };
    (ok != 0).then_some(PixelRect {
        x: rect.left,
        y: rect.top,
        width: (rect.right - rect.left).max(1),
        height: (rect.bottom - rect.top).max(1),
    })
}

#[cfg(windows)]
fn win32_frame_extra(hwnd: windows_sys::Win32::Foundation::HWND, outer: PixelRect) -> (i32, i32) {
    let mut client = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: 有効な HWND とスタック上の RECT ポインタを渡す。
    let ok =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client) };
    if ok == 0 {
        return (0, 0);
    }
    let cw = (client.right - client.left).max(0);
    let ch = (client.bottom - client.top).max(0);
    ((outer.width - cw).max(0), (outer.height - ch).max(0))
}

#[cfg(windows)]
fn win32_work_area(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<PixelRect> {
    use windows::Win32::Foundation::HWND as WinHwnd;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    // SAFETY: Win32 GDI のモニター情報取得。サイズフィールドを明示設定して呼び出す。
    unsafe {
        let hmon = MonitorFromWindow(WinHwnd(hwnd), MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
        let r = info.rcWork;
        Some(PixelRect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(1),
            height: (r.bottom - r.top).max(1),
        })
    }
}

#[cfg(windows)]
fn win32_set_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    // SAFETY: 自スレッド所有のウィンドウ HWND へマウスキャプチャを設定する。
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
    }
}

#[cfg(windows)]
fn win32_release_capture() {
    // SAFETY: 自スレッドのマウスキャプチャを解放する。未保持時も安全。
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
    }
}

#[cfg(windows)]
fn win32_set_window_pos_move(hwnd: windows_sys::Win32::Foundation::HWND, x: i32, y: i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };
    // SAFETY: 単一 SetWindowPos 呼び出しで移動のみ適用する。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn win32_set_window_pos_rect(hwnd: windows_sys::Win32::Foundation::HWND, rect: PixelRect) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    // SAFETY: 単一 SetWindowPos 呼び出しで座標と寸法を同時適用する。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rect.x,
            rect.y,
            rect.width.max(1),
            rect.height.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn win32_reapply_topmost(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    // SAFETY: 自スレッド所有のウィンドウ HWND へ HWND_TOPMOST を直接再適用する。
    // winit 0.30 の set_window_level は内部 WindowFlags 差分が空のとき SetWindowPos を
    // 省略するため、フルスクリーン解除時の最前面維持には Win32 API を直接呼ぶ必要がある。
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
enum ActiveWindowDrag {
    Move {
        hwnd: windows_sys::Win32::Foundation::HWND,
        grab_ratio: (f64, f64),
    },
    Resize {
        hwnd: windows_sys::Win32::Foundation::HWND,
        edge: ResizeEdge,
        start_outer: PixelRect,
        frame_extra: (i32, i32),
        start_cursor: (i32, i32),
        dar: f64,
        scale_factor: f64,
        work_area: PixelRect,
    },
}

struct PlayerWindowApp {
    link: Arc<WindowPlaybackLink>,
    title: String,
    last_window_title: String,
    window: Option<Arc<Window>>,
    #[cfg(windows)]
    surface: Option<D3d11WindowSurface>,
    #[cfg(not(windows))]
    instance: Option<wgpu::Instance>,
    #[cfg(not(windows))]
    surface: Option<wgpu::Surface<'static>>,
    #[cfg(not(windows))]
    surface_config: Option<wgpu::SurfaceConfiguration>,
    #[cfg(not(windows))]
    surface_capabilities: Option<wgpu::SurfaceCapabilities>,
    #[cfg(not(windows))]
    sdr_surface_format: Option<wgpu::TextureFormat>,
    renderer: Option<Arc<GpuYuvRenderer>>,
    current_frame: Option<TimedYuv420Frame>,
    current_frame_presented: bool,
    current_generation: Option<u64>,
    surface_cleared: bool,
    init_error: Option<String>,
    screen_index: Option<usize>,
    applied_window_state: Option<WindowControlState>,
    pending_mode_change: Option<Instant>,
    /// 全画面・最大化中に保留された geometry を通常窓復帰後へ適用し、
    /// 同一文字列の再整列（Tile）も確実に再適用するため、適用済みの geometry 世代番号を記録する。
    applied_geometry_revision: Option<u64>,
    /// 起動直後の初期配置（`--screen` 優先）が完了したか。
    /// 完了後のフルスクリーン切替や実行時 `geometry` 再適用（整列等）は現在表示中モニターを優先する。
    initial_placement_done: bool,
    modifiers: ModifiersState,
    timer_resolution: PlaybackTimerResolution,
    pending_resize: Option<(u32, u32)>,
    scheduled_frame_redraw: bool,
    force_repaint: bool,
    overlay_cache: TitleBarOverlayCache,
    overlay_visible: bool,
    hovered_button: Option<TitleBarButton>,
    pressed_button: Option<TitleBarButton>,
    last_cursor_logical: Option<(f64, f64)>,
    last_drawn_overlay_visible: bool,
    last_drawn_visual_key: Option<TitleBarVisualKey>,
    right_click_tracker: RightClickPauseTracker,
    reference_area_px: f64,
    last_scale_factor: f64,
    last_video_dar: Option<f64>,
    pre_fullscreen_pos: Option<PhysicalPosition<i32>>,
    #[cfg(windows)]
    active_drag: Option<ActiveWindowDrag>,
    #[cfg(windows)]
    button_capture_active: bool,
    #[cfg(not(windows))]
    last_inner_size: Option<(u32, u32)>,
    #[cfg(not(windows))]
    pending_dar_correction: Option<(u32, u32)>,
}

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

/// 再生中のみ Windows のタイマー分解能を 1ms へ引き上げ、
/// 一時停止・待機・終了時に即時解除してアイドル電力を損なわない RAII ガード。
#[derive(Default)]
struct PlaybackTimerResolution {
    active: bool,
}

impl PlaybackTimerResolution {
    fn set_playing(&mut self, playing: bool) {
        if self.active == playing {
            return;
        }
        #[cfg(windows)]
        // SAFETY: winmm の timeBeginPeriod / timeEndPeriod は対で呼ぶだけでメモリ安全性へ影響しない。
        unsafe {
            if playing {
                if timeBeginPeriod(1) == 0 {
                    self.active = true;
                }
            } else {
                timeEndPeriod(1);
                self.active = false;
            }
        }
        #[cfg(not(windows))]
        {
            self.active = playing;
        }
    }
}

impl Drop for PlaybackTimerResolution {
    fn drop(&mut self) {
        self.set_playing(false);
    }
}

impl PlayerWindowApp {
    fn new(link: Arc<WindowPlaybackLink>, title: String, screen_index: Option<usize>) -> Self {
        Self {
            link,
            last_window_title: title.clone(),
            title,
            window: None,
            #[cfg(windows)]
            surface: None,
            #[cfg(not(windows))]
            instance: None,
            #[cfg(not(windows))]
            surface: None,
            #[cfg(not(windows))]
            surface_config: None,
            #[cfg(not(windows))]
            surface_capabilities: None,
            #[cfg(not(windows))]
            sdr_surface_format: None,
            renderer: None,
            current_frame: None,
            current_frame_presented: false,
            current_generation: None,
            surface_cleared: false,
            init_error: None,
            screen_index,
            applied_window_state: None,
            pending_mode_change: None,
            applied_geometry_revision: None,
            initial_placement_done: false,
            modifiers: ModifiersState::empty(),
            timer_resolution: PlaybackTimerResolution::default(),
            pending_resize: None,
            scheduled_frame_redraw: false,
            force_repaint: false,
            overlay_cache: TitleBarOverlayCache::new(),
            overlay_visible: false,
            hovered_button: None,
            pressed_button: None,
            last_cursor_logical: None,
            last_drawn_overlay_visible: false,
            last_drawn_visual_key: None,
            right_click_tracker: RightClickPauseTracker::default(),
            reference_area_px: 480.0 * 270.0,
            last_scale_factor: 1.0,
            last_video_dar: None,
            pre_fullscreen_pos: None,
            #[cfg(windows)]
            active_drag: None,
            #[cfg(windows)]
            button_capture_active: false,
            #[cfg(not(windows))]
            last_inner_size: None,
            #[cfg(not(windows))]
            pending_dar_correction: None,
        }
    }

    fn effective_title(&self) -> String {
        self.link
            .media_title()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| self.title.clone())
    }

    fn sync_window_title(&mut self) {
        let title = self.effective_title();
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            if let Some(window) = self.window.as_ref() {
                window.set_title(&title);
            }
            if self.overlay_visible {
                self.request_overlay_repaint_if_changed();
            }
        }
    }

    fn current_dar(&self) -> f64 {
        self.current_frame
            .as_ref()
            .map(|f| sanitize_dar(f.frame.display_aspect_ratio()))
            .or(self.last_video_dar)
            .unwrap_or(16.0 / 9.0)
    }

    fn surface_dimensions(&self) -> Option<(u32, u32)> {
        #[cfg(windows)]
        {
            self.surface
                .as_ref()
                .map(|surface| (surface.width(), surface.height()))
        }
        #[cfg(not(windows))]
        {
            self.surface_config
                .as_ref()
                .map(|config| (config.width, config.height))
        }
    }

    fn build_title_bar_visual_key(
        &self,
        surface_width: u32,
        surface_height: u32,
    ) -> Option<TitleBarVisualKey> {
        if !self.overlay_visible || surface_width == 0 || surface_height == 0 {
            return None;
        }
        let scale = self
            .window
            .as_ref()
            .map(|w| sanitize_scale(w.scale_factor()))
            .unwrap_or_else(|| sanitize_scale(self.last_scale_factor));
        let bar_height_px = title_bar_height_px(scale, surface_height);
        if bar_height_px == 0 {
            return None;
        }
        let state = self.link.window_control_state();
        Some(TitleBarVisualKey {
            surface_width,
            bar_height_px,
            scale_milli: (scale * 1000.0).round().max(250.0) as u32,
            title: self.effective_title(),
            ontop: state.ontop,
            fullscreen: state.fullscreen,
            hovered_button: self.hovered_button,
            pressed_button: self.pressed_button,
        })
    }

    /// 一時停止中を含む M5 アイドル起床率 0.0 回/分を保つため、
    /// `overlay_visible` または `TitleBarVisualKey` が前回描画から実際に変化したときのみ
    /// `!self.is_window_hidden()` ガード付きで `request_redraw()` を発行する。
    fn request_overlay_repaint_if_changed(&mut self) {
        let desired_key = self
            .surface_dimensions()
            .and_then(|(w, h)| self.build_title_bar_visual_key(w, h));
        let changed = self.overlay_visible != self.last_drawn_overlay_visible
            || desired_key.as_ref() != self.last_drawn_visual_key.as_ref();
        if !changed {
            return;
        }
        if !self.is_window_hidden() {
            self.force_repaint = true;
            if self.current_frame.is_none() {
                self.surface_cleared = false;
            }
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
    }

    fn current_work_area(&self, window: &Window) -> Option<PixelRect> {
        #[cfg(windows)]
        {
            win32_hwnd(window).and_then(win32_work_area)
        }
        #[cfg(not(windows))]
        {
            window.current_monitor().map(|monitor| {
                let pos = monitor.position();
                let size = monitor.size();
                PixelRect {
                    x: pos.x,
                    y: pos.y,
                    width: (size.width as i32).max(1),
                    height: (size.height as i32).max(1),
                }
            })
        }
    }

    fn current_frame_extra(&self, window: &Window) -> (i32, i32) {
        #[cfg(windows)]
        {
            win32_hwnd(window)
                .and_then(|hwnd| win32_window_rect(hwnd).map(|r| win32_frame_extra(hwnd, r)))
                .unwrap_or((0, 0))
        }
        #[cfg(not(windows))]
        {
            let _ = window;
            (0, 0)
        }
    }

    fn is_dragging(&self) -> bool {
        #[cfg(windows)]
        {
            self.active_drag.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn release_button_capture(&mut self) {
        #[cfg(windows)]
        if self.button_capture_active {
            self.button_capture_active = false;
            win32_release_capture();
        }
    }

    #[cfg(not(windows))]
    fn request_programmatic_inner_size(&mut self, window: &Window, cw: u32, ch: u32) {
        let target = PhysicalSize::new(cw.max(1), ch.max(1));
        if window.inner_size() == target {
            self.pending_dar_correction = None;
            self.last_inner_size = Some((target.width, target.height));
            return;
        }
        match window.request_inner_size(target) {
            Some(actual) => {
                // 同期返却後にも `WindowEvent::Resized(actual)` が配送される環境があるため、
                // 期待寸法を保持して後続イベントでの `reference_area_px` 上書きを防ぐ。
                self.pending_dar_correction = Some((actual.width, actual.height));
                self.last_inner_size = Some((actual.width, actual.height));
            }
            None => {
                self.pending_dar_correction = Some((target.width, target.height));
            }
        }
    }

    /// モード遷移・geometry 再適用・DAR 追従リサイズで窓位置や寸法が変わった直後に、
    /// 残留ホバー／オーバーレイ表示を実カーソル状態と再同期する。
    fn sync_hover_after_window_geometry_change(&mut self, window: &Window, mode_changed: bool) {
        if !self.overlay_visible && self.last_cursor_logical.is_none() {
            return;
        }
        #[cfg(windows)]
        {
            let _ = mode_changed;
            self.sync_hover_from_win32_cursor(window);
        }
        #[cfg(not(windows))]
        {
            let scale = sanitize_scale(window.scale_factor());
            let inner = window.inner_size();
            let win_size_logical = (
                f64::from(inner.width) / scale,
                f64::from(inner.height) / scale,
            );
            if should_clear_hover_after_geometry_change(
                mode_changed,
                self.last_cursor_logical,
                win_size_logical,
                self.pressed_button.is_some(),
            ) {
                self.last_cursor_logical = None;
                self.hovered_button = None;
                self.overlay_visible = false;
                window.set_cursor(CursorIcon::Default);
                self.request_overlay_repaint_if_changed();
            }
        }
    }

    #[cfg(windows)]
    fn sync_hover_from_win32_cursor(&mut self, window: &Window) {
        let Some((cx, cy)) = win32_cursor_pos() else {
            return;
        };
        let Ok(inner_pos) = window.inner_position() else {
            return;
        };
        let scale = sanitize_scale(window.scale_factor());
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let pos_logical = (
            f64::from(cx - inner_pos.x) / scale,
            f64::from(cy - inner_pos.y) / scale,
        );
        let in_window = is_pos_in_window(pos_logical, win_size_logical);
        self.last_cursor_logical = in_window.then_some(pos_logical);
        let state = self.link.window_control_state();
        let in_title_bar = in_window && pos_logical.1 <= TITLE_BAR_HEIGHT_LOGICAL;
        let want_visible = in_title_bar || self.pressed_button.is_some();
        let hit = if in_window {
            hit_test_window(
                pos_logical,
                win_size_logical,
                want_visible,
                state.fullscreen,
                state.maximized,
            )
        } else {
            HitZone::VideoCanvas
        };
        window.set_cursor(if in_window {
            cursor_icon_for_hit(hit)
        } else {
            CursorIcon::Default
        });
        self.overlay_visible = want_visible;
        self.hovered_button = match hit {
            HitZone::TitleBarButton(button) if in_window => Some(button),
            _ => None,
        };
        self.request_overlay_repaint_if_changed();
    }

    fn end_active_drag(&mut self, update_reference_area: bool) {
        #[cfg(windows)]
        {
            let was_resize = matches!(self.active_drag, Some(ActiveWindowDrag::Resize { .. }));
            if self.active_drag.take().is_some() {
                win32_release_capture();
                if update_reference_area && was_resize {
                    if let Some(window) = self.window.as_ref() {
                        let inner = window.inner_size();
                        if inner.width > 0 && inner.height > 0 {
                            self.reference_area_px =
                                f64::from(inner.width) * f64::from(inner.height);
                        }
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = update_reference_area;
        }
    }

    /// `reference_area_px` を変えずに、指定 DAR へ面積不変リサイズし作業領域の右・下端はみ出しのみクランプする。
    fn apply_dar_size_for_current_area(
        &mut self,
        window: &Window,
        dar: f64,
        anchor_pos: Option<PhysicalPosition<i32>>,
    ) {
        let scale = sanitize_scale(window.scale_factor());
        let work_area = self.current_work_area(window);
        let frame_extra = self.current_frame_extra(window);
        let (cw, ch) = compute_size_for_reference_area(
            self.reference_area_px,
            dar,
            scale,
            work_area,
            frame_extra,
        );
        let outer_w = cw as i32 + frame_extra.0;
        let outer_h = ch as i32 + frame_extra.1;
        let base_pos = anchor_pos
            .or_else(|| window.outer_position().ok())
            .map(|p| (p.x, p.y));
        let target_pos = match (base_pos, work_area) {
            (Some(pos), Some(work)) => {
                Some(clamp_position_right_bottom(pos, (outer_w, outer_h), work))
            }
            (Some(pos), None) => Some(pos),
            (None, _) => None,
        };

        #[cfg(windows)]
        if let (Some(hwnd), Some((x, y))) = (win32_hwnd(window), target_pos) {
            win32_set_window_pos_rect(
                hwnd,
                PixelRect {
                    x,
                    y,
                    width: outer_w,
                    height: outer_h,
                },
            );
            self.sync_hover_after_window_geometry_change(window, false);
            return;
        }

        #[cfg(not(windows))]
        self.request_programmatic_inner_size(window, cw, ch);
        #[cfg(windows)]
        let _ = window.request_inner_size(PhysicalSize::new(cw, ch));
        if let Some((x, y)) = target_pos {
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
        self.sync_hover_after_window_geometry_change(window, false);
    }

    #[cfg(windows)]
    fn initialize_graphics(&mut self, window: &Arc<Window>) -> Result<(), YtbError> {
        let hwnd = match window
            .window_handle()
            .map_err(|error| YtbError::Render(format!("window handle 取得失敗: {error}")))?
            .as_raw()
        {
            RawWindowHandle::Win32(handle) => handle.hwnd.get(),
            _ => return Err(YtbError::Render("Win32 HWND を取得できませんでした".into())),
        };
        let size = window.inner_size();
        let (renderer, surface) = GpuYuvRenderer::new_for_hwnd(hwnd, size.width, size.height)?;
        let renderer = Arc::new(renderer);
        let cleared = renderer.clear_surface(&surface);
        self.surface_cleared = matches!(cleared, SurfaceDrawResult::Presented);
        self.link.set_renderer_ready(Arc::clone(&renderer));
        self.surface = Some(surface);
        self.renderer = Some(renderer);
        Ok(())
    }

    #[cfg(not(windows))]
    fn initialize_graphics(&mut self, window: &Arc<Window>) -> Result<(), YtbError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| YtbError::Render(format!("wgpu surface を作成できません: {error}")))?;
        let (renderer, capabilities) = GpuYuvRenderer::new_for_surface(&instance, &surface)?;
        let renderer = Arc::new(renderer);
        if capabilities.formats.is_empty() || capabilities.present_modes.is_empty() {
            return Err(YtbError::Render(
                "surface capabilities に利用可能な format または present mode がありません".into(),
            ));
        }
        let size = window.inner_size();
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .unwrap_or(capabilities.formats[0]);
        let present_mode = capabilities
            .present_modes
            .iter()
            .copied()
            .find(|mode| *mode == wgpu::PresentMode::Fifo)
            .unwrap_or(capabilities.present_modes[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            desired_maximum_frame_latency: 2,
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(renderer.device(), &config);
        let cleared = renderer.clear_surface(&surface);
        self.surface_cleared = matches!(cleared, SurfaceDrawResult::Presented);
        self.link.set_renderer_ready(Arc::clone(&renderer));
        self.instance = Some(instance);
        self.surface = Some(surface);
        self.surface_config = Some(config);
        self.surface_capabilities = Some(capabilities);
        self.sdr_surface_format = Some(format);
        self.renderer = Some(renderer);
        Ok(())
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), YtbError> {
        if self.window.is_some() {
            return Ok(());
        }
        let initial = self.link.window_control_state();
        let initial_title = self.effective_title();
        self.last_window_title = initial_title.clone();
        let initial_spec = initial
            .geometry
            .as_deref()
            .and_then(|value| parse_geometry(value).ok().flatten());
        // 生成時点で decorations / window_level / 初期寸法を確定し、1 フレーム白枠フラッシュと寸法ずれを防ぐ。
        let mut attributes = Window::default_attributes()
            .with_title(initial_title)
            .with_decorations(initial.border)
            .with_window_level(if initial.ontop {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        attributes = if let Some(spec) = initial_spec {
            attributes.with_inner_size(PhysicalSize::new(spec.width, spec.height))
        } else {
            attributes.with_inner_size(LogicalSize::new(640.0, 360.0))
        };
        let window = Arc::new(event_loop.create_window(attributes).map_err(|error| {
            YtbError::Render(format!("winit ウィンドウを作成できません: {error}"))
        })?);
        if let Some(window_id) = numeric_window_id(&window) {
            self.link.set_window_id(window_id);
        }
        self.applied_window_state = Some(WindowControlState {
            fullscreen: false,
            maximized: false,
            ontop: initial.ontop,
            border: initial.border,
            geometry: None,
        });
        self.last_scale_factor = sanitize_scale(window.scale_factor());
        // Windows で初期配置先モニターの HMONITOR に合わせてアダプター選定と HDR 対応判定を
        // 行えるよう、ウィンドウ配置を確定してからグラフィックスを初期化する。
        self.window = Some(Arc::clone(&window));
        self.apply_window_state(event_loop);
        let init_inner = window.inner_size();
        #[cfg(not(windows))]
        if init_inner.width > 0 && init_inner.height > 0 {
            self.last_inner_size = Some((init_inner.width, init_inner.height));
        }
        if let Some(spec) = initial_spec {
            self.reference_area_px = f64::from(spec.width.max(1)) * f64::from(spec.height.max(1));
        } else if init_inner.width > 0 && init_inner.height > 0 {
            self.reference_area_px = f64::from(init_inner.width) * f64::from(init_inner.height);
        }
        if self.screen_index.is_some() {
            let state = self.link.window_control_state();
            let has_position = state
                .geometry
                .as_deref()
                .and_then(|value| parse_geometry(value).ok().flatten())
                .is_some_and(|spec| spec.x.is_some() || spec.y.is_some());
            if !has_position {
                if let Some(window_ref) = self.window.as_ref() {
                    if let Some(monitor) =
                        select_geometry_monitor(event_loop, window_ref, self.screen_index)
                    {
                        let size = window_ref.inner_size();
                        let geometry = state
                            .geometry
                            .as_deref()
                            .and_then(|value| parse_geometry(value).ok().flatten());
                        window_ref.set_outer_position(resolve_geometry_position(
                            GeometrySpec {
                                width: geometry.map(|spec| spec.width).unwrap_or(size.width),
                                height: geometry.map(|spec| spec.height).unwrap_or(size.height),
                                x: None,
                                y: None,
                            },
                            &monitor,
                        ));
                    }
                }
            }
        }
        self.initial_placement_done = true;
        if let Err(error) = self.initialize_graphics(&window) {
            self.window = None;
            return Err(error);
        }
        Ok(())
    }

    /// IPC が更新した desired state をイベントループ側の実ウィンドウへ適用する。
    /// winit の窓操作をイベントループ所有側へ寄せるため、IPC スレッドから直接触らない。
    fn apply_window_state(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let control_revision = self.link.window_control_revision();
        let geometry_revision = self.link.geometry_revision();
        let desired = self.link.window_control_state();
        let previous = self.applied_window_state.clone().unwrap_or_default();
        let screen_index = self.screen_index;
        let apply_fullscreen = |window: &Window| {
            let monitor = desired
                .fullscreen
                .then(|| select_current_monitor(event_loop, window, screen_index))
                .flatten();
            window.set_fullscreen(
                desired
                    .fullscreen
                    .then_some(Fullscreen::Borderless(monitor)),
            );
        };
        // Windows では maximize 解除の ShowWindow が後から走ると fullscreen の
        // SetWindowPos を元サイズへ戻す。したがって全画面へ入るときは maximize を先に
        // 解き、全画面から出るときは fullscreen 解除を先に適用する。
        let mode_command_changed =
            previous.fullscreen != desired.fullscreen || previous.maximized != desired.maximized;
        if mode_command_changed {
            self.pending_mode_change = Some(Instant::now());
        }
        let entering_fullscreen = !previous.fullscreen && desired.fullscreen;
        let exiting_fullscreen = previous.fullscreen && !desired.fullscreen;
        if entering_fullscreen {
            self.end_active_drag(false);
            if !previous.maximized {
                self.pre_fullscreen_pos = window.outer_position().ok();
            }
        }
        if exiting_fullscreen {
            apply_fullscreen(&window);
        }
        if previous.maximized != desired.maximized {
            window.set_maximized(desired.maximized);
        }
        if entering_fullscreen {
            apply_fullscreen(&window);
        }
        if should_apply_window_level(previous.ontop, desired.ontop, exiting_fullscreen) {
            window.set_window_level(if desired.ontop {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
        if previous.border != desired.border {
            window.set_decorations(desired.border);
        }
        // geometry は全画面・最大化中に変更されることがある。その場合は実ウィンドウへ
        // 適用せず、通常窓へ戻った時点で保留分を適用する。また同一文字列の再整列（Tile）も
        // 手動移動・リサイズ後に確実に再適用するため、文字列比較ではなく世代番号で判定する。
        // 空 geometry は指定解除であり、ytb-player の既定配置（640x360 の中央）へ戻す。
        let mut applied_new_geometry = false;
        if self.applied_geometry_revision != Some(geometry_revision)
            && !desired.fullscreen
            && !desired.maximized
        {
            match desired.geometry.as_deref() {
                Some(value) => {
                    if let Ok(Some(spec)) = parse_geometry(value) {
                        let monitor = if self.initial_placement_done {
                            select_current_monitor(event_loop, &window, self.screen_index)
                        } else {
                            select_geometry_monitor(event_loop, &window, self.screen_index)
                        };
                        #[cfg(not(windows))]
                        {
                            self.request_programmatic_inner_size(&window, spec.width, spec.height);
                            if spec.x.is_some() || spec.y.is_some() {
                                if let Some(monitor) = monitor.as_ref() {
                                    window.set_outer_position(resolve_geometry_position(
                                        spec, monitor,
                                    ));
                                }
                            }
                        }
                        #[cfg(windows)]
                        apply_geometry_to_window(&window, spec, monitor.as_ref());
                        self.reference_area_px =
                            f64::from(spec.width.max(1)) * f64::from(spec.height.max(1));
                    }
                }
                None => {
                    let spec = GeometrySpec {
                        width: 640,
                        height: 360,
                        x: None,
                        y: None,
                    };
                    let monitor = if self.initial_placement_done {
                        select_current_monitor(event_loop, &window, self.screen_index)
                    } else {
                        select_geometry_monitor(event_loop, &window, self.screen_index)
                    };
                    #[cfg(not(windows))]
                    self.request_programmatic_inner_size(&window, spec.width, spec.height);
                    #[cfg(windows)]
                    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
                    if let Some(monitor) = monitor.as_ref() {
                        window.set_outer_position(resolve_geometry_position(spec, monitor));
                    }
                    self.reference_area_px = f64::from(spec.width) * f64::from(spec.height);
                }
            }
            self.applied_geometry_revision = Some(geometry_revision);
            applied_new_geometry = true;
        }
        // フルスクリーン解除時は pre_fullscreen_pos と (reference_area_px, current_dar) へ復帰させる。
        if exiting_fullscreen && !desired.maximized && !applied_new_geometry {
            let dar = self.current_dar();
            let restore_pos = self.pre_fullscreen_pos;
            self.apply_dar_size_for_current_area(&window, dar, restore_pos);
        }
        #[cfg(windows)]
        if should_reapply_topmost_on_fullscreen_exit(desired.ontop, exiting_fullscreen) {
            if let Some(hwnd) = win32_hwnd(&window) {
                win32_reapply_topmost(hwnd);
            }
        }
        let visual_state_changed =
            previous.ontop != desired.ontop || previous.fullscreen != desired.fullscreen;
        self.applied_window_state = Some(desired.clone());
        self.sync_actual_window_mode(&window, desired, control_revision);
        if mode_command_changed || applied_new_geometry {
            self.sync_hover_after_window_geometry_change(&window, mode_command_changed);
        }
        if visual_state_changed && self.overlay_visible {
            self.request_overlay_repaint_if_changed();
        }
    }

    /// IPC からの mode 変更が残っていないときだけ、OS/ユーザー操作による実状態を
    /// `WindowControlState` と observer 通知へ反映する。mode 変更直後は winit/OS の
    /// 反映遅延をユーザ操作と誤認しないよう、実状態が desired と一致するまで待つ。
    fn sync_actual_window_mode(
        &mut self,
        window: &Window,
        desired: WindowControlState,
        control_revision: u64,
    ) {
        let actual_fullscreen = window.fullscreen().is_some();
        let actual_maximized = window.is_maximized();
        if actual_fullscreen == desired.fullscreen && actual_maximized == desired.maximized {
            self.pending_mode_change = None;
            return;
        }
        let mode_change_pending = self
            .pending_mode_change
            .is_some_and(|started| started.elapsed() < Duration::from_millis(500));
        if mode_change_pending {
            return;
        }
        self.pending_mode_change = None;
        if !self.link.sync_window_mode_if_revision(
            actual_fullscreen,
            actual_maximized,
            control_revision,
        ) {
            return;
        }
        let mut os_exited_fullscreen_with_ontop = false;
        if let Some(applied) = self.applied_window_state.as_mut() {
            os_exited_fullscreen_with_ontop = should_reapply_topmost_on_fullscreen_exit(
                applied.ontop,
                applied.fullscreen && !actual_fullscreen,
            );
            applied.fullscreen = actual_fullscreen;
            applied.maximized = actual_maximized;
        }
        if os_exited_fullscreen_with_ontop {
            window.set_window_level(WindowLevel::AlwaysOnTop);
            #[cfg(windows)]
            if let Some(hwnd) = win32_hwnd(window) {
                win32_reapply_topmost(hwnd);
            }
        }
    }

    #[cfg(windows)]
    fn reconfigure_surface(&mut self) {
        self.current_frame_presented = false;
        let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
        else {
            return;
        };
        let width = surface.width();
        let height = surface.height();
        let format = surface.format();
        let color_space = surface.color_space();
        if let Err(error) = surface.reconfigure(renderer, width, height, format, color_space) {
            tracing::warn!(%error, "D3D11 surface の再構成に失敗");
        }
    }

    #[cfg(not(windows))]
    fn reconfigure_surface(&mut self) {
        self.current_frame_presented = false;
        let (Some(surface), Some(config), Some(renderer)) = (
            self.surface.as_ref(),
            self.surface_config.as_ref(),
            self.renderer.as_ref(),
        ) else {
            return;
        };
        surface.configure(renderer.device(), config);
    }

    fn handle_clear_result(&mut self, result: SurfaceDrawResult) {
        match result {
            SurfaceDrawResult::Presented => self.surface_cleared = true,
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => {
                self.surface_cleared = false;
                self.reconfigure_surface();
            }
            SurfaceDrawResult::Skipped => self.surface_cleared = false,
            SurfaceDrawResult::Failed(error) => {
                self.surface_cleared = false;
                tracing::warn!(%error, "surface の黒画面クリアに失敗");
            }
        }
    }

    fn clear_surface_once(&mut self) {
        let visual_key = self
            .surface_dimensions()
            .and_then(|(w, h)| self.build_title_bar_visual_key(w, h));
        let rendered_key = visual_key.clone();
        let overlay = visual_key
            .and_then(|key| self.overlay_cache.ensure_rendered(key))
            .map(|r| OverlayQuad {
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let result = {
            #[cfg(windows)]
            {
                let (Some(renderer), Some(surface)) =
                    (self.renderer.as_ref(), self.surface.as_ref())
                else {
                    return;
                };
                renderer.clear_surface_with_overlay(surface, overlay)
            }
            #[cfg(not(windows))]
            {
                let (Some(renderer), Some(surface), Some(config)) = (
                    self.renderer.as_ref(),
                    self.surface.as_ref(),
                    self.surface_config.as_ref(),
                ) else {
                    return;
                };
                let output_kind = surface_output_kind(
                    wgpu_format_to_render_target_format(config.format)
                        .unwrap_or(RenderTargetFormat::Bgra8Unorm),
                    wgpu_color_space_to_kind(config.color_space),
                );
                renderer.clear_surface_with_overlay(surface, config, overlay, output_kind)
            }
        };
        if matches!(result, SurfaceDrawResult::Presented) {
            self.last_drawn_overlay_visible = rendered_key.is_some();
            self.last_drawn_visual_key = rendered_key;
        }
        self.handle_clear_result(result);
    }

    #[cfg(windows)]
    fn configure_color_output(
        &mut self,
        metadata: crate::hdr::VideoColorMetadata,
    ) -> Option<HdrSurfaceOutput> {
        let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
        else {
            return None;
        };
        let width = surface.width();
        let height = surface.height();
        if metadata.is_hdr() {
            while let Some(selection) =
                select_hdr_surface(surface.capabilities(), metadata.transfer)
            {
                if surface.format() == selection.format
                    && surface.color_space() == selection.color_space
                {
                    return Some(selection.output);
                }
                match surface.reconfigure(
                    renderer,
                    width,
                    height,
                    selection.format,
                    selection.color_space,
                ) {
                    Ok(()) => {
                        self.current_frame_presented = false;
                        return Some(selection.output);
                    }
                    Err(error) => {
                        // 失敗した候補は reconfigure 内で capabilities から除外済みのため、
                        // 残余の別 HDR 候補（例: Rgba16Float）があれば続けて試行し、なければ SDR へ退避する。
                        tracing::warn!(%error, "HDR surface 切替に失敗したため次候補または SDR 変換へ退避");
                    }
                }
            }
        }
        if surface.format() != RenderTargetFormat::Bgra8Unorm
            || surface.color_space() != SurfaceColorSpaceKind::Srgb
        {
            self.current_frame_presented = false;
            if let Err(error) = surface.reconfigure(
                renderer,
                width,
                height,
                RenderTargetFormat::Bgra8Unorm,
                SurfaceColorSpaceKind::Srgb,
            ) {
                tracing::warn!(%error, "SDR surface 復帰に失敗");
            }
        }
        None
    }

    #[cfg(not(windows))]
    fn configure_color_output(
        &mut self,
        metadata: crate::hdr::VideoColorMetadata,
    ) -> Option<HdrSurfaceOutput> {
        let selection = metadata
            .is_hdr()
            .then(|| {
                self.surface_capabilities.as_ref().and_then(|capabilities| {
                    let info = surface_capabilities_to_info(capabilities);
                    select_hdr_surface(&info, metadata.transfer)
                })
            })
            .flatten();
        let (Some(surface), Some(renderer), Some(config)) = (
            self.surface.as_ref(),
            self.renderer.as_ref(),
            self.surface_config.as_mut(),
        ) else {
            return None;
        };
        if let Some(selection) = selection {
            let wgpu_format = render_target_format_to_wgpu(selection.format);
            let wgpu_color_space = surface_color_space_to_wgpu(selection.color_space);
            if config.format != wgpu_format || config.color_space != wgpu_color_space {
                config.format = wgpu_format;
                config.color_space = wgpu_color_space;
                surface.configure(renderer.device(), config);
                self.current_frame_presented = false;
            }
            return Some(selection.output);
        }
        if let Some(sdr_format) = self.sdr_surface_format {
            if config.format != sdr_format || config.color_space != wgpu::SurfaceColorSpace::Auto {
                config.format = sdr_format;
                config.color_space = wgpu::SurfaceColorSpace::Auto;
                surface.configure(renderer.device(), config);
                self.current_frame_presented = false;
            }
        }
        None
    }

    fn sync_current_frame_generation(&mut self, generation: u64) -> bool {
        if self.current_generation != Some(generation) {
            self.current_generation = Some(generation);
            self.current_frame_presented = false;
            if self.current_frame.take().is_some() {
                self.surface_cleared = false;
            }
            return true;
        }
        false
    }

    fn is_window_hidden(&self) -> bool {
        self.window.as_ref().is_some_and(|window| {
            window.is_minimized() == Some(true)
                || window.inner_size().width == 0
                || window.inner_size().height == 0
        })
    }

    fn is_surface_ready(&self) -> bool {
        #[cfg(windows)]
        {
            self.renderer.is_some() && self.surface.is_some()
        }
        #[cfg(not(windows))]
        {
            self.renderer.is_some() && self.surface.is_some() && self.surface_config.is_some()
        }
    }

    fn is_sdr_surface_srgb(&self) -> bool {
        #[cfg(windows)]
        {
            self.surface.as_ref().is_some_and(|surface| {
                matches!(
                    surface.format(),
                    RenderTargetFormat::Bgra8UnormSrgb | RenderTargetFormat::Rgba8UnormSrgb
                )
            })
        }
        #[cfg(not(windows))]
        {
            self.surface_config
                .as_ref()
                .is_some_and(|config| config.format.is_srgb())
        }
    }

    fn present_frame(
        &mut self,
        frame: &crate::model::Yuv420Frame,
        options: &RenderColorOptions,
    ) -> SurfaceDrawResult {
        let visual_key = self
            .surface_dimensions()
            .and_then(|(w, h)| self.build_title_bar_visual_key(w, h));
        let rendered_key = visual_key.clone();
        let overlay = visual_key
            .and_then(|key| self.overlay_cache.ensure_rendered(key))
            .map(|r| OverlayQuad {
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let result = {
            #[cfg(windows)]
            {
                let (Some(renderer), Some(surface)) =
                    (self.renderer.as_ref(), self.surface.as_ref())
                else {
                    return SurfaceDrawResult::Skipped;
                };
                renderer
                    .render_to_surface_with_options_and_overlay(surface, frame, options, overlay)
            }
            #[cfg(not(windows))]
            {
                let (Some(renderer), Some(surface), Some(config)) = (
                    self.renderer.as_ref(),
                    self.surface.as_ref(),
                    self.surface_config.as_ref(),
                ) else {
                    return SurfaceDrawResult::Skipped;
                };
                renderer.render_to_surface_with_options_and_overlay(
                    frame, surface, config, options, overlay,
                )
            }
        };
        if matches!(result, SurfaceDrawResult::Presented) {
            self.last_drawn_overlay_visible = rendered_key.is_some();
            self.last_drawn_visual_key = rendered_key;
        }
        result
    }

    fn resize_surface(&mut self, width: u32, height: u32) {
        self.current_frame_presented = false;
        self.surface_cleared = false;
        #[cfg(windows)]
        {
            if let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
            {
                if let Err(error) = surface.resize(renderer, width, height) {
                    tracing::warn!(%error, "D3D11 surface リサイズに失敗");
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let (Some(config), Some(surface), Some(renderer)) = (
                self.surface_config.as_mut(),
                self.surface.as_ref(),
                self.renderer.as_ref(),
            ) {
                config.width = width;
                config.height = height;
                surface.configure(renderer.device(), config);
            }
        }
    }

    fn redraw(&mut self) {
        if self.link.is_shutdown() || !self.is_surface_ready() {
            return;
        }
        self.sync_window_title();
        let scheduled_only = self.scheduled_frame_redraw && !self.force_repaint;
        self.scheduled_frame_redraw = false;
        self.force_repaint = false;
        let mut resized = false;
        if let Some((width, height)) = self.pending_resize.take() {
            self.resize_surface(width, height);
            resized = true;
        }
        let (video, audio, generation) = self.link.playback();
        let Some(video) = video else {
            let had_frame =
                self.current_frame.take().is_some() || self.current_generation.take().is_some();
            self.current_frame_presented = false;
            if had_frame {
                self.surface_cleared = false;
            }
            if !self.surface_cleared {
                self.clear_surface_once();
            }
            return;
        };
        let generation_changed = self.sync_current_frame_generation(generation);
        if let Some(error) = video.error() {
            tracing::warn!(%error, "映像 decode スレッドでエラー");
        }
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.pacing_position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        let mut has_new_frame = false;
        if let Some(frame) = video.take_due_frame(master_seconds) {
            self.current_frame = Some(frame);
            self.current_frame_presented = false;
            has_new_frame = true;
        }
        if should_skip_redundant_present(
            scheduled_only && !resized && !generation_changed,
            has_new_frame,
            self.current_frame_presented,
            self.surface_cleared,
        ) {
            return;
        }
        let Some(frame) = self.current_frame.clone() else {
            if !self.surface_cleared {
                self.clear_surface_once();
            }
            return;
        };
        // 動画切替による DAR 変化時は reference_area_px を不変のまま新寸法へ追従させる。
        let frame_dar = sanitize_dar(frame.frame.display_aspect_ratio());
        let dar_changed = self
            .last_video_dar
            .is_none_or(|prev| (prev - frame_dar).abs() > 0.005);
        if dar_changed {
            self.last_video_dar = Some(frame_dar);
            let state = self.link.window_control_state();
            if !state.fullscreen && !state.maximized && !self.is_dragging() {
                if let Some(window) = self.window.clone() {
                    let inner = window.inner_size();
                    let current_aspect = if inner.height > 0 {
                        f64::from(inner.width) / f64::from(inner.height)
                    } else {
                        frame_dar
                    };
                    if (current_aspect - frame_dar).abs() > 0.01 {
                        self.apply_dar_size_for_current_area(&window, frame_dar, None);
                    }
                }
            }
        }
        let metadata = video.color_metadata();
        let surface_output = self.configure_color_output(metadata);
        let (tone_mapping, hdr_compute_peak) = self.link.hdr_options();
        let measured_peak_nits = {
            #[cfg(windows)]
            if hdr_compute_peak && frame.frame.is_gpu_zero_copy() {
                if let Some(cached) = frame.measured_peak_nits() {
                    Some(cached)
                } else if self.link.playback_paused() {
                    // 一時停止中（シーク直後を含む）は ControlFlow::Wait へ入るため
                    // 非同期計測の回収用再描画が発火しない。静止フレーム 1 枚だけ同期計測して即キャッシュする。
                    let measured = self
                        .renderer
                        .as_ref()
                        .and_then(|r| r.measure_gpu_peak_nits(&frame.frame, &metadata));
                    if let Some(exact) = measured {
                        frame.set_measured_peak_nits(Some(exact));
                    }
                    measured
                } else {
                    let timeline_generation = (
                        generation,
                        video.decode_generation(),
                        frame.transfer_epoch(),
                    );
                    let measured = self.renderer.as_ref().map(|r| {
                        r.measure_gpu_peak_nits_async(
                            &frame.frame,
                            &metadata,
                            frame.frame_id(),
                            timeline_generation,
                        )
                    });
                    // 対象フレーム自身の計測結果だけが確定したときにフレームキャッシュへ保存する。
                    // 連続再生時の 1 フレーム遅延近似値（display_peak_nits）は今回描画と
                    // 世代・伝達特性エポック紐付けの IPC フォールバックのみに使い、一時停止中や
                    // シーク・伝達特性切替直後に別シーンのピーク値が残留するのを防ぐ。
                    if let Some(exact) = measured.and_then(|m| m.exact_for_frame) {
                        frame.set_measured_peak_nits(Some(exact));
                    }
                    let display_peak = measured.and_then(|m| m.display_peak_nits);
                    if let Some(nits) = display_peak {
                        video.record_gpu_async_peak_nits(
                            timeline_generation.1,
                            timeline_generation.2,
                            nits,
                        );
                    }
                    display_peak
                }
            } else {
                video.ensure_measured_peak_nits(&frame)
            }
            #[cfg(not(windows))]
            {
                video.ensure_measured_peak_nits(&frame)
            }
        };
        let options = RenderColorOptions {
            metadata,
            tone_mapping,
            hdr_compute_peak,
            measured_peak_nits,
            surface_output,
            sdr_output_is_srgb: self.is_sdr_surface_srgb(),
        };
        match self.present_frame(&frame.frame, &options) {
            SurfaceDrawResult::Presented => {
                self.surface_cleared = false;
                self.current_frame_presented = true;
            }
            SurfaceDrawResult::Skipped => {
                self.current_frame_presented = false;
            }
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => {
                self.current_frame_presented = false;
                self.reconfigure_surface();
                self.force_repaint = true;
            }
            SurfaceDrawResult::Failed(error) => {
                self.current_frame_presented = false;
                tracing::warn!(%error, "surface への映像描画に失敗");
            }
        }
    }
}

/// フルスクリーン解除時に `ontop` が有効なままなら `window.set_window_level` の再適用対象とする。
fn should_apply_window_level(
    previous_ontop: bool,
    desired_ontop: bool,
    exiting_fullscreen: bool,
) -> bool {
    previous_ontop != desired_ontop || (exiting_fullscreen && desired_ontop)
}

#[cfg(any(not(windows), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonWindowsResizeAction {
    /// プログラム側リサイズに対する期待 `Resized` を消費完了（`reference_area_px` 不変、`last_inner_size` 更新）。
    ConsumeProgrammatic,
    /// 全画面・最大化・モード遷移中の `Resized` を無視（`pending_dar_correction`・`last_inner_size`・`reference_area_px` すべて不変）。
    IgnoreModeTransition,
    /// 映像 DAR 未確定（未ロード）時の `Resized` をそのまま受理（`reference_area_px` 不変、`last_inner_size` 更新）。
    RecordWithoutDarCorrection,
    /// ユーザー手動リサイズとして DAR 補正と `reference_area_px` 更新を行う。
    ApplyUserResize,
}

#[cfg(any(not(windows), test))]
fn decide_non_windows_resize_action(
    pending_programmatic: Option<(u32, u32)>,
    new_size: (u32, u32),
    in_fullscreen_or_maximized: bool,
    mode_change_pending: bool,
    has_known_video_dar: bool,
) -> NonWindowsResizeAction {
    let matched_pending = pending_programmatic
        .is_some_and(|exp| exp.0.abs_diff(new_size.0) <= 2 && exp.1.abs_diff(new_size.1) <= 2);
    if matched_pending {
        return NonWindowsResizeAction::ConsumeProgrammatic;
    }
    if in_fullscreen_or_maximized || mode_change_pending {
        return NonWindowsResizeAction::IgnoreModeTransition;
    }
    if !has_known_video_dar {
        return NonWindowsResizeAction::RecordWithoutDarCorrection;
    }
    NonWindowsResizeAction::ApplyUserResize
}

#[cfg(any(not(windows), test))]
fn should_clear_hover_after_geometry_change(
    mode_changed: bool,
    last_cursor_logical: Option<(f64, f64)>,
    win_size_logical: (f64, f64),
    button_pressed: bool,
) -> bool {
    if button_pressed {
        return false;
    }
    if mode_changed {
        return true;
    }
    match last_cursor_logical {
        Some(pos) => !is_pos_in_window(pos, win_size_logical) || pos.1 > TITLE_BAR_HEIGHT_LOGICAL,
        None => true,
    }
}

/// フルスクリーン解除後に最前面（Windows は `HWND_TOPMOST` 直接再適用）を再適用すべきか判定する。
/// `winit 0.30` の Windows 実装は内部 `WindowFlags` 差分が空だと `SetWindowPos` を省略するため、
/// `ontop` が既に有効なフルスクリーン解除では Win32 API での直接再適用が必要になる。
fn should_reapply_topmost_on_fullscreen_exit(
    desired_ontop: bool,
    exiting_fullscreen: bool,
) -> bool {
    exiting_fullscreen && desired_ontop
}

/// 予定起床由来の再描画で新規フレームが未到達かつ現行フレームが既にサーフェスへ提示済みの場合、
/// 同一フレームの重複 `Present`（1 VBlank 占有による次フレーム遅延）を抑止すべきか判定する。
fn should_skip_redundant_present(
    scheduled_only: bool,
    has_new_frame: bool,
    current_frame_presented: bool,
    surface_cleared: bool,
) -> bool {
    scheduled_only && !has_new_frame && current_frame_presented && !surface_cleared
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowUserEvent {
    Wake,
    FrameArrived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowWakeSchedule {
    Wait,
    WakeAt(Instant),
}

fn window_wake_schedule(
    now: Instant,
    playing: bool,
    step_pending: bool,
    next_pts_seconds: Option<f64>,
    master_seconds: f64,
    speed: f64,
    frame_interval: f64,
) -> WindowWakeSchedule {
    if step_pending {
        return WindowWakeSchedule::WakeAt(now);
    }
    if !playing {
        return WindowWakeSchedule::Wait;
    }
    let Some(pts_seconds) = next_pts_seconds else {
        return WindowWakeSchedule::Wait;
    };
    let tolerance = due_frame_tolerance(frame_interval);
    if pts_seconds <= master_seconds + tolerance {
        return WindowWakeSchedule::WakeAt(now);
    }
    let delay = ((pts_seconds - tolerance - master_seconds) / speed.max(0.01)).max(0.001);
    WindowWakeSchedule::WakeAt(now + Duration::from_secs_f64(delay))
}

impl ApplicationHandler<WindowUserEvent> for PlayerWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.initialize(event_loop) {
            tracing::warn!(%error, "映像ウィンドウの初期化に失敗");
            self.link.set_renderer_unavailable();
            self.init_error = Some(error.to_string());
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WindowUserEvent) {
        match event {
            WindowUserEvent::Wake => {
                self.force_repaint = true;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowUserEvent::FrameArrived => {
                // 再生中は即時 request_redraw せず about_to_wait 側の起床スケジュールへ委ね、
                // 期限未到達フレームに対する旧フレームの重複 Present を防ぐ。
                // 一時停止中または新世代の第 1 フレーム未提示状態（current_frame.is_none）かつ
                // 可視状態のときのみシーク後・初期フレーム到着を即時反映させる。
                if (self.link.playback_paused() || self.current_frame.is_none())
                    && !self.is_window_hidden()
                {
                    self.scheduled_frame_redraw = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != window_id)
        {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.end_active_drag(false);
                self.release_button_capture();
                self.link.request_shutdown();
                event_loop.exit();
            }
            WindowEvent::Destroyed => {
                self.end_active_drag(false);
                self.release_button_capture();
            }
            WindowEvent::Focused(false) => {
                self.end_active_drag(false);
                self.release_button_capture();
                self.pressed_button = None;
                self.hovered_button = None;
                self.right_click_tracker.cancel();
                self.overlay_visible = false;
                self.request_overlay_repaint_if_changed();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let next_scale = sanitize_scale(scale_factor);
                let prev_scale = sanitize_scale(self.last_scale_factor);
                if (next_scale - prev_scale).abs() > 1e-6 {
                    let ratio = next_scale / prev_scale;
                    self.reference_area_px *= ratio * ratio;
                    self.last_scale_factor = next_scale;
                    self.request_overlay_repaint_if_changed();
                }
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    #[cfg(not(windows))]
                    {
                        let state = self.link.window_control_state();
                        let actual_fs_or_max = self
                            .window
                            .as_ref()
                            .is_some_and(|w| w.fullscreen().is_some() || w.is_maximized());
                        let mode_change_pending = self
                            .pending_mode_change
                            .is_some_and(|started| started.elapsed() < Duration::from_millis(500));
                        let has_known_video_dar =
                            self.current_frame.is_some() || self.last_video_dar.is_some();
                        match decide_non_windows_resize_action(
                            self.pending_dar_correction,
                            (size.width, size.height),
                            state.fullscreen || state.maximized || actual_fs_or_max,
                            mode_change_pending,
                            has_known_video_dar,
                        ) {
                            NonWindowsResizeAction::ConsumeProgrammatic => {
                                self.pending_dar_correction = None;
                                self.last_inner_size = Some((size.width, size.height));
                            }
                            NonWindowsResizeAction::IgnoreModeTransition => {
                                // 全画面・最大化・モード遷移中は pending_dar_correction /
                                // last_inner_size / reference_area_px を汚染しない。
                            }
                            NonWindowsResizeAction::RecordWithoutDarCorrection => {
                                self.pending_dar_correction = None;
                                self.last_inner_size = Some((size.width, size.height));
                            }
                            NonWindowsResizeAction::ApplyUserResize => {
                                self.pending_dar_correction = None;
                                let prev_size = self.last_inner_size;
                                self.last_inner_size = Some((size.width, size.height));
                                let dar = self.current_dar();
                                if let Some(window) = self.window.clone() {
                                    let scale = sanitize_scale(window.scale_factor());
                                    let work_area = self.current_work_area(&window);
                                    if let Some((cw, ch)) = compute_non_windows_dar_corrected_size(
                                        prev_size,
                                        (size.width, size.height),
                                        dar,
                                        scale,
                                        work_area,
                                    ) {
                                        self.request_programmatic_inner_size(&window, cw, ch);
                                        self.reference_area_px = f64::from(cw) * f64::from(ch);
                                    } else {
                                        self.reference_area_px =
                                            f64::from(size.width) * f64::from(size.height);
                                    }
                                }
                            }
                        }
                    }
                    // 高ポーリングレートでの連続ドラッグリサイズを 1 フレーム 1 回へコアレスする。
                    self.pending_resize = Some((size.width, size.height));
                    self.force_repaint = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::Moved(_) => {
                #[cfg(windows)]
                if let (Some(surface), Some(renderer)) =
                    (self.surface.as_mut(), self.renderer.as_ref())
                {
                    surface.refresh_capabilities(renderer);
                    self.force_repaint = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                #[cfg(windows)]
                if let Some(drag) = self.active_drag.as_ref() {
                    if let Some(cursor_px) = win32_cursor_pos() {
                        match *drag {
                            ActiveWindowDrag::Move { hwnd, grab_ratio } => {
                                if let Some(cur_rect) = win32_window_rect(hwnd) {
                                    let (new_x, new_y) = compute_proportional_move_position(
                                        cursor_px,
                                        grab_ratio,
                                        (cur_rect.width, cur_rect.height),
                                    );
                                    win32_set_window_pos_move(hwnd, new_x, new_y);
                                }
                            }
                            ActiveWindowDrag::Resize {
                                hwnd,
                                edge,
                                start_outer,
                                frame_extra,
                                start_cursor,
                                dar,
                                scale_factor,
                                work_area,
                            } => {
                                let next_rect = compute_dar_resize_rect(
                                    edge,
                                    start_outer,
                                    frame_extra,
                                    start_cursor,
                                    cursor_px,
                                    dar,
                                    scale_factor,
                                    work_area,
                                );
                                win32_set_window_pos_rect(hwnd, next_rect);
                            }
                        }
                    }
                    return;
                }

                let Some(window) = self.window.as_ref() else {
                    return;
                };
                let scale = sanitize_scale(window.scale_factor());
                let inner = window.inner_size();
                let win_size_logical = (
                    f64::from(inner.width) / scale,
                    f64::from(inner.height) / scale,
                );
                let pos_logical = (position.x / scale, position.y / scale);
                self.right_click_tracker.on_move(pos_logical);
                let in_window = is_pos_in_window(pos_logical, win_size_logical);
                self.last_cursor_logical = in_window.then_some(pos_logical);
                let state = self.link.window_control_state();
                let in_title_bar = in_window && pos_logical.1 <= TITLE_BAR_HEIGHT_LOGICAL;
                let want_visible = in_title_bar || self.pressed_button.is_some();
                let hit = if in_window {
                    hit_test_window(
                        pos_logical,
                        win_size_logical,
                        want_visible,
                        state.fullscreen,
                        state.maximized,
                    )
                } else {
                    HitZone::VideoCanvas
                };
                window.set_cursor(if in_window {
                    cursor_icon_for_hit(hit)
                } else {
                    CursorIcon::Default
                });
                self.overlay_visible = want_visible;
                self.hovered_button = match hit {
                    HitZone::TitleBarButton(button) if in_window => Some(button),
                    _ => None,
                };
                self.request_overlay_repaint_if_changed();
            }
            WindowEvent::CursorLeft { .. } => {
                if self.is_dragging() {
                    return;
                }
                self.last_cursor_logical = None;
                self.right_click_tracker.cancel();
                self.hovered_button = None;
                if self.pressed_button.is_none() {
                    self.overlay_visible = false;
                }
                self.request_overlay_repaint_if_changed();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(window) = self.window.clone() else {
                    return;
                };
                let scale = sanitize_scale(window.scale_factor());
                let inner = window.inner_size();
                let win_size_logical = (
                    f64::from(inner.width) / scale,
                    f64::from(inner.height) / scale,
                );
                let ctrl = self.link.window_control_state();
                let in_window_pos = self
                    .last_cursor_logical
                    .filter(|&pos| is_pos_in_window(pos, win_size_logical));
                let hit = in_window_pos.map(|pos| {
                    hit_test_window(
                        pos,
                        win_size_logical,
                        self.overlay_visible,
                        ctrl.fullscreen,
                        ctrl.maximized,
                    )
                });

                match (button, state) {
                    (MouseButton::Left, ElementState::Pressed) => {
                        self.right_click_tracker.cancel();
                        let Some(hit) = hit else {
                            return;
                        };
                        match hit {
                            HitZone::TitleBarButton(btn) => {
                                self.pressed_button = Some(btn);
                                self.hovered_button = Some(btn);
                                #[cfg(windows)]
                                if let Some(hwnd) = win32_hwnd(&window) {
                                    win32_set_capture(hwnd);
                                    self.button_capture_active = true;
                                }
                                self.request_overlay_repaint_if_changed();
                            }
                            HitZone::Resize(edge) => {
                                self.pressed_button = None;
                                self.release_button_capture();
                                if !ctrl.fullscreen && !ctrl.maximized {
                                    #[cfg(windows)]
                                    if let (Some(hwnd), Some(start_cursor)) =
                                        (win32_hwnd(&window), win32_cursor_pos())
                                    {
                                        if let Some(start_outer) = win32_window_rect(hwnd) {
                                            let frame_extra = win32_frame_extra(hwnd, start_outer);
                                            let work_area =
                                                win32_work_area(hwnd).unwrap_or(PixelRect {
                                                    x: 0,
                                                    y: 0,
                                                    width: 1920,
                                                    height: 1080,
                                                });
                                            let dar = self.current_dar();
                                            win32_set_capture(hwnd);
                                            self.active_drag = Some(ActiveWindowDrag::Resize {
                                                hwnd,
                                                edge,
                                                start_outer,
                                                frame_extra,
                                                start_cursor,
                                                dar,
                                                scale_factor: scale,
                                                work_area,
                                            });
                                        }
                                    }
                                    #[cfg(not(windows))]
                                    {
                                        let _ =
                                            window.drag_resize_window(resize_edge_to_winit(edge));
                                    }
                                }
                            }
                            HitZone::TitleBarDrag | HitZone::VideoCanvas => {
                                self.pressed_button = None;
                                self.release_button_capture();
                                if !ctrl.fullscreen && !ctrl.maximized {
                                    #[cfg(windows)]
                                    if let (Some(hwnd), Some(start_cursor)) =
                                        (win32_hwnd(&window), win32_cursor_pos())
                                    {
                                        if let Some(rect) = win32_window_rect(hwnd) {
                                            let rx = (f64::from(start_cursor.0 - rect.x)
                                                / f64::from(rect.width.max(1)))
                                            .clamp(0.0, 1.0);
                                            let ry = (f64::from(start_cursor.1 - rect.y)
                                                / f64::from(rect.height.max(1)))
                                            .clamp(0.0, 1.0);
                                            win32_set_capture(hwnd);
                                            self.active_drag = Some(ActiveWindowDrag::Move {
                                                hwnd,
                                                grab_ratio: (rx, ry),
                                            });
                                        }
                                    }
                                    #[cfg(not(windows))]
                                    {
                                        let _ = window.drag_window();
                                    }
                                }
                            }
                        }
                    }
                    (MouseButton::Left, ElementState::Released) => {
                        if self.is_dragging() {
                            self.end_active_drag(true);
                            #[cfg(windows)]
                            self.sync_hover_from_win32_cursor(&window);
                        }
                        if let Some(pressed) = self.pressed_button.take() {
                            self.release_button_capture();
                            if hit == Some(HitZone::TitleBarButton(pressed)) {
                                match pressed {
                                    TitleBarButton::Close => {
                                        self.end_active_drag(false);
                                        self.link.request_shutdown();
                                        event_loop.exit();
                                        return;
                                    }
                                    TitleBarButton::Minimize => {
                                        window.set_minimized(true);
                                    }
                                    TitleBarButton::ToggleFullscreen => {
                                        let next = !self.link.window_control_state().fullscreen;
                                        self.link.set_fullscreen_from_ui(next);
                                    }
                                    TitleBarButton::ToggleOntop => {
                                        let next = !self.link.window_control_state().ontop;
                                        self.link.set_ontop_from_ui(next);
                                    }
                                }
                            }
                            self.overlay_visible =
                                in_window_pos.is_some_and(|pos| pos.1 <= TITLE_BAR_HEIGHT_LOGICAL);
                            self.hovered_button = match hit {
                                Some(HitZone::TitleBarButton(b)) if self.overlay_visible => Some(b),
                                _ => None,
                            };
                            self.request_overlay_repaint_if_changed();
                        }
                    }
                    (MouseButton::Right, ElementState::Pressed) => {
                        if let (Some(pos), Some(hit)) = (in_window_pos, hit) {
                            self.right_click_tracker
                                .on_press(hit, pos, self.is_dragging());
                        } else {
                            self.right_click_tracker.cancel();
                        }
                    }
                    (MouseButton::Right, ElementState::Released) => {
                        if let (Some(pos), Some(hit)) = (in_window_pos, hit) {
                            if self
                                .right_click_tracker
                                .on_release(hit, pos, self.is_dragging())
                            {
                                self.link.push_input_event(WindowInputEvent::TogglePause);
                            }
                        } else {
                            self.right_click_tracker.cancel();
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let ticks = mouse_wheel_volume_ticks(delta);
                if ticks != 0.0 {
                    self.link
                        .push_input_event(WindowInputEvent::AdjustVolumeTicks(ticks));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed && !event.repeat {
                    if let Key::Character(text) = event.logical_key.as_ref() {
                        if let Some(input) = unmodified_frame_step_key(text, self.modifiers) {
                            self.link.push_input_event(input);
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.link.is_shutdown() {
            self.timer_resolution.set_playing(false);
            event_loop.exit();
            return;
        }
        self.apply_window_state(event_loop);
        let (video, audio, generation) = self.link.playback();
        let playing = video.is_some() && !self.link.playback_paused();
        let speed = audio
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or_else(|| self.link.playback_speed());
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.pacing_position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        let hidden = self.is_window_hidden();
        let mut step_pending = video.as_ref().is_some_and(|video| video.has_step_frame());
        if hidden && (playing || step_pending) {
            if let Some(video) = video.as_ref() {
                self.sync_current_frame_generation(generation);
                let drained = if playing {
                    video.take_latest_due_frame(master_seconds)
                } else {
                    video.take_due_frame(master_seconds)
                };
                if let Some(frame) = drained {
                    self.current_frame = Some(frame);
                    self.current_frame_presented = false;
                }
                // 非表示ドレインで step_frame を消費済みなら最新の状態へ更新し、
                // 一時停止中コマ送り後に不要な即時起床・request_redraw が残るのを防ぐ。
                step_pending = video.has_step_frame();
            }
        }
        let frame_interval = video
            .as_ref()
            .map(|video| video.params().frame_interval())
            .unwrap_or(1.0 / 30.0);
        let next_pts = video.and_then(|video| video.front_pts_seconds());
        let schedule = window_wake_schedule(
            Instant::now(),
            playing,
            step_pending,
            next_pts,
            master_seconds,
            speed,
            frame_interval,
        );
        // 実際に次フレーム起床が必要な間だけ 1ms タイマーを有効化し、
        // 一時停止・空キュー・--keep-open=no の EOF 待機では即時解除する。
        self.timer_resolution
            .set_playing(matches!(schedule, WindowWakeSchedule::WakeAt(_)));
        match schedule {
            WindowWakeSchedule::Wait => event_loop.set_control_flow(ControlFlow::Wait),
            WindowWakeSchedule::WakeAt(deadline) => {
                let now = Instant::now();
                if deadline <= now {
                    if hidden {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(1),
                        ));
                    } else {
                        self.scheduled_frame_redraw = true;
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }
                        event_loop.set_control_flow(ControlFlow::Wait);
                    }
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
        }
    }
}

impl Drop for PlayerWindowApp {
    fn drop(&mut self) {
        self.end_active_drag(false);
        self.release_button_capture();
    }
}

/// winit ウィンドウを所有し、surface 提示だけをイベントループ側で行う。
/// device/queue は GpuYuvRenderer が保持する。
pub fn run_player_window(
    link: Arc<WindowPlaybackLink>,
    title: String,
    screen_index: Option<usize>,
) -> Result<(), YtbError> {
    let event_loop = EventLoop::<WindowUserEvent>::with_user_event()
        .build()
        .map_err(|error| YtbError::Render(format!("winit event loop を作成できません: {error}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let wake_proxy = event_loop.create_proxy();
    link.set_wake_notify(Some(Arc::new(move || {
        let _ = wake_proxy.send_event(WindowUserEvent::Wake);
    })));
    let frame_proxy = event_loop.create_proxy();
    link.set_frame_wake_notify(Some(Arc::new(move || {
        let _ = frame_proxy.send_event(WindowUserEvent::FrameArrived);
    })));
    let mut app = PlayerWindowApp::new(Arc::clone(&link), title, screen_index);
    let run_result = event_loop.run_app(&mut app);
    link.set_renderer_unavailable();
    link.set_wake_notify(None);
    link.set_frame_wake_notify(None);
    run_result
        .map_err(|error| YtbError::Render(format!("winit event loop を実行できません: {error}")))?;
    if let Some(error) = app.init_error.take() {
        return Err(YtbError::Render(error));
    }
    Ok(())
}

#[cfg(not(windows))]
fn surface_capabilities_to_info(
    capabilities: &wgpu::SurfaceCapabilities,
) -> SurfaceCapabilitiesInfo {
    let format_capabilities = capabilities
        .format_capabilities
        .iter()
        .filter_map(|entry| {
            let format = match entry.format {
                wgpu::TextureFormat::Bgra8Unorm => RenderTargetFormat::Bgra8Unorm,
                wgpu::TextureFormat::Bgra8UnormSrgb => RenderTargetFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Rgba8Unorm => RenderTargetFormat::Rgba8Unorm,
                wgpu::TextureFormat::Rgba8UnormSrgb => RenderTargetFormat::Rgba8UnormSrgb,
                wgpu::TextureFormat::Rgb10a2Unorm => RenderTargetFormat::Rgb10a2Unorm,
                wgpu::TextureFormat::Rgba16Float => RenderTargetFormat::Rgba16Float,
                _ => return None,
            };
            let mut color_spaces = Vec::new();
            if entry.color_spaces.contains(wgpu::SurfaceColorSpaces::SRGB) {
                color_spaces.push(SurfaceColorSpaceKind::Srgb);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::BT2100_PQ)
            {
                color_spaces.push(SurfaceColorSpaceKind::Bt2100Pq);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::BT2100_HLG)
            {
                color_spaces.push(SurfaceColorSpaceKind::Bt2100Hlg);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR)
            {
                color_spaces.push(SurfaceColorSpaceKind::ExtendedSrgbLinear);
            }
            Some(SurfaceFormatCapability {
                format,
                color_spaces,
            })
        })
        .collect();
    SurfaceCapabilitiesInfo {
        format_capabilities,
    }
}

#[cfg(not(windows))]
fn render_target_format_to_wgpu(format: RenderTargetFormat) -> wgpu::TextureFormat {
    match format {
        RenderTargetFormat::Bgra8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        RenderTargetFormat::Bgra8UnormSrgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        RenderTargetFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        RenderTargetFormat::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderTargetFormat::Rgb10a2Unorm => wgpu::TextureFormat::Rgb10a2Unorm,
        RenderTargetFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
    }
}

#[cfg(not(windows))]
fn surface_color_space_to_wgpu(color_space: SurfaceColorSpaceKind) -> wgpu::SurfaceColorSpace {
    match color_space {
        SurfaceColorSpaceKind::Srgb => wgpu::SurfaceColorSpace::Srgb,
        SurfaceColorSpaceKind::Bt2100Pq => wgpu::SurfaceColorSpace::Bt2100Pq,
        SurfaceColorSpaceKind::Bt2100Hlg => wgpu::SurfaceColorSpace::Bt2100Hlg,
        SurfaceColorSpaceKind::ExtendedSrgbLinear => wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
    }
}

#[cfg(not(windows))]
fn wgpu_format_to_render_target_format(format: wgpu::TextureFormat) -> Option<RenderTargetFormat> {
    match format {
        wgpu::TextureFormat::Bgra8Unorm => Some(RenderTargetFormat::Bgra8Unorm),
        wgpu::TextureFormat::Bgra8UnormSrgb => Some(RenderTargetFormat::Bgra8UnormSrgb),
        wgpu::TextureFormat::Rgba8Unorm => Some(RenderTargetFormat::Rgba8Unorm),
        wgpu::TextureFormat::Rgba8UnormSrgb => Some(RenderTargetFormat::Rgba8UnormSrgb),
        wgpu::TextureFormat::Rgb10a2Unorm => Some(RenderTargetFormat::Rgb10a2Unorm),
        wgpu::TextureFormat::Rgba16Float => Some(RenderTargetFormat::Rgba16Float),
        _ => None,
    }
}

#[cfg(not(windows))]
fn wgpu_color_space_to_kind(color_space: wgpu::SurfaceColorSpace) -> SurfaceColorSpaceKind {
    match color_space {
        wgpu::SurfaceColorSpace::Bt2100Pq => SurfaceColorSpaceKind::Bt2100Pq,
        wgpu::SurfaceColorSpace::Bt2100Hlg => SurfaceColorSpaceKind::Bt2100Hlg,
        wgpu::SurfaceColorSpace::ExtendedSrgbLinear => SurfaceColorSpaceKind::ExtendedSrgbLinear,
        _ => SurfaceColorSpaceKind::Srgb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p6_geo_001_mpv_geometry_text_is_parsed() {
        assert_eq!(parse_geometry(""), Ok(None));
        assert_eq!(
            parse_geometry("480x270"),
            Ok(Some(GeometrySpec {
                width: 480,
                height: 270,
                x: None,
                y: None,
            }))
        );
        assert_eq!(
            parse_geometry("480x270-40+30"),
            Ok(Some(GeometrySpec {
                width: 480,
                height: 270,
                x: Some(-40),
                y: Some(30),
            }))
        );
        assert!(parse_geometry("0x270").is_err());
        assert!(parse_geometry("480x270+10").is_err());
        assert!(parse_geometry("garbage").is_err());
    }

    #[test]
    fn p6_win_005_window_id_initialization_is_queued_for_observers() {
        let link = WindowPlaybackLink::new();
        link.set_window_id(42);
        assert_eq!(
            link.drain_window_notifications(),
            vec![("window-id", WindowPropertyValue::U64(42))]
        );
        assert!(link.drain_window_notifications().is_empty());
    }

    #[test]
    fn p6_win_007_ipc_update_discards_pending_os_mode_notification() {
        let link = WindowPlaybackLink::new();
        let revision = link.window_control_revision();
        assert!(link.sync_window_mode_if_revision(false, true, revision));
        link.set_maximized(false);
        assert!(
            link.drain_window_notifications().is_empty(),
            "IPC 更新時に古い OS 通知が残っていないこと"
        );
    }

    #[test]
    fn p6_win_008_stale_revision_does_not_overwrite_ipc_mode_update() {
        let link = WindowPlaybackLink::new();
        let stale_revision = link.window_control_revision();
        link.set_maximized(true);
        assert!(!link.sync_window_mode_if_revision(false, false, stale_revision));
        assert!(link.window_control_state().maximized);
    }

    #[test]
    fn p2_sync_002_video_only_fallback_clock_pauses_and_resumes() {
        let link = Arc::new(WindowPlaybackLink::new());
        link.set_playback(None, None, 0.2, 1.0, 1);
        std::thread::sleep(Duration::from_millis(10));
        link.set_paused(true);
        let paused = link.fallback_seconds();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(link.fallback_seconds(), paused);
        link.set_paused(false);
        std::thread::sleep(Duration::from_millis(5));
        let resumed = link.fallback_seconds();
        assert!(resumed >= paused, "paused={paused}, resumed={resumed}");
        assert!(resumed < paused + 0.2, "paused={paused}, resumed={resumed}");
    }
    #[test]
    fn p9c_input_003_volume_events_coalesce_and_input_queue_is_bounded() {
        let link = WindowPlaybackLink::new();
        link.push_input_event(WindowInputEvent::AdjustVolumeTicks(0.5));
        link.push_input_event(WindowInputEvent::SilentFrameStep);
        link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.5));
        let events = link.drain_input_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], WindowInputEvent::AdjustVolumeTicks(2.0));
        assert_eq!(events[1], WindowInputEvent::SilentFrameStep);

        for _ in 0..(WINDOW_INPUT_QUEUE_CAPACITY + 20) {
            link.push_input_event(WindowInputEvent::SilentFrameBackStep);
        }
        assert_eq!(link.drain_input_events().len(), WINDOW_INPUT_QUEUE_CAPACITY);
    }

    #[test]
    fn p9c_input_000_mouse_wheel_and_unmodified_keys_map_to_window_events() {
        assert_eq!(
            mouse_wheel_volume_ticks(MouseScrollDelta::LineDelta(0.0, 2.0)),
            2.0
        );
        assert_eq!(
            mouse_wheel_volume_ticks(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                0.0, 60.0
            ))),
            2.0
        );
        assert_eq!(
            unmodified_frame_step_key(",", ModifiersState::empty()),
            Some(WindowInputEvent::SilentFrameBackStep)
        );
        assert_eq!(
            unmodified_frame_step_key(".", ModifiersState::empty()),
            Some(WindowInputEvent::SilentFrameStep)
        );
        assert_eq!(unmodified_frame_step_key(",", ModifiersState::SHIFT), None);
        assert_eq!(
            unmodified_frame_step_key("x", ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn p9d_window_001_paused_or_empty_queue_waits_without_timer_wakeup() {
        let now = Instant::now();
        let interval = 1.0 / 60.0;
        assert_eq!(
            window_wake_schedule(now, false, false, Some(1.0), 0.0, 1.0, interval),
            WindowWakeSchedule::Wait
        );
        assert_eq!(
            window_wake_schedule(now, true, false, None, 0.0, 1.0, interval),
            WindowWakeSchedule::Wait
        );
    }

    #[test]
    fn p9d_window_002_playing_frame_deadline_and_step_frame_are_scheduled() {
        let now = Instant::now();
        let interval = 0.02;
        assert_eq!(
            window_wake_schedule(now, true, true, None, 0.0, 1.0, interval),
            WindowWakeSchedule::WakeAt(now)
        );
        // tolerance = 0.01s なので (0.21 - 0.01 - 0.0) / 2.0 = 0.10s
        assert_eq!(
            window_wake_schedule(now, true, false, Some(0.21), 0.0, 2.0, interval),
            WindowWakeSchedule::WakeAt(now + Duration::from_millis(100))
        );
    }

    #[test]
    fn v41_pace_001_wake_schedule_matches_due_frame_tolerance_and_avoids_busy_spin() {
        let now = Instant::now();
        let interval = 1.0 / 60.0;
        let tol = due_frame_tolerance(interval);
        // select_due_frame が受理する境界内は即時再描画（0ms）になること
        assert_eq!(
            window_wake_schedule(now, true, false, Some(1.0), 1.0 - tol, 1.0, interval),
            WindowWakeSchedule::WakeAt(now)
        );
        // 境界より 0.1ms 手前は 0ms スピンせず最低 1ms 待機すること
        assert_eq!(
            window_wake_schedule(
                now,
                true,
                false,
                Some(1.0),
                1.0 - tol - 0.0001,
                1.0,
                interval
            ),
            WindowWakeSchedule::WakeAt(now + Duration::from_millis(1))
        );
        // 60fps で現在フレーム表示直後（next_pts = master + interval）は interval/2（約 8.33ms）で起床し、
        // WASAPI 10ms 刻みや OS 揺らぎがあっても次々フレームと同時消費しない余白を確保すること
        match window_wake_schedule(now, true, false, Some(interval), 0.0, 1.0, interval) {
            WindowWakeSchedule::WakeAt(deadline) => {
                let wait = deadline.duration_since(now);
                assert!(
                    wait >= Duration::from_millis(8) && wait <= Duration::from_millis(9),
                    "60fps の次フレーム起床間隔は 約 8.33ms のはず: {wait:?}"
                );
            }
            WindowWakeSchedule::Wait => panic!("再生中は WaitAt が返ること"),
        }
    }

    #[test]
    fn p9d_window_003_window_notification_wakes_session_notifier() {
        let link = WindowPlaybackLink::new();
        let calls = Arc::new(AtomicU64::new(0));
        let counting = Arc::clone(&calls);
        link.set_session_notify(Some(Arc::new(move || {
            counting.fetch_add(1, Ordering::SeqCst);
        })));
        link.queue_window_notification("window-id", WindowPropertyValue::U64(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let revision = link.window_control_revision();
        assert!(link.sync_window_mode_if_revision(true, false, revision));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn p9d_window_005_generation_sync_discards_stale_frame() {
        let link = Arc::new(WindowPlaybackLink::new());
        let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
        let frame = TimedYuv420Frame::new(
            0.0,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        );
        app.current_frame = Some(frame);
        app.surface_cleared = true;

        app.sync_current_frame_generation(7);

        assert_eq!(app.current_generation, Some(7));
        assert!(app.current_frame.is_none());
        assert!(!app.surface_cleared);
    }

    #[test]
    fn p9d_window_004_fallback_clock_speed_is_used_for_frame_deadline() {
        let link = Arc::new(WindowPlaybackLink::new());
        link.set_playback(None, None, 0.0, 1.0, 1);
        link.set_speed(2.0);
        assert_eq!(link.playback_speed(), 2.0);
    }

    #[test]
    fn v42_pace_003_redundant_present_guard_frame_arrival_routing_and_paused_step() {
        // 予定起床由来かつ新規フレーム未到達かつ表示中フレームありのときのみ重複 Present を抑止する
        assert!(should_skip_redundant_present(true, false, true, false));
        // 新規フレーム到着・OS 再描画（scheduled_only=false）・フレーム未保持・クリア直後は描画を省略しない
        assert!(!should_skip_redundant_present(true, true, true, false));
        assert!(!should_skip_redundant_present(false, false, true, false));
        assert!(!should_skip_redundant_present(true, false, false, false));
        assert!(!should_skip_redundant_present(true, false, true, true));

        // 一時停止中でも step_pending は即時起床になること
        let now = Instant::now();
        assert_eq!(
            window_wake_schedule(now, false, true, None, 0.0, 1.0, 1.0 / 60.0),
            WindowWakeSchedule::WakeAt(now)
        );

        // フレーム到着通知は frame_wake_notify へ分離配送され、wake_notify の強制再描画を誘発しないこと
        let link = WindowPlaybackLink::new();
        let wake_calls = Arc::new(AtomicU64::new(0));
        let frame_calls = Arc::new(AtomicU64::new(0));
        let session_calls = Arc::new(AtomicU64::new(0));
        link.set_wake_notify(Some(Arc::new({
            let c = Arc::clone(&wake_calls);
            move || {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })));
        link.set_frame_wake_notify(Some(Arc::new({
            let c = Arc::clone(&frame_calls);
            move || {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })));
        link.set_session_notify(Some(Arc::new({
            let c = Arc::clone(&session_calls);
            move || {
                c.fetch_add(1, Ordering::SeqCst);
            }
        })));

        link.notify_frame_arrival();
        assert_eq!(wake_calls.load(Ordering::SeqCst), 0);
        assert_eq!(frame_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session_calls.load(Ordering::SeqCst), 1);

        link.notify_wake();
        assert_eq!(wake_calls.load(Ordering::SeqCst), 1);
        assert_eq!(frame_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn v42_pace_005_unpresented_frame_and_hidden_step_drain_converge() {
        // Skipped / Failed / hidden ドレイン直後のように current_frame_presented == false のときは、
        // scheduled_only かつ新規フレーム未到達でも再提示をスキップしないこと。
        assert!(!should_skip_redundant_present(true, false, false, false));
        // 実際に SurfaceDrawResult::Presented 済みなら重複 Present をスキップすること。
        assert!(should_skip_redundant_present(true, false, true, false));

        // 非表示中の一時停止コマ送りドレインを模擬: step_frame 消費後は has_step_frame() == false
        // になり、window_wake_schedule が一時停止中 Wait へ収束すること。
        let shared = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
            crate::model::VideoParams {
                width: 2,
                height: 2,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            crate::hdr::VideoColorMetadata::default(),
            1024,
        );
        let step = TimedYuv420Frame::new(
            1.0,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        );
        shared.present_step_frame(step);
        assert!(shared.has_step_frame());

        let link = Arc::new(WindowPlaybackLink::new());
        let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
        app.current_frame_presented = true;
        if let Some(frame) = shared.take_due_frame(0.0) {
            app.current_frame = Some(frame);
            app.current_frame_presented = false;
        }
        assert!(!app.current_frame_presented);
        assert!(!shared.has_step_frame());
        assert_eq!(
            window_wake_schedule(
                Instant::now(),
                false,
                shared.has_step_frame(),
                shared.front_pts_seconds(),
                0.0,
                1.0,
                1.0 / 60.0
            ),
            WindowWakeSchedule::Wait
        );
    }

    #[test]
    fn p11_hit_001_right_click_pause_suppression_and_slop() {
        let mut tracker = RightClickPauseTracker::default();

        // Zone 4 押下 -> 移動 3 px 以内で Zone 4 解放 -> TogglePause 発火
        tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
        assert!(tracker.on_release(HitZone::VideoCanvas, (203.0, 124.0), false));

        // 移動距離 > 5.0 px で抑止
        tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
        assert!(!tracker.on_release(HitZone::VideoCanvas, (206.0, 120.0), false));

        // タイトルバー (Zone 2 / Zone 3) 上での右クリックは抑止
        tracker.on_press(HitZone::TitleBarDrag, (100.0, 18.0), false);
        assert!(!tracker.on_release(HitZone::TitleBarDrag, (100.0, 18.0), false));
        tracker.on_press(
            HitZone::TitleBarButton(TitleBarButton::Close),
            (455.0, 18.0),
            false,
        );
        assert!(!tracker.on_release(
            HitZone::TitleBarButton(TitleBarButton::Close),
            (455.0, 18.0),
            false
        ));

        // 左ドラッグ実行中は抑止
        tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), true);
        assert!(!tracker.on_release(HitZone::VideoCanvas, (200.0, 120.0), true));
        tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
        assert!(!tracker.on_release(HitZone::VideoCanvas, (200.0, 120.0), true));

        // 一度 5 px 超へ離れてから元位置付近へ戻した場合も抑止されること
        tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
        tracker.on_move((220.0, 120.0));
        tracker.on_move((201.0, 120.0));
        assert!(!tracker.on_release(HitZone::VideoCanvas, (201.0, 120.0), false));
    }

    #[test]
    fn p11_aspect_001_eight_direction_dar_resize_anchor_clamp_and_reference_area_roundtrip() {
        let work = PixelRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let start = PixelRect {
            x: 200,
            y: 150,
            width: 640,
            height: 360,
        };
        let dar = 16.0 / 9.0;
        let start_right = start.x + start.width;
        let start_bottom = start.y + start.height;
        let start_cx = start.x as f64 + start.width as f64 * 0.5;
        let start_cy = start.y as f64 + start.height as f64 * 0.5;

        // 8 方向すべての対向辺・対向角不変性と DAR 固定を検証
        for (edge, delta) in [
            (ResizeEdge::East, (160, 0)),
            (ResizeEdge::West, (-160, 0)),
            (ResizeEdge::South, (0, 90)),
            (ResizeEdge::North, (0, -90)),
            (ResizeEdge::SouthEast, (160, 90)),
            (ResizeEdge::SouthWest, (-160, 90)),
            (ResizeEdge::NorthEast, (160, -90)),
            (ResizeEdge::NorthWest, (-160, -90)),
        ] {
            let next = compute_dar_resize_rect(
                edge,
                start,
                (0, 0),
                (500, 300),
                (500 + delta.0, 300 + delta.1),
                dar,
                1.0,
                work,
            );
            let actual_dar = next.width as f64 / next.height as f64;
            assert!(
                (actual_dar - dar).abs() < 0.02,
                "{edge:?} で DAR が維持されること: actual={actual_dar}, expected={dar}"
            );
            match edge {
                ResizeEdge::East => {
                    assert_eq!(next.x, start.x);
                    let cy = next.y as f64 + next.height as f64 * 0.5;
                    assert!((cy - start_cy).abs() <= 1.0);
                }
                ResizeEdge::West => {
                    assert_eq!(next.x + next.width, start_right);
                    let cy = next.y as f64 + next.height as f64 * 0.5;
                    assert!((cy - start_cy).abs() <= 1.0);
                }
                ResizeEdge::South => {
                    assert_eq!(next.y, start.y);
                    let cx = next.x as f64 + next.width as f64 * 0.5;
                    assert!((cx - start_cx).abs() <= 1.0);
                }
                ResizeEdge::North => {
                    assert_eq!(next.y + next.height, start_bottom);
                    let cx = next.x as f64 + next.width as f64 * 0.5;
                    assert!((cx - start_cx).abs() <= 1.0);
                }
                ResizeEdge::SouthEast => {
                    assert_eq!((next.x, next.y), (start.x, start.y));
                }
                ResizeEdge::SouthWest => {
                    assert_eq!((next.x + next.width, next.y), (start_right, start.y));
                }
                ResizeEdge::NorthEast => {
                    assert_eq!((next.x, next.y + next.height), (start.x, start_bottom));
                }
                ResizeEdge::NorthWest => {
                    assert_eq!(
                        (next.x + next.width, next.y + next.height),
                        (start_right, start_bottom)
                    );
                }
            }
        }

        // 最小短辺クランプ (160 px @ 100% DPI -> 16:9 で高さ 160 px, 幅 284 px)
        let shrunk = compute_dar_resize_rect(
            ResizeEdge::SouthEast,
            start,
            (0, 0),
            (840, 510),
            (200, 150),
            dar,
            1.0,
            work,
        );
        assert_eq!(shrunk.height, 160);
        assert!((shrunk.width - 284).abs() <= 1);

        // --border=yes 相当の外枠差分 (16, 39) がクライアント比を壊さないこと
        let bordered = compute_dar_resize_rect(
            ResizeEdge::SouthEast,
            PixelRect {
                x: 100,
                y: 100,
                width: 640 + 16,
                height: 360 + 39,
            },
            (16, 39),
            (756, 499),
            (916, 589),
            dar,
            1.0,
            work,
        );
        let client_dar = (bordered.width - 16) as f64 / (bordered.height - 39) as f64;
        assert!((client_dar - dar).abs() < 0.02);

        // reference_area_px 基準での 16:9 -> 9:16 -> 16:9 往復一致
        let ref_area = 480.0 * 270.0;
        let (w1, h1) =
            compute_size_for_reference_area(ref_area, 16.0 / 9.0, 1.0, Some(work), (0, 0));
        let (w_vert, h_vert) =
            compute_size_for_reference_area(ref_area, 9.0 / 16.0, 1.0, Some(work), (0, 0));
        let (w2, h2) =
            compute_size_for_reference_area(ref_area, 16.0 / 9.0, 1.0, Some(work), (0, 0));
        assert_eq!((w1, h1), (480, 270));
        assert_eq!((w_vert, h_vert), (270, 480));
        assert_eq!((w2, h2), (480, 270));
    }

    #[test]
    fn p11_move_001_proportional_anchor_same_dpi_and_cross_dpi_shrink() {
        // 同一 DPI での 1:1 追従
        let size = (480, 270);
        let grab_ratio = (120.0 / 480.0, 20.0 / 270.0);
        let p0 = compute_proportional_move_position((220, 120), grab_ratio, size);
        let p1 = compute_proportional_move_position((300, 155), grab_ratio, size);
        assert_eq!(p0, (100, 100));
        assert_eq!(p1, (180, 135));

        // 150% (720x405) -> 100% (480x270) 縮小時もカーソル相対掴み位置を維持する
        let ratio_mid = (0.5, 0.25);
        let cursor = (1000, 200);
        let pos_150 = compute_proportional_move_position(cursor, ratio_mid, (720, 405));
        let pos_100 = compute_proportional_move_position(cursor, ratio_mid, (480, 270));
        assert_eq!(pos_150, (640, 99));
        assert_eq!(pos_100, (760, 133));
        let rel_x_100 = (cursor.0 - pos_100.0) as f64 / 480.0;
        let rel_y_100 = (cursor.1 - pos_100.1) as f64 / 270.0;
        assert!((rel_x_100 - ratio_mid.0).abs() < 0.01);
        assert!((rel_y_100 - ratio_mid.1).abs() < 0.01);
    }

    #[test]
    fn p11_aspect_002_non_windows_dar_correction_and_geometry_revision_reapply() {
        let work = PixelRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let dar = 16.0 / 9.0;

        // 水平辺ドラッグ（幅のみ変化）で幅基準に高さが追従し、元の幅へ戻されないこと
        let east_drag = compute_non_windows_dar_corrected_size(
            Some((480, 270)),
            (640, 270),
            dar,
            1.0,
            Some(work),
        );
        assert_eq!(east_drag, Some((640, 360)));

        // 垂直辺ドラッグ（高さのみ変化）で高さ基準に幅が追従すること
        let south_drag = compute_non_windows_dar_corrected_size(
            Some((480, 270)),
            (480, 360),
            dar,
            1.0,
            Some(work),
        );
        assert_eq!(south_drag, Some((640, 360)));

        // 既に DAR かつ上下限を満たす寸法は補正不要 (None)
        assert_eq!(
            compute_non_windows_dar_corrected_size(
                Some((480, 270)),
                (640, 360),
                dar,
                1.0,
                Some(work)
            ),
            None
        );

        // 最小短辺 (160 px) を下回る縮小はクランプされること
        let clamped_min = compute_non_windows_dar_corrected_size(
            Some((480, 270)),
            (100, 100),
            dar,
            1.0,
            Some(work),
        );
        assert_eq!(clamped_min, Some((284, 160)));

        // 同一 geometry 文字列の連続 set_geometry でも geometry_revision が増加し再整列 (Tile) が効くこと
        let link = WindowPlaybackLink::new();
        let rev0 = link.geometry_revision();
        link.set_geometry(Some("960x540+0+270".to_string()));
        let rev1 = link.geometry_revision();
        link.set_geometry(Some("960x540+0+270".to_string()));
        let rev2 = link.geometry_revision();
        assert!(rev1 > rev0 && rev2 > rev1);
    }

    #[test]
    fn should_apply_window_level_reapplies_ontop_when_exiting_fullscreen() {
        // フルスクリーン解除時に ontop=true なら HWND_TOPMOST 脱落対策で再適用する
        assert!(should_apply_window_level(true, true, true));
        assert!(should_reapply_topmost_on_fullscreen_exit(true, true));
        // 通常時の変化なしは不要
        assert!(!should_apply_window_level(true, true, false));
        assert!(!should_reapply_topmost_on_fullscreen_exit(true, false));
        assert!(!should_apply_window_level(false, false, false));
        assert!(!should_reapply_topmost_on_fullscreen_exit(false, false));
        // フルスクリーン解除時でも ontop=false のままなら再適用不要
        assert!(!should_apply_window_level(false, false, true));
        assert!(!should_reapply_topmost_on_fullscreen_exit(false, true));
        // ontop の明示切替は常に適用する
        assert!(should_apply_window_level(false, true, false));
        assert!(should_apply_window_level(true, false, false));
        assert!(should_apply_window_level(true, false, true));
        assert!(should_apply_window_level(false, true, true));
    }

    #[test]
    fn resolve_preferred_monitor_uses_current_at_runtime_and_configured_at_startup() {
        // 起動直後の初期配置は設定モニター (--screen) を優先する
        assert_eq!(
            resolve_preferred_monitor(false, Some("mon1"), Some("mon2"), Some("mon0")),
            Some("mon2")
        );
        assert_eq!(
            resolve_preferred_monitor(false, Some("mon1"), None, Some("mon0")),
            Some("mon1")
        );
        // 実行時操作（フルスクリーン切替・整列）は現在表示中モニターを優先する
        assert_eq!(
            resolve_preferred_monitor(true, Some("mon1"), Some("mon2"), Some("mon0")),
            Some("mon1")
        );
        // 現在モニターが取れない場合は設定モニター→先頭モニターへフォールバックする
        assert_eq!(
            resolve_preferred_monitor(true, None, Some("mon2"), Some("mon0")),
            Some("mon2")
        );
        assert_eq!(
            resolve_preferred_monitor(true, None, None, Some("mon0")),
            Some("mon0")
        );
        assert_eq!(
            resolve_preferred_monitor::<&str>(true, None, None, None),
            None
        );
    }

    #[test]
    fn non_windows_resize_action_guards_mode_transition_programmatic_and_unloaded_dar() {
        // 1) プログラム側リサイズ（Some(actual) 同期返却含む）の期待寸法一致は reference_area_px を変えず消費
        assert_eq!(
            decide_non_windows_resize_action(Some((270, 480)), (270, 480), false, false, true),
            NonWindowsResizeAction::ConsumeProgrammatic
        );
        // モード遷移中であっても、期待したプログラム側復帰寸法に一致すれば消費して last_inner_size を同期する
        assert_eq!(
            decide_non_windows_resize_action(Some((270, 480)), (271, 480), false, true, true),
            NonWindowsResizeAction::ConsumeProgrammatic
        );
        // 2) OS/WM 主導の全画面・最大化やモード遷移中の中間 Resized は無視して reference_area_px を守る
        assert_eq!(
            decide_non_windows_resize_action(None, (1920, 1080), true, false, true),
            NonWindowsResizeAction::IgnoreModeTransition
        );
        assert_eq!(
            decide_non_windows_resize_action(Some((270, 480)), (480, 270), false, true, true),
            NonWindowsResizeAction::IgnoreModeTransition
        );
        // 3) 映像未ロード（DAR 未確定）時は非 16:9 初期 geometry を仮 16:9 へ強制変形しない
        assert_eq!(
            decide_non_windows_resize_action(None, (360, 640), false, false, false),
            NonWindowsResizeAction::RecordWithoutDarCorrection
        );
        // 4) 通常時のユーザー手動リサイズのみ DAR 補正＋reference_area_px 更新へ進む
        assert_eq!(
            decide_non_windows_resize_action(None, (640, 270), false, false, true),
            NonWindowsResizeAction::ApplyUserResize
        );
    }

    #[test]
    fn hover_clear_after_geometry_change_handles_mode_and_bounds() {
        // モード遷移（フルスクリーン突入・解除）は押下中でなければ即クリア
        assert!(should_clear_hover_after_geometry_change(
            true,
            Some((460.0, 18.0)),
            (480.0, 270.0),
            false,
        ));
        // ボタン押下ホールド中はクリアしない
        assert!(!should_clear_hover_after_geometry_change(
            true,
            Some((460.0, 18.0)),
            (480.0, 270.0),
            true,
        ));
        // DAR 縮小で旧カーソルが新クライアント幅外へ出たらクリア
        assert!(should_clear_hover_after_geometry_change(
            false,
            Some((460.0, 18.0)),
            (270.0, 480.0),
            false,
        ));
        // DAR 縮小後も上端 36 px 帯内に残っていれば維持
        assert!(!should_clear_hover_after_geometry_change(
            false,
            Some((120.0, 18.0)),
            (270.0, 480.0),
            false,
        ));
    }
}
