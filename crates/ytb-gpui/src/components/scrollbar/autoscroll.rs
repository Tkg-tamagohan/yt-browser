//! マウス中ボタンオートスクロール（`AutoScrollController`・Capture 制御・アンカー描画）。

use std::rc::Rc;
use std::time::Instant;

use gpui::{
    canvas, fill, point, prelude::*, px, quad, size, App, BorderStyle, Bounds, DispatchPhase, Div,
    Edges, Entity, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, WeakEntity, Window,
};

use super::overlay::VerticalScrollbarView;
use super::state::{ScrollablePane, ScrollbarBlockedCb, ScrollbarPreInteractCb, ScrollbarSource};
use crate::logic::scrollbar::{
    advance_scroll_top, autoscroll_velocity_px_per_sec, should_end_autoscroll_on_middle_release,
    AUTOSCROLL_MAX_DT_SEC,
};
use crate::theme::Theme;

/// アンカーマーカー外径（論理 px）。
const AUTOSCROLL_ANCHOR_SIZE_PX: f32 = 24.0;
/// アンカーマーカー半径兼ウィンドウ端クランプ余白（論理 px）。
const AUTOSCROLL_ANCHOR_RADIUS_PX: f32 = AUTOSCROLL_ANCHOR_SIZE_PX * 0.5;

/// オートスクロール対象スロットを一意に識別するキー。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrollTargetKey {
    FeedList,
    FeedChannels,
    SearchList,
    LibraryHistory,
    LibraryFavorites,
    LibraryWatchLater,
    LibrarySearch,
    LibraryPlaylistItems,
    SettingsBody,
    RelatedPanel(u64),
    EmbeddedChat(u32),
    ChatPopup,
    MainScroll,
    QueueItems,
    QueueWaits,
    QueueBookmarks,
    LibraryPlaylists,
    LibraryStats,
}

/// オートスクロールの現在フェーズ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoScrollPhase {
    #[cfg_attr(not(test), allow(dead_code))]
    Idle,
    HoldingMiddle,
    Toggled,
}

/// `AutoScrollController::step_frame` の 1 フレーム実行結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoScrollTickOutcome {
    /// セッション非アクティブ。
    Inactive,
    /// 不感帯内または上下端到達のため次フレーム予約を停止（アイドル起床 0 回）。
    StoppedIdle,
    /// 対象 `source.snapshot()` が `None` となったためセッションを強制解除。
    CancelledUnavailable,
    /// スクロール位置を更新し、次フレームを継続予約する。
    ScrolledContinue,
    /// 不感帯外・端未到達だが極小 `dt` で未進行のため `last_tick_at` を保ったまま次フレーム予約を継続する。
    PendingContinue,
}

/// `AutoScrollController::on_mouse_move` の処理結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoScrollMoveOutcome {
    /// セッション非アクティブ、またはカーソル座標が非有限。
    Inactive,
    /// `snapshot() == None` または中ボタン外解放検知（ホールド終了）によりセッションを解除した。
    Cancelled,
    /// セッションは継続中。新たに `on_next_frame` を予約すべき場合は `schedule_session_id = Some(id)`。
    Active {
        schedule_session_id: Option<u64>,
        needs_refresh: bool,
    },
}

pub(super) struct AutoScrollSession {
    pub(super) session_id: u64,
    phase: AutoScrollPhase,
    target_key: ScrollTargetKey,
    source: ScrollbarSource,
    pane: Option<WeakEntity<ScrollablePane>>,
    scrollbar: Option<WeakEntity<VerticalScrollbarView>>,
    anchor_pos: Point<Pixels>,
    cursor_pos: Point<Pixels>,
    max_drag_distance_px: f32,
    started_at: Instant,
    last_tick_at: Option<Instant>,
    frame_scheduled: bool,
}

/// ウィンドウ単位のマウス中ボタンオートスクロール状態機械（`Render` 非実装）。
pub struct AutoScrollController {
    pub(super) next_session_id: u64,
    pub(super) session: Option<AutoScrollSession>,
}

impl Default for AutoScrollController {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoScrollController {
    pub fn new() -> Self {
        Self {
            next_session_id: 1,
            session: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.session.is_some()
    }

    #[cfg(test)]
    pub fn phase(&self) -> AutoScrollPhase {
        self.session
            .as_ref()
            .map_or(AutoScrollPhase::Idle, |s| s.phase)
    }

    pub fn active_target(&self) -> Option<ScrollTargetKey> {
        self.session.as_ref().map(|s| s.target_key)
    }

    pub fn is_active_for(&self, key: ScrollTargetKey) -> bool {
        self.session.as_ref().is_some_and(|s| s.target_key == key)
    }

    #[cfg(test)]
    pub fn frame_scheduled(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.frame_scheduled)
    }

    /// 現在のセッションが有効な `source.snapshot()` を持つか検証し、
    /// `None` になっていればセッションを強制解除して `true` を返す。
    pub fn validate_source_or_cancel(&mut self) -> bool {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.source.snapshot().is_none())
        {
            self.session = None;
            true
        } else {
            false
        }
    }

    /// 中ボタン押下からオートスクロールセッションを開始する。
    ///
    /// 排他不変条件（F-06）：既にアクティブ、いずれかのスクロールバーがドラッグ中またはモーダル等で抑止中
    /// （`blocked == true`）、あるいは対象が非スクロール（`snapshot() == None`）の場合は
    /// `session_id` を進めず `false` を返す。
    pub fn start(
        &mut self,
        target_key: ScrollTargetKey,
        source: ScrollbarSource,
        anchor_pos: Point<Pixels>,
        blocked: bool,
        now: Instant,
    ) -> bool {
        if self.session.is_some() || blocked {
            return false;
        }
        if !f32::from(anchor_pos.x).is_finite() || !f32::from(anchor_pos.y).is_finite() {
            return false;
        }
        if source.snapshot().is_none() {
            return false;
        }
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        self.session = Some(AutoScrollSession {
            session_id,
            phase: AutoScrollPhase::HoldingMiddle,
            target_key,
            source,
            pane: None,
            scrollbar: None,
            anchor_pos,
            cursor_pos: anchor_pos,
            max_drag_distance_px: 0.0,
            started_at: now,
            last_tick_at: None,
            frame_scheduled: false,
        });
        true
    }

    pub fn set_active_targets(
        &mut self,
        pane: Option<WeakEntity<ScrollablePane>>,
        scrollbar: Option<WeakEntity<VerticalScrollbarView>>,
    ) {
        if let Some(session) = self.session.as_mut() {
            session.pane = pane;
            session.scrollbar = scrollbar;
        }
    }

    fn active_targets(
        &self,
    ) -> (
        Option<WeakEntity<ScrollablePane>>,
        Option<WeakEntity<VerticalScrollbarView>>,
    ) {
        self.session
            .as_ref()
            .map(|s| (s.pane.clone(), s.scrollbar.clone()))
            .unwrap_or((None, None))
    }

    /// アクティブセッションを即座に強制解除する。解除が発生したら `true` を返す。
    pub fn cancel(&mut self) -> bool {
        self.session.take().is_some()
    }

    /// `MouseButton::Middle` 解放時の遷移を評価する（短押し→`Toggled`、長押し／移動→終了）。
    pub fn on_middle_up(&mut self, now: Instant) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if session.phase != AutoScrollPhase::HoldingMiddle {
            return false;
        }
        let elapsed_ms = now
            .saturating_duration_since(session.started_at)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        if should_end_autoscroll_on_middle_release(elapsed_ms, session.max_drag_distance_px) {
            self.session = None;
        } else {
            session.phase = AutoScrollPhase::Toggled;
        }
        true
    }

    /// カーソル移動を反映し、`on_next_frame` 予約可否・再描画要否・解除有無を返す。
    ///
    /// - 対象 `source.snapshot()` が `None` なら即座にセッションを解除する。
    /// - `HoldingMiddle` 中に `pressed_button != Some(MouseButton::Middle)` を検知した場合は
    ///   ウィンドウ外解放・同一フレーム解放漏れガードとして `on_middle_up` を適用する。
    /// - 不感帯内（`velocity == 0.0`）または `AUTOSCROLL_MAX_DT_SEC` でも進行不能（端到達・極小速度）時は
    ///   次フレームを予約しない（アイドル起床 0 回）。
    pub fn on_mouse_move(
        &mut self,
        cursor_pos: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        now: Instant,
    ) -> AutoScrollMoveOutcome {
        let Some(session) = self.session.as_ref() else {
            return AutoScrollMoveOutcome::Inactive;
        };
        let cx_px = f32::from(cursor_pos.x);
        let cy_px = f32::from(cursor_pos.y);
        if !cx_px.is_finite() || !cy_px.is_finite() {
            return AutoScrollMoveOutcome::Inactive;
        }

        let mut needs_refresh = false;
        if session.phase == AutoScrollPhase::HoldingMiddle
            && pressed_button != Some(MouseButton::Middle)
        {
            if self.on_middle_up(now) {
                needs_refresh = true;
            }
            if self.session.is_none() {
                return AutoScrollMoveOutcome::Cancelled;
            }
        }

        let Some(session) = self.session.as_mut() else {
            return AutoScrollMoveOutcome::Cancelled;
        };
        let prev_dir = autoscroll_velocity_px_per_sec(
            f32::from(session.anchor_pos.y),
            f32::from(session.cursor_pos.y),
        )
        .partial_cmp(&0.0);

        session.cursor_pos = cursor_pos;
        let dx = cx_px - f32::from(session.anchor_pos.x);
        let dy = cy_px - f32::from(session.anchor_pos.y);
        let dist = dx.hypot(dy);
        if dist.is_finite() {
            session.max_drag_distance_px = session.max_drag_distance_px.max(dist);
        }

        let Some((_, metrics)) = session.source.snapshot() else {
            self.session = None;
            return AutoScrollMoveOutcome::Cancelled;
        };

        let velocity = autoscroll_velocity_px_per_sec(f32::from(session.anchor_pos.y), cy_px);
        let next_dir = velocity.partial_cmp(&0.0);
        needs_refresh |= prev_dir != next_dir;

        if velocity == 0.0 {
            session.last_tick_at = None;
            return AutoScrollMoveOutcome::Active {
                schedule_session_id: None,
                needs_refresh,
            };
        }
        if session.frame_scheduled {
            return AutoScrollMoveOutcome::Active {
                schedule_session_id: None,
                needs_refresh,
            };
        }
        if advance_scroll_top(
            metrics.scroll_top,
            metrics.max_scroll_y,
            velocity,
            AUTOSCROLL_MAX_DT_SEC,
        )
        .is_some()
        {
            session.last_tick_at = Some(now);
            session.frame_scheduled = true;
            AutoScrollMoveOutcome::Active {
                schedule_session_id: Some(session.session_id),
                needs_refresh,
            }
        } else {
            session.last_tick_at = None;
            AutoScrollMoveOutcome::Active {
                schedule_session_id: None,
                needs_refresh,
            }
        }
    }

    /// 指定 `expected_session_id` の `window.on_next_frame` 1 回分の進行処理を実行する。
    ///
    /// 同一フレーム内の解除→再開始で旧セッションの予約コールバックが遅延到着した場合は、
    /// 現行セッションの状態を汚さず即座に `Inactive` を返して二重ループを遮断する。
    pub fn step_frame_for(
        &mut self,
        expected_session_id: u64,
        now: Instant,
    ) -> AutoScrollTickOutcome {
        let Some(session) = self.session.as_mut() else {
            return AutoScrollTickOutcome::Inactive;
        };
        if session.session_id != expected_session_id {
            return AutoScrollTickOutcome::Inactive;
        }
        session.frame_scheduled = false;

        let Some((_, metrics)) = session.source.snapshot() else {
            self.session = None;
            return AutoScrollTickOutcome::CancelledUnavailable;
        };

        let velocity = autoscroll_velocity_px_per_sec(
            f32::from(session.anchor_pos.y),
            f32::from(session.cursor_pos.y),
        );
        if velocity == 0.0 {
            session.last_tick_at = None;
            return AutoScrollTickOutcome::StoppedIdle;
        }
        let at_edge = (velocity < 0.0 && metrics.scroll_top <= 0.01)
            || (velocity > 0.0 && (metrics.max_scroll_y - metrics.scroll_top) <= 0.01);
        if at_edge {
            session.last_tick_at = None;
            return AutoScrollTickOutcome::StoppedIdle;
        }

        let dt = session
            .last_tick_at
            .map(|t| now.saturating_duration_since(t).as_secs_f32())
            .unwrap_or(0.0);
        if let Some(next_top) =
            advance_scroll_top(metrics.scroll_top, metrics.max_scroll_y, velocity, dt)
        {
            session.last_tick_at = Some(now);
            session.source.set_scroll_top(next_top);
            session.frame_scheduled = true;
            AutoScrollTickOutcome::ScrolledContinue
        } else if dt >= AUTOSCROLL_MAX_DT_SEC
            || advance_scroll_top(
                metrics.scroll_top,
                metrics.max_scroll_y,
                velocity,
                AUTOSCROLL_MAX_DT_SEC,
            )
            .is_none()
        {
            // 最大 dt（50 ms）を掛けても 0.01 px に満たない極小速度や端到達では無限 VSync 回転を防ぎ静止する
            session.last_tick_at = None;
            AutoScrollTickOutcome::StoppedIdle
        } else {
            // 不感帯外・端未到達かつ最大 dt で進行可能だが初回の極小 dt のみで未進行の場合は次 VSync へ継続
            if session.last_tick_at.is_none() {
                session.last_tick_at = Some(now);
            }
            session.frame_scheduled = true;
            AutoScrollTickOutcome::PendingContinue
        }
    }

    /// 現行アクティブセッションに対する `step_frame`（主にテスト・直接駆動用）。
    #[cfg(test)]
    pub fn step_frame(&mut self, now: Instant) -> AutoScrollTickOutcome {
        let Some(id) = self.session.as_ref().map(|s| s.session_id) else {
            return AutoScrollTickOutcome::Inactive;
        };
        self.step_frame_for(id, now)
    }

    fn anchor_and_velocity(&self) -> Option<(Point<Pixels>, f32)> {
        let s = self.session.as_ref()?;
        let velocity =
            autoscroll_velocity_px_per_sec(f32::from(s.anchor_pos.y), f32::from(s.cursor_pos.y));
        Some((s.anchor_pos, velocity))
    }
}

/// 各スクロールスロットへ中ボタンオートスクロール開始ハンドラを配線するためのバインディング。
#[derive(Clone)]
pub struct AutoScrollBind {
    pub controller: Entity<AutoScrollController>,
    pub target_key: ScrollTargetKey,
    pub is_any_scrollbar_dragging: Rc<dyn Fn(&App) -> bool + 'static>,
    /// モーダル表示中などスクロールバー／オートスクロール開始自体を抑止すべき状態か判定するフック。
    pub is_blocked: Option<ScrollbarBlockedCb>,
    /// スクロールバー左押下・中ボタン開始時に外クリック相当のオーバーレイ閉鎖・フォーカス解除を行う事前フック。
    pub on_before_interact: Option<ScrollbarPreInteractCb>,
    pub pane: Option<WeakEntity<ScrollablePane>>,
    pub scrollbar: Option<WeakEntity<VerticalScrollbarView>>,
}

/// スクロールラッパ `Div` へ `MouseButton::Middle` によるオートスクロール開始および
/// 同一フレーム内短押し解放ハンドラを付与する。
pub fn attach_middle_autoscroll(
    wrapper: Div,
    source: ScrollbarSource,
    bind: AutoScrollBind,
) -> Div {
    let ctrl_up = bind.controller.clone();
    wrapper
        .on_mouse_down(
            MouseButton::Middle,
            move |ev: &MouseDownEvent, window, cx| {
                let blocked = (bind.is_any_scrollbar_dragging)(cx)
                    || bind.is_blocked.as_ref().is_some_and(|f| f(cx));
                let pane = bind.pane.clone();
                let scrollbar = bind.scrollbar.clone();
                let started = bind.controller.update(cx, |ctrl, cx| {
                    let ok = ctrl.start(
                        bind.target_key,
                        source.clone(),
                        ev.position,
                        blocked,
                        Instant::now(),
                    );
                    if ok {
                        ctrl.set_active_targets(pane, scrollbar);
                        cx.notify();
                    }
                    ok
                });
                if started {
                    if let Some(cb) = &bind.on_before_interact {
                        cb(window, cx);
                    }
                    cx.stop_propagation();
                }
            },
        )
        .on_mouse_up(MouseButton::Middle, move |_, _window, cx| {
            // 初回アクティブ描画より前の同一 VSync 内で短押し解放された場合も漏らさず Toggled へ遷移させる
            if ctrl_up.update(cx, |ctrl, cx| {
                if ctrl.on_middle_up(Instant::now()) {
                    cx.notify();
                    true
                } else {
                    false
                }
            }) {
                cx.stop_propagation();
            }
        })
}

fn schedule_autoscroll_frame(
    controller: Entity<AutoScrollController>,
    session_id: u64,
    window: &mut Window,
) {
    window.on_next_frame(move |window, cx| {
        let (outcome, pane, scrollbar) = controller.update(cx, |c, cx| {
            let outcome = c.step_frame_for(session_id, Instant::now());
            let (pane, scrollbar) = c.active_targets();
            match outcome {
                AutoScrollTickOutcome::ScrolledContinue
                | AutoScrollTickOutcome::CancelledUnavailable => {
                    cx.notify();
                }
                AutoScrollTickOutcome::PendingContinue
                | AutoScrollTickOutcome::StoppedIdle
                | AutoScrollTickOutcome::Inactive => {}
            }
            (outcome, pane, scrollbar)
        });
        match outcome {
            AutoScrollTickOutcome::ScrolledContinue => {
                if let Some(p) = pane.and_then(|w| w.upgrade()) {
                    p.update(cx, |_, cx| cx.notify());
                }
                if let Some(sb) = scrollbar.and_then(|w| w.upgrade()) {
                    sb.update(cx, |_, cx| cx.notify());
                }
                schedule_autoscroll_frame(controller, session_id, window);
            }
            AutoScrollTickOutcome::PendingContinue => {
                schedule_autoscroll_frame(controller, session_id, window);
            }
            AutoScrollTickOutcome::CancelledUnavailable
            | AutoScrollTickOutcome::StoppedIdle
            | AutoScrollTickOutcome::Inactive => {}
        }
    });
}

/// アンカー中心座標をキャンバス境界から半径分（`12 px`）内側へクランプする。
pub fn clamp_anchor_center(anchor: Point<Pixels>, canvas_bounds: Bounds<Pixels>) -> (f32, f32) {
    let min_x = f32::from(canvas_bounds.origin.x) + AUTOSCROLL_ANCHOR_RADIUS_PX;
    let max_x = (f32::from(canvas_bounds.origin.x) + f32::from(canvas_bounds.size.width)
        - AUTOSCROLL_ANCHOR_RADIUS_PX)
        .max(min_x);
    let min_y = f32::from(canvas_bounds.origin.y) + AUTOSCROLL_ANCHOR_RADIUS_PX;
    let max_y = (f32::from(canvas_bounds.origin.y) + f32::from(canvas_bounds.size.height)
        - AUTOSCROLL_ANCHOR_RADIUS_PX)
        .max(min_y);
    (
        f32::from(anchor.x).clamp(min_x, max_x),
        f32::from(anchor.y).clamp(min_y, max_y),
    )
}

/// ルート先頭（子要素 0 番目）に配置するオートスクロール用 Capture イベント層。
///
/// GPUI 0.3.0 の `DispatchPhase::Capture` は登録順（先頭描画要素から順）に実行されるため、
/// 本層をルート先頭へ配置することで全子要素の Capture/Bubble リスナーより確実に先発させる。
/// 非アクティブ時および `source.snapshot() == None` のフレームでは一切リスナーを登録しない。
pub fn autoscroll_capture_layer(controller: Entity<AutoScrollController>) -> impl IntoElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |_canvas_bounds, _prepaint, window, cx| {
            if controller.update(cx, |c, _| c.validate_source_or_cancel())
                || !controller.read(cx).is_active()
            {
                return;
            }

            // 1) 任意のマウス押下（Left/Middle/Right）を Capture 先頭で先取り解除・消費
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |_ev: &MouseDownEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if ctrl.update(cx, |c, cx| {
                        if c.cancel() {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    }) {
                        cx.stop_propagation();
                    }
                });
            }

            // 2) ホイール操作を Capture 先頭で先取り解除・消費
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |_ev: &ScrollEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if ctrl.update(cx, |c, cx| {
                        if c.cancel() {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    }) {
                        cx.stop_propagation();
                    }
                });
            }

            // 3) 中ボタン解放を Capture 先頭で捕捉（ウィンドウ外解放含む）
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture || ev.button != MouseButton::Middle {
                        return;
                    }
                    if ctrl.update(cx, |c, cx| {
                        if c.on_middle_up(Instant::now()) {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    }) {
                        cx.stop_propagation();
                    }
                });
            }

            // 4) マウス移動を Capture 先頭で捕捉（不感帯外・進行可能時のみ 1 回 on_next_frame を予約）
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let outcome = ctrl.update(cx, |c, cx| {
                        let outcome =
                            c.on_mouse_move(ev.position, ev.pressed_button, Instant::now());
                        match outcome {
                            AutoScrollMoveOutcome::Cancelled
                            | AutoScrollMoveOutcome::Active {
                                needs_refresh: true,
                                ..
                            } => {
                                cx.notify();
                            }
                            _ => {}
                        }
                        outcome
                    });
                    match outcome {
                        AutoScrollMoveOutcome::Cancelled => {}
                        AutoScrollMoveOutcome::Active {
                            schedule_session_id,
                            ..
                        } => {
                            if let Some(session_id) = schedule_session_id {
                                schedule_autoscroll_frame(ctrl.clone(), session_id, window);
                            }
                        }
                        AutoScrollMoveOutcome::Inactive => {}
                    }
                });
            }

            // 5) Escape キーをルート dispatch_node の先頭リスナーとして Capture 捕捉
            {
                let ctrl = controller.clone();
                window.on_key_event(move |ev: &KeyDownEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
                        && ctrl.update(cx, |c, cx| {
                            if c.cancel() {
                                cx.notify();
                                true
                            } else {
                                false
                            }
                        })
                    {
                        cx.stop_propagation();
                    }
                });
            }
        },
    )
    .absolute()
    .size_0()
}

/// ルート末尾（最前面 z-order）に配置するオートスクロールのアンカーマーカー描画要素。
///
/// 非対話の視覚層専用とし、Capture イベント登録はルート先頭の `autoscroll_capture_layer` が担う。
pub fn autoscroll_overlay(
    controller: Entity<AutoScrollController>,
    theme: Theme,
) -> impl IntoElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |canvas_bounds, _prepaint, window, cx| {
            if controller.update(cx, |c, _| c.validate_source_or_cancel()) {
                return;
            }
            let Some((anchor_pos, velocity)) = controller.read(cx).anchor_and_velocity() else {
                return;
            };

            // アンカーマーカー描画（24x24 円形、`theme.bg_panel` 背景、`theme.accent` 1px 枠、上下方向インジケータ）
            let (cx_px, cy_px) = clamp_anchor_center(anchor_pos, canvas_bounds);
            let marker_bounds = Bounds::new(
                point(
                    px(cx_px - AUTOSCROLL_ANCHOR_RADIUS_PX),
                    px(cy_px - AUTOSCROLL_ANCHOR_RADIUS_PX),
                ),
                size(px(AUTOSCROLL_ANCHOR_SIZE_PX), px(AUTOSCROLL_ANCHOR_SIZE_PX)),
            );
            window.paint_quad(quad(
                marker_bounds,
                px(AUTOSCROLL_ANCHOR_RADIUS_PX),
                theme.bg_panel,
                Edges::all(px(1.0)),
                theme.accent,
                BorderStyle::Solid,
            ));

            // 中央ドット（4x4）
            let center_dot = Bounds::new(
                point(px(cx_px - 2.0), px(cy_px - 2.0)),
                size(px(4.0), px(4.0)),
            );
            window.paint_quad(fill(center_dot, theme.accent).corner_radii(px(2.0)));

            // 上下方向インジケータ（上: cy - 7, 下: cy + 5、進行方向をアクセント色で強調）
            let up_color = if velocity < 0.0 {
                theme.accent
            } else {
                theme.fg_muted.alpha(0.75)
            };
            let down_color = if velocity > 0.0 {
                theme.accent
            } else {
                theme.fg_muted.alpha(0.75)
            };
            let up_mark = Bounds::new(
                point(px(cx_px - 3.0), px(cy_px - 7.0)),
                size(px(6.0), px(2.0)),
            );
            let down_mark = Bounds::new(
                point(px(cx_px - 3.0), px(cy_px + 5.0)),
                size(px(6.0), px(2.0)),
            );
            window.paint_quad(fill(up_mark, up_color).corner_radii(px(1.0)));
            window.paint_quad(fill(down_mark, down_color).corner_radii(px(1.0)));
        },
    )
    .absolute()
    .inset_0()
}
