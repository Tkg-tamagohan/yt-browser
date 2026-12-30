//! 独立 GPUI サブウィンドウ `/chat`（`src/routes/chat/+page.svelte` 準拠）。
//!
//! - 動画単位に 1 窓で開き、`chat.popup_ontop`・`chat.popup_geometry` を復元・保存する。
//! - ヘッダにタイトル・最前面トグル（`chat.pin`）・パネル復帰ボタン（`chat.toPanel`）を配置する。
//! - `chat.popup_show_author`・`chat.popup_font_size`・`chat.popup_opacity` の初期読込と
//!   `settings://changed` リアルタイム追従（イベント優先で巻き戻り防止）を行う。
//! - 100ms 単発バッチタイマーのみを使用し、未着信時はタイマー非稼働で `M5 == 0.0` を維持する。
//! - 窓破棄時は `PopupGeomTracker` を `force = true` で最終保存し、`ChatPoller::release` と
//!   `unregister_popup` を対称解放する。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    div, prelude::*, Bounds, Context, Entity, FontWeight, IntoElement, ListState, Pixels, Render,
    SharedString, Subscription, Task, Window,
};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, oneshot};
use ytb_core::chat::popup::PopupGeomTracker;
use ytb_core::chat::{
    ChatPoller, POPUP_CONSUMER, SETTING_CHAT_POPUP_FONT_SIZE, SETTING_CHAT_POPUP_GEOMETRY,
    SETTING_CHAT_POPUP_ONTOP, SETTING_CHAT_POPUP_OPACITY, SETTING_CHAT_POPUP_SHOW_AUTHOR,
};
use ytb_core::db::Db;
use ytb_core::model::{ChatEvent, SettingChanged};
use ytb_core::mpv::{parse_default_on_bool, PlayerManager};
use ytb_core::ports::{emit_event, AppEvent, EventSink};
use ytb_core::workflow;

use crate::components::button::{button, ButtonVariant};
use crate::components::chat_list::{
    create_chat_list_state, reconcile_chat_list_state, render_chat_item, render_chat_list,
    reset_chat_list_state, sync_chat_list_state, ChatListOptions, ChatListStyleSig,
};
use crate::components::scrollbar::{
    autoscroll_capture_layer, autoscroll_overlay, AutoScrollBind, AutoScrollController,
    ScrollTargetKey, ScrollablePane, VerticalScrollbarView,
};
use crate::i18n::{t, Language, SETTING_UI_LANGUAGE};
use crate::logic::chat::{
    compact_chat_buffer_with_delta, enqueue_chat_events, reset_chat_buffer, ChatBufferState,
    OrderedSettingWriter, PopupDisplayPrefs, CHAT_BATCH_WINDOW_MS, CHAT_CAP,
};
use crate::platform;
use crate::theme::{Theme, ThemeMode, UiFontFamily, SETTING_UI_FONT_FAMILY, SETTING_UI_THEME};

/// ポップアップ窓破棄時に `unregister_popup` 等を行うクリーンアップコールバック。
pub type PopupCleanupFn = Box<dyn FnOnce(&str) + Send>;

/// 独立チャットポップアップ窓の初期化引数。
pub struct ChatPopupInit {
    pub video_id: String,
    pub instance_id: u32,
    pub db: Db,
    pub rt_handle: TokioHandle,
    pub poller: Arc<ChatPoller>,
    pub players: Arc<PlayerManager>,
    pub event_sink: Arc<dyn EventSink>,
    pub event_rx: broadcast::Receiver<Arc<AppEvent>>,
    pub close_rx: oneshot::Receiver<()>,
    pub initial_ontop: bool,
    pub initial_prefs: PopupDisplayPrefs,
    pub initial_theme: Theme,
    pub initial_lang: Language,
    pub initial_ui_font: UiFontFamily,
    pub tz_offset_minutes: i32,
    pub window_title: String,
    pub on_cleanup: PopupCleanupFn,
}

/// 独立 GPUI チャットポップアップ窓（`/chat`）のルートビュー。
pub struct ChatPopupView {
    video_id: String,
    instance_id: u32,
    db: Db,
    rt_handle: TokioHandle,
    poller: Arc<ChatPoller>,
    players: Arc<PlayerManager>,
    event_sink: Arc<dyn EventSink>,

    hwnd: Option<isize>,
    ontop: bool,
    ontop_event_seen: bool,
    prefs: PopupDisplayPrefs,
    prefs_gen: u64,
    theme: Theme,
    lang: Language,
    ui_font: UiFontFamily,
    tz_offset_minutes: i32,

    can_return: bool,
    status: Option<String>,
    error: Option<String>,

    buffer: ChatBufferState,
    list_state: ListState,
    list_style_sig: Option<ChatListStyleSig>,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    autoscroll: Entity<AutoScrollController>,
    flush_task: Option<Task<()>>,

    geom_tracker: Arc<PopupGeomTracker>,
    geom_writer: Arc<OrderedSettingWriter>,
    ontop_writer: Arc<OrderedSettingWriter>,
    last_bounds: Option<Bounds<Pixels>>,

    cleaned_up: bool,
    on_cleanup: Option<PopupCleanupFn>,
    _subscriptions: Vec<Subscription>,
    _event_task: Option<Task<()>>,
    _close_task: Option<Task<()>>,
}

impl ChatPopupView {
    pub fn new(init: ChatPopupInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = platform::find_current_process_window_by_title(&init.window_title);
        if let Some(h) = hwnd {
            platform::apply_app_icon_to_hwnd(h);
            if init.initial_ontop {
                if let Err(e) = platform::set_window_always_on_top(h, true) {
                    tracing::warn!(error = %e, video_id = %init.video_id, "ポップアップ初期最前面の適用に失敗");
                }
            }
        }

        let geom_tracker = Arc::new(PopupGeomTracker::new());
        let initial_bounds = window.window_bounds().get_bounds();
        let init_x = f32::from(initial_bounds.origin.x).round() as i32;
        let init_y = f32::from(initial_bounds.origin.y).round() as i32;
        let init_w = f32::from(initial_bounds.size.width).round().max(1.0) as u32;
        let init_h = f32::from(initial_bounds.size.height).round().max(1.0) as u32;
        geom_tracker.fill_pos(init_x, init_y);
        geom_tracker.fill_size(init_w, init_h);

        let can_return = init
            .players
            .position_of_instance(init.instance_id, &init.video_id)
            .is_some();

        let scrollbar = cx.new(|_| VerticalScrollbarView::new());
        let pane = cx.new(|_| ScrollablePane::new());
        let autoscroll = cx.new(|_| AutoScrollController::new());
        let popup_window_handle = window.window_handle();

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe_window_bounds(window, |this, window, _cx| {
            this.record_window_bounds(window, false);
        }));
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.scrollbar.update(cx, |s, cx| {
                    s.cancel_drag(cx);
                });
                this.autoscroll.update(cx, |a, cx| {
                    if a.cancel() {
                        cx.notify();
                    }
                });
            }
        }));
        {
            let autoscroll_esc = autoscroll.clone();
            subscriptions.push(cx.intercept_keystrokes(move |ev, window, cx| {
                if window.window_handle() == popup_window_handle
                    && matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
                    && autoscroll_esc.update(cx, |a, cx| {
                        if a.cancel() {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                }
            }));
        }

        let weak_for_close = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_for_close.update(cx, |view, cx| {
                view.scrollbar.update(cx, |s, cx| {
                    s.cancel_drag(cx);
                });
                view.autoscroll.update(cx, |a, _| {
                    a.cancel();
                });
                view.finalize_cleanup_with_bounds(window);
            });
            true
        });

        let mut rx = init.event_rx;
        let mut pre_filter = ChatPopupEventFilter::new(
            init.video_id.clone(),
            init.instance_id,
            can_return.then(|| init.video_id.clone()),
        );
        let event_task = cx.spawn_in(window, async move |this, cx| loop {
            match rx.recv().await {
                Ok(ev) => {
                    if !pre_filter.should_forward(&ev) {
                        continue;
                    }
                    let res = this.update_in(cx, |view, window, cx| {
                        view.handle_event(&ev, window, cx);
                    });
                    if res.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    pre_filter.on_lagged();
                    tracing::warn!(
                        skipped,
                        "チャットポップアップのイベント購読が遅延したため再同期します"
                    );
                    let res = this.update_in(cx, |view, window, cx| {
                        view.resync_after_lag(window, cx);
                    });
                    if res.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        });

        let close_rx = init.close_rx;
        let close_task = cx.spawn_in(window, async move |this, cx| {
            if close_rx.await.is_ok() {
                let _ = this.update_in(cx, |view, window, cx| {
                    view.scrollbar.update(cx, |s, cx| {
                        s.cancel_drag(cx);
                    });
                    view.autoscroll.update(cx, |a, _| {
                        a.cancel();
                    });
                    view.finalize_cleanup_with_bounds(window);
                    window.remove_window();
                });
            }
        });

        let view = Self {
            video_id: init.video_id,
            instance_id: init.instance_id,
            db: init.db,
            rt_handle: init.rt_handle,
            poller: init.poller,
            players: init.players,
            event_sink: init.event_sink,
            hwnd,
            ontop: init.initial_ontop,
            ontop_event_seen: false,
            prefs: init.initial_prefs,
            prefs_gen: 0,
            theme: init.initial_theme,
            lang: init.initial_lang,
            ui_font: init.initial_ui_font,
            tz_offset_minutes: init.tz_offset_minutes,
            can_return,
            status: None,
            error: None,
            buffer: ChatBufferState::new(),
            list_state: create_chat_list_state(),
            list_style_sig: None,
            scrollbar,
            pane,
            autoscroll,
            flush_task: None,
            geom_tracker,
            geom_writer: Arc::new(OrderedSettingWriter::new()),
            ontop_writer: Arc::new(OrderedSettingWriter::new()),
            last_bounds: Some(initial_bounds),
            cleaned_up: false,
            on_cleanup: Some(init.on_cleanup),
            _subscriptions: subscriptions,
            _event_task: Some(event_task),
            _close_task: Some(close_task),
        };

        // イベント購読開始後に DB 設定を再確認（イベント優先フラグで巻き戻り防止）
        view.load_initial_settings(cx);
        view
    }

    #[allow(dead_code)]
    pub fn hwnd(&self) -> Option<isize> {
        self.hwnd
    }

    pub fn bring_to_front(&self) {
        if let Some(h) = self.hwnd {
            platform::bring_hwnd_to_front(h);
        }
    }

    fn load_initial_settings(&self, cx: &mut Context<Self>) {
        let start_gen = self.prefs_gen;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let ontop_raw = db.setting_get(SETTING_CHAT_POPUP_ONTOP).ok().flatten();
                    let author_raw = db
                        .setting_get(SETTING_CHAT_POPUP_SHOW_AUTHOR)
                        .ok()
                        .flatten();
                    let size_raw = db.setting_get(SETTING_CHAT_POPUP_FONT_SIZE).ok().flatten();
                    let opacity_raw = db.setting_get(SETTING_CHAT_POPUP_OPACITY).ok().flatten();
                    (ontop_raw, author_raw, size_raw, opacity_raw)
                })
                .await;
            if let Ok((ontop_raw, author_raw, size_raw, opacity_raw)) = res {
                let _ = this.update(cx, |view, cx| {
                    if view.prefs_gen != start_gen {
                        return;
                    }
                    if !view.ontop_event_seen {
                        let next_ontop = parse_default_on_bool(ontop_raw);
                        if view.ontop != next_ontop {
                            view.ontop = next_ontop;
                            if let Some(h) = view.hwnd {
                                let _ = platform::set_window_always_on_top(h, next_ontop);
                            }
                        }
                    }
                    view.prefs
                        .apply_initial_load(author_raw, size_raw, opacity_raw);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn resync_after_lag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.can_return = self
            .players
            .position_of_instance(self.instance_id, &self.video_id)
            .is_some();
        // 先行の初期読込を失効させるため世代を進めてから最新設定を一括再読込する
        self.prefs_gen = self.prefs_gen.wrapping_add(1);
        let start_gen = self.prefs_gen;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let ontop_raw = db.setting_get(SETTING_CHAT_POPUP_ONTOP).ok().flatten();
                    let author_raw = db
                        .setting_get(SETTING_CHAT_POPUP_SHOW_AUTHOR)
                        .ok()
                        .flatten();
                    let size_raw = db.setting_get(SETTING_CHAT_POPUP_FONT_SIZE).ok().flatten();
                    let opacity_raw = db.setting_get(SETTING_CHAT_POPUP_OPACITY).ok().flatten();
                    let theme_raw = db.setting_get(SETTING_UI_THEME).ok().flatten();
                    let lang_raw = db.setting_get(SETTING_UI_LANGUAGE).ok().flatten();
                    let ui_font_raw = db.setting_get(SETTING_UI_FONT_FAMILY).ok().flatten();
                    (
                        ontop_raw,
                        author_raw,
                        size_raw,
                        opacity_raw,
                        theme_raw,
                        lang_raw,
                        ui_font_raw,
                    )
                })
                .await;
            if let Ok((
                ontop_raw,
                author_raw,
                size_raw,
                opacity_raw,
                theme_raw,
                lang_raw,
                ui_font_raw,
            )) = res
            {
                let _ = this.update_in(cx, |view, window, cx| {
                    if view.prefs_gen != start_gen {
                        return;
                    }
                    let next_ontop = parse_default_on_bool(ontop_raw);
                    if view.ontop != next_ontop {
                        view.ontop = next_ontop;
                        if let Some(h) = view.hwnd {
                            let _ = platform::set_window_always_on_top(h, next_ontop);
                        }
                    }
                    let mut fresh = PopupDisplayPrefs::default();
                    fresh.apply_initial_load(author_raw, size_raw, opacity_raw);
                    view.prefs = fresh;
                    let next_theme =
                        Theme::from_mode(ThemeMode::from_setting(theme_raw.as_deref()));
                    view.theme = next_theme;
                    let next_lang = Language::from_setting(lang_raw.as_deref());
                    if view.lang != next_lang {
                        view.lang = next_lang;
                        let title = format!("{} - {}", t(view.lang, "chat.title"), view.video_id);
                        window.set_window_title(&title);
                    }
                    view.ui_font = UiFontFamily::from_setting(ui_font_raw.as_deref());
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn record_window_bounds(&mut self, window: &Window, force_sync: bool) {
        let bounds = window.window_bounds().get_bounds();
        let x = f32::from(bounds.origin.x).round() as i32;
        let y = f32::from(bounds.origin.y).round() as i32;
        let w = f32::from(bounds.size.width).round().max(0.0) as u32;
        let h = f32::from(bounds.size.height).round().max(0.0) as u32;
        if w < 50 || h < 50 {
            if force_sync {
                save_popup_geometry_sync(&self.db, &self.geom_tracker, &self.geom_writer, true);
            }
            return;
        }

        if let Some(prev) = self.last_bounds {
            let prev_x = f32::from(prev.origin.x).round() as i32;
            let prev_y = f32::from(prev.origin.y).round() as i32;
            let prev_w = f32::from(prev.size.width).round().max(1.0) as u32;
            let prev_h = f32::from(prev.size.height).round().max(1.0) as u32;
            if x != prev_x || y != prev_y {
                if self.geom_tracker.needs_size() {
                    self.geom_tracker.fill_size(w, h);
                }
                self.geom_tracker.note_moved(x, y);
            }
            if w != prev_w || h != prev_h {
                if self.geom_tracker.needs_pos() {
                    self.geom_tracker.fill_pos(x, y);
                }
                self.geom_tracker.note_resized(w, h);
            }
        }
        self.last_bounds = Some(bounds);

        if force_sync {
            save_popup_geometry_sync(&self.db, &self.geom_tracker, &self.geom_writer, true);
        } else if let Some(value) = self.geom_tracker.take_pending(false) {
            let db = self.db.clone();
            let writer = Arc::clone(&self.geom_writer);
            let save_gen = writer.next_gen();
            self.rt_handle.spawn_blocking(move || {
                if let Err(e) = writer.write_if_latest(save_gen, || {
                    db.setting_set(SETTING_CHAT_POPUP_GEOMETRY, &value)
                }) {
                    tracing::warn!(error = %e, "chat.popup_geometry の保存に失敗");
                }
            });
        }
    }

    /// 既にクリーンアップ（閉鎖処理）済みかを返す。
    pub fn is_cleaned_up(&self) -> bool {
        self.cleaned_up
    }

    /// 窓破棄直前に現在の bounds を反映した上で最終 geometry 保存・利用者解放・登録解除を同期完了させる。
    pub fn finalize_cleanup_with_bounds(&mut self, window: &Window) {
        if self.cleaned_up {
            return;
        }
        self.record_window_bounds(window, true);
        self.finalize_cleanup();
    }

    /// 冪等クリーンアップ（`force = true` 最終保存・`ChatPoller::release`・`unregister_popup`・タイマー破棄）。
    pub fn finalize_cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.flush_task = None;
        self._event_task = None;
        self._close_task = None;
        save_popup_geometry_sync(&self.db, &self.geom_tracker, &self.geom_writer, true);
        self.poller.release(&self.video_id, POPUP_CONSUMER);
        if let Some(cb) = self.on_cleanup.take() {
            cb(&self.video_id);
        }
    }

    fn handle_event(&mut self, event: &AppEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            AppEvent::ChatMessage(evs) => {
                let mine: Vec<ChatEvent> = evs
                    .iter()
                    .filter(|e| e.video_id == self.video_id)
                    .cloned()
                    .collect();
                if mine.is_empty() {
                    return;
                }
                let dirty = enqueue_chat_events(&mut self.buffer, &mine);
                if dirty && self.flush_task.is_none() {
                    self.flush_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(CHAT_BATCH_WINDOW_MS))
                            .await;
                        let _ = this.update(cx, |view, cx| {
                            view.flush_task = None;
                            let delta = compact_chat_buffer_with_delta(&mut view.buffer, CHAT_CAP);
                            sync_chat_list_state(&view.list_state, &delta);
                            let is_user_scrolling = view.scrollbar.read(cx).is_dragging()
                                || view
                                    .autoscroll
                                    .read(cx)
                                    .is_active_for(ScrollTargetKey::ChatPopup);
                            if is_user_scrolling {
                                view.list_state.pause_following_tail();
                            }
                            cx.notify();
                        });
                    }));
                }
            }
            AppEvent::ChatStatus(st) => {
                if st.video_id.as_deref() == Some(self.video_id.as_str()) {
                    self.status = Some(st.message.clone());
                    cx.notify();
                }
            }
            AppEvent::ChatReset(rst) => {
                if rst.video_id == self.video_id {
                    self.flush_task = None;
                    // 再アンカー後の新着バッチで flush_task が pause_following_tail() を誤発火しないよう解除する。
                    self.scrollbar.update(cx, |s, cx| {
                        s.reset_interaction(cx);
                    });
                    self.autoscroll.update(cx, |a, cx| {
                        if a.is_active_for(ScrollTargetKey::ChatPopup) && a.cancel() {
                            cx.notify();
                        }
                    });
                    reset_chat_buffer(&mut self.buffer);
                    reset_chat_list_state(&self.list_state);
                    cx.notify();
                }
            }
            AppEvent::PlayerState(st) => {
                if st.instance_id == self.instance_id {
                    let next_can_return = st.video_id == self.video_id;
                    if self.can_return != next_can_return {
                        self.can_return = next_can_return;
                        cx.notify();
                    }
                }
            }
            AppEvent::PlayerEnded(ev) => {
                if ev.instance_id == self.instance_id {
                    let next_can_return = !ev.closed
                        && ev.continued_video_id.as_deref().unwrap_or(&ev.video_id)
                            == self.video_id;
                    if self.can_return != next_can_return {
                        self.can_return = next_can_return;
                        cx.notify();
                    }
                }
            }
            AppEvent::PlayerClosed { instance_id } => {
                if *instance_id == self.instance_id && self.can_return {
                    self.can_return = false;
                    cx.notify();
                }
            }
            AppEvent::PlayerMediaAction { .. } | AppEvent::PlayerWindowAction { .. } => {}
            AppEvent::SettingsChanged(ev) => {
                if self.prefs.apply_setting_changed(&ev.key, &ev.value) {
                    self.prefs_gen = self.prefs_gen.wrapping_add(1);
                    cx.notify();
                } else if ev.key == SETTING_CHAT_POPUP_ONTOP {
                    self.prefs_gen = self.prefs_gen.wrapping_add(1);
                    self.ontop_event_seen = true;
                    let next = parse_default_on_bool(Some(ev.value.clone()));
                    if self.ontop != next {
                        self.ontop = next;
                        if let Some(h) = self.hwnd {
                            let _ = platform::set_window_always_on_top(h, next);
                        }
                        cx.notify();
                    }
                } else if ev.key == SETTING_UI_THEME {
                    self.prefs_gen = self.prefs_gen.wrapping_add(1);
                    let mode = ThemeMode::from_setting(Some(&ev.value));
                    self.theme = Theme::from_mode(mode);
                    cx.notify();
                } else if ev.key == SETTING_UI_LANGUAGE {
                    self.prefs_gen = self.prefs_gen.wrapping_add(1);
                    self.lang = Language::from_setting(Some(&ev.value));
                    let title = format!("{} - {}", t(self.lang, "chat.title"), self.video_id);
                    window.set_window_title(&title);
                    cx.notify();
                } else if ev.key == SETTING_UI_FONT_FAMILY {
                    self.prefs_gen = self.prefs_gen.wrapping_add(1);
                    self.ui_font = UiFontFamily::from_setting(Some(&ev.value));
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn toggle_ontop(&mut self, cx: &mut Context<Self>) {
        if self.hwnd.is_none() {
            let title = format!("{} - {}", t(self.lang, "chat.title"), self.video_id);
            self.hwnd = platform::find_current_process_window_by_title(&title);
        }
        let next = !self.ontop;
        #[cfg(windows)]
        {
            let Some(h) = self.hwnd else {
                self.error = Some(t(self.lang, "chat.popup.noHwnd").to_string());
                cx.notify();
                return;
            };
            if let Err(e) = platform::set_window_always_on_top(h, next) {
                self.error = Some(e);
                cx.notify();
                return;
            }
        }
        self.ontop = next;
        self.ontop_event_seen = true;
        self.prefs_gen = self.prefs_gen.wrapping_add(1);
        let target_prefs_gen = self.prefs_gen;
        self.error = None;
        cx.notify();

        let val = if next { "on" } else { "off" }.to_string();
        let db = self.db.clone();
        let writer = Arc::clone(&self.ontop_writer);
        let save_gen = writer.next_gen();
        let sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let save_val = val.clone();
            let res = rt
                .spawn_blocking(move || {
                    writer.write_if_latest(save_gen, || {
                        db.setting_set(SETTING_CHAT_POPUP_ONTOP, &save_val)
                    })
                })
                .await;
            match res {
                Ok(Ok(true)) => {
                    let _ = this.update(cx, |view, _cx| {
                        // 連続トグル中に後続世代へ進んでいれば旧世代イベントを送出しない
                        if view.prefs_gen == target_prefs_gen {
                            emit_event(
                                sink.as_ref(),
                                AppEvent::SettingsChanged(SettingChanged {
                                    key: SETTING_CHAT_POPUP_ONTOP.to_string(),
                                    value: val,
                                }),
                            );
                        }
                    });
                }
                Ok(Ok(false)) => {
                    // 後続のトグルにより追い越されたためスキップ済み
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if view.prefs_gen == target_prefs_gen {
                            view.error = Some(msg);
                            cx.notify();
                        }
                    });
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if view.prefs_gen == target_prefs_gen {
                            view.error = Some(msg);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn return_to_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let res = {
            let _enter = self.rt_handle.enter();
            workflow::chat::chat_popup_return_prepare(
                &self.video_id,
                self.instance_id,
                &self.poller,
                &self.players,
            )
        };
        match res {
            Ok(id) => {
                // 先に panel:<id> を acquire 済みなので、この直後にポップアップを閉じても共有ポーラーは止まらない
                self.scrollbar.update(cx, |s, cx| {
                    s.cancel_drag(cx);
                });
                self.autoscroll.update(cx, |a, _| {
                    a.cancel();
                });
                emit_event(
                    self.event_sink.as_ref(),
                    AppEvent::ChatOpenPanel {
                        instance_id: self.instance_id,
                        video_id: id,
                    },
                );
                self.finalize_cleanup_with_bounds(window);
                // 登録済みメイン窓 HWND を復元・前面化してから自窓を閉じる
                self.event_sink.wake_host();
                window.remove_window();
            }
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
            }
        }
    }
}

impl Drop for ChatPopupView {
    fn drop(&mut self) {
        self.finalize_cleanup();
    }
}

impl Render for ChatPopupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut root = div()
            .id(SharedString::from(format!(
                "chat-popup-root-{}",
                self.video_id
            )))
            .relative()
            .size_full()
            .bg(theme.bg)
            .text_color(theme.fg)
            .when_some(self.ui_font.gpui_font_family(), |el, f| el.font_family(f))
            .flex()
            .flex_col()
            .px_3()
            .py_2()
            .opacity(self.prefs.opacity)
            .child(autoscroll_capture_layer(self.autoscroll.clone()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_strong)
                            .child(t(lang, "chat.title")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(button(
                                SharedString::from(format!("chat-popup-pin-{}", self.video_id)),
                                t(lang, "chat.pin"),
                                if self.ontop {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Default
                                },
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_ontop(cx);
                                }),
                            ))
                            .child(button(
                                SharedString::from(format!("chat-popup-return-{}", self.video_id)),
                                t(lang, "chat.toPanel"),
                                ButtonVariant::Default,
                                !self.can_return,
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    this.return_to_panel(window, cx);
                                }),
                            )),
                    ),
            );

        if let Some(status) = &self.status {
            root = root.child(
                div()
                    .mt_1()
                    .text_xs()
                    .text_color(theme.warn)
                    .flex_shrink_0()
                    .child(status.clone()),
            );
        }

        if let Some(error) = &self.error {
            root = root.child(
                div()
                    .mt_1()
                    .text_xs()
                    .text_color(theme.danger)
                    .flex_shrink_0()
                    .child(error.clone()),
            );
        }

        let sb_for_drag = self.scrollbar.clone();
        let autoscroll_bind = AutoScrollBind {
            controller: self.autoscroll.clone(),
            target_key: ScrollTargetKey::ChatPopup,
            is_any_scrollbar_dragging: Rc::new(move |cx| sb_for_drag.read(cx).is_dragging()),
            is_blocked: None,
            on_before_interact: None,
            pane: None,
            scrollbar: None,
        };
        let item_count = self.buffer.items.len();
        let opts = ChatListOptions {
            id: SharedString::from(format!("chat-popup-list-{}", self.video_id)),
            show_author: self.prefs.show_author,
            show_badges: false,
            fill_height: true,
            font_size_px: self.prefs.font_size,
            tz_offset_minutes: self.tz_offset_minutes,
        };
        reconcile_chat_list_state(
            &self.list_state,
            item_count,
            &mut self.list_style_sig,
            &opts,
            lang,
        );
        let row_opts = opts.clone();
        let view_weak = cx.entity().downgrade();
        root.child(render_chat_list(
            item_count,
            &self.list_state,
            self.scrollbar.clone(),
            self.pane.clone(),
            Some(autoscroll_bind),
            opts,
            theme,
            lang,
            move |ix, _win, cx| {
                let Some(entity) = view_weak.upgrade() else {
                    return div().into_any_element();
                };
                let Some(item) = entity.read(cx).buffer.items.get(ix) else {
                    return div().into_any_element();
                };
                render_chat_item(item, &row_opts, theme, lang)
            },
            cx,
        ))
        .child(autoscroll_overlay(self.autoscroll.clone(), theme))
    }
}

fn save_popup_geometry_sync(
    db: &Db,
    tracker: &PopupGeomTracker,
    writer: &OrderedSettingWriter,
    force: bool,
) {
    let Some(value) = tracker.take_pending(force) else {
        return;
    };
    if let Err(e) = writer.write_final_sync(|| db.setting_set(SETTING_CHAT_POPUP_GEOMETRY, &value))
    {
        tracing::warn!(error = %e, "chat.popup_geometry の保存に失敗");
    }
}

/// `ChatPopupView` 受信ループ（`this.update_in` 手前）の事前フィルタ（`GPUI-OPT-14`）。
///
/// 他窓・他動画の 4 Hz `player://state` や無関係イベントによる不要起床を完全遮断しつつ、
/// 親インスタンスの `videoId` 遷移時のみ `"player://state"` を通過させて `can_return` ボタンを同期維持する。
struct ChatPopupEventFilter {
    my_video_id: String,
    my_instance_id: u32,
    last_owner_video_id: Option<String>,
}

impl ChatPopupEventFilter {
    fn new(my_video_id: String, my_instance_id: u32, last_owner_video_id: Option<String>) -> Self {
        Self {
            my_video_id,
            my_instance_id,
            last_owner_video_id,
        }
    }

    fn on_lagged(&mut self) {
        self.last_owner_video_id = None;
    }

    fn should_forward(&mut self, ev: &AppEvent) -> bool {
        match ev {
            AppEvent::PlayerState(st) => {
                if st.instance_id != self.my_instance_id {
                    return false;
                }
                if self.last_owner_video_id.as_deref() == Some(st.video_id.as_str()) {
                    return false;
                }
                self.last_owner_video_id = Some(st.video_id.clone());
                true
            }
            AppEvent::PlayerEnded(e) => {
                if e.instance_id == self.my_instance_id {
                    self.last_owner_video_id = None;
                    true
                } else {
                    false
                }
            }
            AppEvent::PlayerClosed { instance_id } => {
                if *instance_id == self.my_instance_id {
                    self.last_owner_video_id = None;
                    true
                } else {
                    false
                }
            }
            AppEvent::PlayerMediaAction { .. } | AppEvent::PlayerWindowAction { .. } => false,
            AppEvent::ChatStatus(st) => st.video_id.as_deref() == Some(self.my_video_id.as_str()),
            AppEvent::ChatReset(rst) => rst.video_id == self.my_video_id,
            AppEvent::ChatMessage(evs) => evs.iter().any(|e| e.video_id == self.my_video_id),
            AppEvent::SettingsChanged(ev) => matches!(
                ev.key.as_str(),
                SETTING_CHAT_POPUP_SHOW_AUTHOR
                    | SETTING_CHAT_POPUP_FONT_SIZE
                    | SETTING_CHAT_POPUP_OPACITY
                    | SETTING_CHAT_POPUP_ONTOP
                    | SETTING_UI_THEME
                    | SETTING_UI_LANGUAGE
                    | SETTING_UI_FONT_FAMILY
                    | SETTING_CHAT_POPUP_GEOMETRY
            ),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use ytb_core::model::{
        ChatKind, ChatReset, ChatStatus, FeedNewItems, LiveWaitChanged, PlayStatus, PlayerEnded,
        PlayerState, SegmentsPayload,
    };

    use super::*;

    fn player_state_ev(instance_id: u32, video_id: &str, position: f64) -> AppEvent {
        AppEvent::PlayerState(PlayerState {
            instance_id,
            video_id: video_id.to_string(),
            pause: false,
            position,
            duration: 300.0,
            fps: 30.0,
            state: PlayStatus::Playing,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: String::new(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "no".to_string(),
            is_live: false,
            backend: ytb_core::model::PlayerBackend::YtbPlayer,
        })
    }

    fn chat_ev(video_id: &str) -> ChatEvent {
        ChatEvent {
            item_id: "item-1".to_string(),
            video_id: video_id.to_string(),
            posted_at_usec: 0,
            author_channel_id: None,
            author_name: Some("Alice".to_string()),
            kind: ChatKind::Text,
            message: "hi".to_string(),
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        }
    }

    fn player_ended_ev(instance_id: u32) -> AppEvent {
        AppEvent::PlayerEnded(PlayerEnded {
            instance_id,
            video_id: "vid1".to_string(),
            reason: "eof".to_string(),
            continued: false,
            continued_video_id: None,
            continued_uid: None,
            armed_seq: 0,
            closed: false,
            error_kind: None,
            error_detail: None,
        })
    }

    /// GPUI-OPT-14: `player://state` が親インスタンスの `videoId` 遷移時のみ通過し、
    /// 同一動画ティックや他インスタンスの更新を遮断し、`Lagged` でリセットされることを検証する。
    #[test]
    fn gpui_opt_14_player_state_transition_and_lagged_reset() {
        let mut filter = ChatPopupEventFilter::new("vid1".into(), 7, Some("vid1".into()));

        // 親インスタンスの同一動画ティックは遮断
        assert!(!filter.should_forward(&player_state_ev(7, "vid1", 10.25)));
        // 他インスタンスの更新は動画が変わっても遮断
        assert!(!filter.should_forward(&player_state_ev(99, "vid2", 1.0)));
        // 親インスタンスが別動画へ遷移した瞬間は通過（can_return -> false 用）
        assert!(filter.should_forward(&player_state_ev(7, "vid2", 0.0)));
        // 遷移先動画の連続ティックは遮断
        assert!(!filter.should_forward(&player_state_ev(7, "vid2", 0.5)));
        // 元の動画へ戻った瞬間は再び通過（can_return -> true 復帰用）
        assert!(filter.should_forward(&player_state_ev(7, "vid1", 12.0)));
        // Lagged 発生時は last_owner_video_id がリセットされ、直後の同一動画状態も 1 回通過する
        filter.on_lagged();
        assert!(filter.should_forward(&player_state_ev(7, "vid1", 15.0)));
        assert!(!filter.should_forward(&player_state_ev(7, "vid1", 15.25)));
    }

    /// GPUI-OPT-14: chat / player 終了・閉鎖 / settings 対象キーのみ通過し、他窓・無関係イベントを遮断する。
    #[test]
    fn gpui_opt_14_filters_chat_ended_closed_settings_and_unrelated_events() {
        let mut filter = ChatPopupEventFilter::new("vid1".into(), 7, Some("vid1".into()));

        // chat://message は自動画を含む配列のみ通過
        assert!(filter.should_forward(&AppEvent::ChatMessage(vec![
            chat_ev("other"),
            chat_ev("vid1")
        ])));
        assert!(!filter.should_forward(&AppEvent::ChatMessage(vec![chat_ev("other")])));

        // chat://status / chat://reset は自動画のみ通過
        assert!(filter.should_forward(&AppEvent::ChatStatus(ChatStatus {
            video_id: Some("vid1".to_string()),
            level: "info".to_string(),
            message: "ok".to_string(),
        })));
        assert!(!filter.should_forward(&AppEvent::ChatStatus(ChatStatus {
            video_id: Some("other".to_string()),
            level: "info".to_string(),
            message: "ok".to_string(),
        })));
        assert!(!filter.should_forward(&AppEvent::ChatStatus(ChatStatus {
            video_id: None,
            level: "warn".to_string(),
            message: "global".to_string(),
        })));
        assert!(filter.should_forward(&AppEvent::ChatReset(ChatReset {
            video_id: "vid1".to_string(),
        })));
        assert!(!filter.should_forward(&AppEvent::ChatReset(ChatReset {
            video_id: "other".to_string(),
        })));

        // player://ended / player://closed は親インスタンスのみ通過し last_owner_video_id をリセット
        assert!(!filter.should_forward(&player_ended_ev(8)));
        assert!(filter.should_forward(&player_ended_ev(7)));
        assert!(filter.should_forward(&player_state_ev(7, "vid1", 0.0)));
        assert!(!filter.should_forward(&AppEvent::PlayerClosed { instance_id: 8 }));
        assert!(filter.should_forward(&AppEvent::PlayerClosed { instance_id: 7 }));

        // settings://changed は対象キーのみ通過
        for key in [
            SETTING_CHAT_POPUP_SHOW_AUTHOR,
            SETTING_CHAT_POPUP_FONT_SIZE,
            SETTING_CHAT_POPUP_OPACITY,
            SETTING_CHAT_POPUP_ONTOP,
            SETTING_UI_THEME,
            SETTING_UI_LANGUAGE,
            SETTING_UI_FONT_FAMILY,
            SETTING_CHAT_POPUP_GEOMETRY,
        ] {
            assert!(
                filter.should_forward(&AppEvent::SettingsChanged(SettingChanged {
                    key: key.to_string(),
                    value: "x".to_string(),
                })),
                "expected setting key {key} to pass"
            );
        }
        assert!(
            !filter.should_forward(&AppEvent::SettingsChanged(SettingChanged {
                key: "youtube.api_key".to_string(),
                value: "secret".to_string(),
            }))
        );

        // その他イベントはすべて遮断
        assert!(!filter.should_forward(&AppEvent::FeedNewItems(FeedNewItems { count: 5 })));
        assert!(
            !filter.should_forward(&AppEvent::SponsorSegments(SegmentsPayload {
                instance_id: 7,
                video_id: "vid1".to_string(),
                segments: Vec::new(),
            }))
        );
        assert!(
            !filter.should_forward(&AppEvent::LiveWaitChanged(LiveWaitChanged {
                video_id: None,
            }))
        );
        assert!(!filter.should_forward(&AppEvent::PlayerWindowAction {
            instance_id: 7,
            action: ytb_core::ports::PlayerWindowAction::Screenshot,
        }));
    }
}
