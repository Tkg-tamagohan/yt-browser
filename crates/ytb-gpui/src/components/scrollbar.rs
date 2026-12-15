//! 共通スクロールアダプタ・ホバー展開型垂直スクロールバー・中ボタンオートスクロール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::logic::scrollbar`・`crate::theme::Theme`・
//! `gpui` のみに依存する。`ScrollbarState` および `AutoScrollController` は `Render` 非実装の
//! 状態専用 `Entity` とし、ホバー・ドラッグ・オートスクロールによる更新は `ShellView::render` を
//! 誘発しない `window.refresh()` で `canvas::paint` のみを再駆動する。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    canvas, div, fill, point, prelude::*, px, quad, size, App, BorderStyle, Bounds, DispatchPhase,
    Div, Edges, ElementId, Entity, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, ScrollHandle,
    UniformListScrollHandle, Window,
};

use crate::logic::scrollbar::{
    advance_scroll_top, autoscroll_velocity_px_per_sec, compute_thumb_geometry,
    scroll_top_from_drag, scroll_top_from_track_click, should_end_autoscroll_on_middle_release,
    ScrollMetrics, SCROLLBAR_RIGHT_MARGIN_PX, SCROLLBAR_TRACK_WIDTH_PX, THUMB_ACTIVE_WIDTH_PX,
    THUMB_IDLE_WIDTH_PX,
};
use crate::theme::Theme;

/// アンカーマーカー外径（論理 px）。
const AUTOSCROLL_ANCHOR_SIZE_PX: f32 = 24.0;
/// アンカーマーカー半径兼ウィンドウ端クランプ余白（論理 px）。
const AUTOSCROLL_ANCHOR_RADIUS_PX: f32 = AUTOSCROLL_ANCHOR_SIZE_PX * 0.5;

#[cfg(test)]
#[derive(Clone, Debug)]
pub struct MockScrollData {
    viewport_h: f32,
    max_scroll_y: f32,
    scroll_top: f32,
    available: bool,
}

/// `ScrollHandle`（通常スクロールコンテナ）と `UniformListScrollHandle`（仮想リスト）を
/// 統一的に読み書きする短命アダプタ。
#[derive(Clone)]
pub enum ScrollbarSource {
    Scroll(ScrollHandle),
    Uniform(UniformListScrollHandle),
    #[cfg(test)]
    Mock(Rc<std::cell::RefCell<MockScrollData>>),
}

impl ScrollbarSource {
    /// 現在のスクロール領域のウィンドウ論理座標 `Bounds` と正規化済み `ScrollMetrics` を取得する。
    ///
    /// `UniformListScrollHandle` は単一スコープ内で必要な値をコピーして直ちに `Ref` を解放し、
    /// `BorrowMutError` を防ぐ。
    pub fn snapshot(&self) -> Option<(Bounds<Pixels>, ScrollMetrics)> {
        match self {
            Self::Scroll(handle) => {
                let bounds = handle.bounds();
                let offset = handle.offset();
                let max_offset = handle.max_offset();
                let metrics = ScrollMetrics::from_gpui(
                    f32::from(bounds.size.height),
                    f32::from(offset.y),
                    f32::from(max_offset.y),
                )?;
                Some((bounds, metrics))
            }
            Self::Uniform(handle) => {
                let (bounds, offset, max_offset_y, viewport_h) = {
                    let state = handle.0.borrow();
                    let bounds = state.base_handle.bounds();
                    let offset = state.base_handle.offset();
                    let base_max_y = state.base_handle.max_offset().y;
                    // GPUI 0.3.0 の `ItemSize.item` は 1 アイテム高ではなく
                    // パディング内側ビューポート寸法 (`padded_bounds.size`)。
                    let item_max_y = state
                        .last_item_size
                        .map(|s| (s.contents.height - s.item.height).max(px(0.0)))
                        .unwrap_or(px(0.0));
                    let bounds_h = f32::from(bounds.size.height);
                    let viewport_h = if bounds_h.is_finite() && bounds_h > 0.0 {
                        bounds_h
                    } else {
                        state
                            .last_item_size
                            .map(|s| f32::from(s.item.height))
                            .unwrap_or(0.0)
                    };
                    (bounds, offset, base_max_y.max(item_max_y), viewport_h)
                };
                let metrics = ScrollMetrics::from_gpui(
                    viewport_h,
                    f32::from(offset.y),
                    f32::from(max_offset_y),
                )?;
                Some((bounds, metrics))
            }
            #[cfg(test)]
            Self::Mock(cell) => {
                let d = cell.borrow();
                if !d.available {
                    return None;
                }
                let metrics =
                    ScrollMetrics::from_gpui(d.viewport_h, -d.scroll_top, d.max_scroll_y)?;
                let bounds =
                    Bounds::new(point(px(0.0), px(0.0)), size(px(400.0), px(d.viewport_h)));
                Some((bounds, metrics))
            }
        }
    }

    /// 正規化済み `ScrollMetrics` のみを返す（チャット下端追従判定などで利用）。
    pub fn metrics(&self) -> Option<ScrollMetrics> {
        self.snapshot().map(|(_, metrics)| metrics)
    }

    /// 非負の上端距離 `scroll_top` を設定する。非有限値は無視し、`0.0..=max_scroll_y` へクランプする。
    pub fn set_scroll_top(&self, scroll_top: f32) {
        if !scroll_top.is_finite() {
            return;
        }
        let Some((_, metrics)) = self.snapshot() else {
            return;
        };
        let clamped = scroll_top.clamp(0.0, metrics.max_scroll_y);
        match self {
            Self::Scroll(handle) => {
                let cur_x = handle.offset().x;
                handle.set_offset(point(cur_x, px(-clamped)));
            }
            Self::Uniform(handle) => {
                // `Ref` を解放してから `base_handle.set_offset` を呼ぶ
                let base_handle = { handle.0.borrow().base_handle.clone() };
                let cur_x = base_handle.offset().x;
                base_handle.set_offset(point(cur_x, px(-clamped)));
            }
            #[cfg(test)]
            Self::Mock(cell) => {
                cell.borrow_mut().scroll_top = clamped;
            }
        }
    }
}

/// 1 スクロール領域のスクロールバー対話状態（`Render` 非実装）。
///
/// ハンドルを保持せず毎フレーム値渡しされるため、タブ切替や検索条件変更時の
/// ハンドル再生成に対して孤立参照を生じない。
#[derive(Debug)]
pub struct ScrollbarState {
    dragging_grab_offset_y: Option<f32>,
    hovered: bool,
    /// スクロールバーオーバーレイコンテナ上端のウィンドウ論理座標 `(origin_y, height)`（パディング抜き）。
    track_bounds_y: Rc<Cell<Option<(f32, f32)>>>,
}

impl Default for ScrollbarState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollbarState {
    pub fn new() -> Self {
        Self {
            dragging_grab_offset_y: None,
            hovered: false,
            track_bounds_y: Rc::new(Cell::new(None)),
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging_grab_offset_y.is_some()
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// ドラッグ中であれば解除して `true` を返す。
    pub fn cancel_drag(&mut self) -> bool {
        self.dragging_grab_offset_y.take().is_some()
    }

    fn set_hovered(&mut self, hovered: bool) -> bool {
        if self.hovered != hovered {
            self.hovered = hovered;
            true
        } else {
            false
        }
    }

    fn begin_drag(&mut self, grab_offset_y: f32) {
        self.dragging_grab_offset_y = grab_offset_y.is_finite().then_some(grab_offset_y);
    }

    fn local_y_from_window(&self, window_y: f32) -> Option<f32> {
        if !window_y.is_finite() {
            return None;
        }
        let (origin_y, _height) = self.track_bounds_y.get()?;
        if !origin_y.is_finite() {
            return None;
        }
        Some(window_y - origin_y)
    }

    fn track_bounds_cell(&self) -> Rc<Cell<Option<(f32, f32)>>> {
        Rc::clone(&self.track_bounds_y)
    }
}

/// ホバー展開型の垂直スクロールバーオーバーレイ要素を構築する。
///
/// 親コンテナは `.relative()` とし、必ず「先にスクロール本体、後に本オーバーレイ」の順で配置する。
pub fn vertical_scrollbar_overlay(
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    state: Entity<ScrollbarState>,
    theme: Theme,
) -> impl IntoElement {
    let state_hover = state.clone();
    let state_down = state.clone();
    let source_down = source.clone();
    let state_up = state.clone();
    let state_up_out = state.clone();
    let state_paint = state.clone();
    let source_paint = source;

    let canvas_el = canvas(
        {
            let state_prepaint = state.clone();
            move |bounds, _window, cx| {
                let cell = state_prepaint.read(cx).track_bounds_cell();
                cell.set(Some((
                    f32::from(bounds.origin.y),
                    f32::from(bounds.size.height),
                )));
                bounds
            }
        },
        move |canvas_bounds, _prepaint, window, cx| {
            let (hovered, dragging_grab) = {
                let s = state_paint.read(cx);
                (s.hovered, s.dragging_grab_offset_y)
            };

            let metrics_opt = source_paint.snapshot().map(|(_, m)| m);
            let geom_opt = metrics_opt.and_then(compute_thumb_geometry);

            let Some(geom) = geom_opt else {
                // リサイズ・DPI 変更・コンテンツ減少等で非スクロール／極小領域になったらドラッグを安全解除する
                if dragging_grab.is_some() {
                    state_paint.update(cx, |s, _| {
                        s.cancel_drag();
                    });
                }
                return;
            };

            let (thumb_w, color) = if dragging_grab.is_some() {
                (THUMB_ACTIVE_WIDTH_PX, theme.accent.alpha(0.85))
            } else if hovered {
                (THUMB_ACTIVE_WIDTH_PX, theme.fg_muted.alpha(0.65))
            } else {
                (THUMB_IDLE_WIDTH_PX, theme.fg_muted.alpha(0.35))
            };

            let thumb_x = f32::from(canvas_bounds.origin.x) + f32::from(canvas_bounds.size.width)
                - SCROLLBAR_RIGHT_MARGIN_PX
                - thumb_w;
            let thumb_y = f32::from(canvas_bounds.origin.y) + geom.thumb_top;
            let thumb_bounds = Bounds::new(
                point(px(thumb_x), px(thumb_y)),
                size(px(thumb_w), px(geom.thumb_height)),
            );
            window.paint_quad(fill(thumb_bounds, color).corner_radii(px(thumb_w * 0.5)));

            // ドラッグ中のみトラック左右外追従および異常解放ガード用のウィンドウイベントを購読する
            if dragging_grab.is_some() {
                let state_move = state_paint.clone();
                let source_move = source_paint.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    if ev.pressed_button != Some(MouseButton::Left) {
                        if state_move.update(cx, |s, _| s.cancel_drag()) {
                            window.refresh();
                        }
                        return;
                    }
                    let grab_offset_y = {
                        let s = state_move.read(cx);
                        s.dragging_grab_offset_y
                    };
                    let Some(grab_offset_y) = grab_offset_y else {
                        return;
                    };
                    let Some((src_bounds, metrics)) = source_move.snapshot() else {
                        state_move.update(cx, |s, _| {
                            s.cancel_drag();
                        });
                        window.refresh();
                        return;
                    };
                    let Some(cur_geom) = compute_thumb_geometry(metrics) else {
                        state_move.update(cx, |s, _| {
                            s.cancel_drag();
                        });
                        window.refresh();
                        return;
                    };
                    let local_y = state_move
                        .read(cx)
                        .local_y_from_window(f32::from(ev.position.y))
                        .unwrap_or_else(|| {
                            f32::from(ev.position.y) - f32::from(src_bounds.origin.y)
                        });
                    if let Some(next_top) =
                        scroll_top_from_drag(local_y, grab_offset_y, cur_geom, metrics.max_scroll_y)
                    {
                        source_move.set_scroll_top(next_top);
                        window.refresh();
                    }
                });

                let state_win_up = state_paint.clone();
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                        return;
                    }
                    if state_win_up.update(cx, |s, _| s.cancel_drag()) {
                        window.refresh();
                    }
                });
            }
        },
    )
    .size_full();

    div()
        .id(id)
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(SCROLLBAR_TRACK_WIDTH_PX))
        .on_hover(move |hovered: &bool, window, cx| {
            let changed = state_hover.update(cx, |s, _| s.set_hovered(*hovered));
            if changed {
                window.refresh();
            }
        })
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            let Some((src_bounds, metrics)) = source_down.snapshot() else {
                // 非スクロール時はイベント完全透過
                return;
            };
            let Some(geom) = compute_thumb_geometry(metrics) else {
                return;
            };
            let local_y = state_down
                .read(cx)
                .local_y_from_window(f32::from(ev.position.y))
                .unwrap_or_else(|| f32::from(ev.position.y) - f32::from(src_bounds.origin.y));

            cx.stop_propagation();

            if geom.contains_y(local_y) {
                let grab_offset_y = local_y - geom.thumb_top;
                state_down.update(cx, |s, _| s.begin_drag(grab_offset_y));
                window.refresh();
            } else if let Some((new_scroll_top, grab_offset_y)) =
                scroll_top_from_track_click(local_y, geom, metrics.max_scroll_y)
            {
                source_down.set_scroll_top(new_scroll_top);
                state_down.update(cx, |s, _| s.begin_drag(grab_offset_y));
                window.refresh();
            }
        })
        .on_mouse_up(MouseButton::Left, move |_, window, cx| {
            if state_up.update(cx, |s, _| s.cancel_drag()) {
                window.refresh();
            }
        })
        .on_mouse_up_out(MouseButton::Left, move |_, window, cx| {
            if state_up_out.update(cx, |s, _| s.cancel_drag()) {
                window.refresh();
            }
        })
        .child(canvas_el)
}

/// 残り高埋め（`flex1`）スクロールコンテナへ垂直スクロールバーを重ねるラッパ。
pub fn wrap_scroll_flex1(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    state: Entity<ScrollbarState>,
    theme: Theme,
) -> Div {
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .child(content)
        .child(vertical_scrollbar_overlay(id, source, state, theme))
}

/// 子高追従（`fit`、例: `max_h(320px)` / `max_h(240px)`）スクロールコンテナへ垂直スクロールバーを重ねるラッパ。
pub fn wrap_scroll_fit(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    state: Entity<ScrollbarState>,
    theme: Theme,
) -> Div {
    div()
        .relative()
        .w_full()
        .child(content)
        .child(vertical_scrollbar_overlay(id, source, state, theme))
}

/// 親の確定サイズへ全面フィット（`size_full`、仮想リスト用）しつつ垂直スクロールバーを重ねるラッパ。
pub fn wrap_scroll_size_full(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    state: Entity<ScrollbarState>,
    theme: Theme,
) -> Div {
    div()
        .relative()
        .size_full()
        .child(content)
        .child(vertical_scrollbar_overlay(id, source, state, theme))
}

// =============================================================================
// Phase 2: マウス中ボタンオートスクロール（AutoScrollController・Capture 制御・アンカー描画）
// =============================================================================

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

struct AutoScrollSession {
    phase: AutoScrollPhase,
    target_key: ScrollTargetKey,
    source: ScrollbarSource,
    anchor_pos: Point<Pixels>,
    cursor_pos: Point<Pixels>,
    max_drag_distance_px: f32,
    started_at: Instant,
    last_tick_at: Option<Instant>,
    frame_scheduled: bool,
}

/// ウィンドウ単位のマウス中ボタンオートスクロール状態機械（`Render` 非実装）。
pub struct AutoScrollController {
    session: Option<AutoScrollSession>,
}

impl Default for AutoScrollController {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoScrollController {
    pub fn new() -> Self {
        Self { session: None }
    }

    pub fn is_active(&self) -> bool {
        self.session.is_some()
    }

    pub fn phase(&self) -> AutoScrollPhase {
        self.session
            .as_ref()
            .map_or(AutoScrollPhase::Idle, |s| s.phase)
    }

    pub fn is_active_for(&self, key: ScrollTargetKey) -> bool {
        self.session.as_ref().is_some_and(|s| s.target_key == key)
    }

    pub fn frame_scheduled(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.frame_scheduled)
    }

    /// 中ボタン押下からオートスクロールセッションを開始する。
    ///
    /// 排他不変条件（F-06）：既にアクティブまたはいずれかのスクロールバーがドラッグ中、
    /// あるいは対象が非スクロール（`snapshot() == None`）の場合は開始せず `false` を返す。
    pub fn start(
        &mut self,
        target_key: ScrollTargetKey,
        source: ScrollbarSource,
        anchor_pos: Point<Pixels>,
        any_scrollbar_dragging: bool,
        now: Instant,
    ) -> bool {
        if self.session.is_some() || any_scrollbar_dragging {
            return false;
        }
        if !f32::from(anchor_pos.x).is_finite() || !f32::from(anchor_pos.y).is_finite() {
            return false;
        }
        if source.snapshot().is_none() {
            return false;
        }
        self.session = Some(AutoScrollSession {
            phase: AutoScrollPhase::HoldingMiddle,
            target_key,
            source,
            anchor_pos,
            cursor_pos: anchor_pos,
            max_drag_distance_px: 0.0,
            started_at: now,
            last_tick_at: None,
            frame_scheduled: false,
        });
        true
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

    /// カーソル移動を反映し、新たに `window.on_next_frame` を 1 回予約すべきなら `true` を返す。
    ///
    /// 不感帯内（`velocity == 0.0`）または既に端到達時は予約しない（アイドル起床 0 回）。
    pub fn on_mouse_move(&mut self, cursor_pos: Point<Pixels>, now: Instant) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        let cx_px = f32::from(cursor_pos.x);
        let cy_px = f32::from(cursor_pos.y);
        if !cx_px.is_finite() || !cy_px.is_finite() {
            return false;
        }
        session.cursor_pos = cursor_pos;
        let dx = cx_px - f32::from(session.anchor_pos.x);
        let dy = cy_px - f32::from(session.anchor_pos.y);
        let dist = dx.hypot(dy);
        if dist.is_finite() {
            session.max_drag_distance_px = session.max_drag_distance_px.max(dist);
        }

        let velocity = autoscroll_velocity_px_per_sec(f32::from(session.anchor_pos.y), cy_px);
        if velocity == 0.0 {
            session.last_tick_at = None;
            return false;
        }
        if session.frame_scheduled {
            return false;
        }
        let Some((_, metrics)) = session.source.snapshot() else {
            return false;
        };
        if advance_scroll_top(
            metrics.scroll_top,
            metrics.max_scroll_y,
            velocity,
            1.0 / 60.0,
        )
        .is_some()
        {
            session.last_tick_at = Some(now);
            session.frame_scheduled = true;
            true
        } else {
            session.last_tick_at = None;
            false
        }
    }

    /// `window.on_next_frame` 1 回分の進行処理を実行する。
    pub fn step_frame(&mut self, now: Instant) -> AutoScrollTickOutcome {
        let Some(session) = self.session.as_mut() else {
            return AutoScrollTickOutcome::Inactive;
        };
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
        } else {
            // 不感帯外・端未到達だが初回の極小 dt のみで未進行の場合は時刻基準を保ち次 VSync へ継続
            if session.last_tick_at.is_none() {
                session.last_tick_at = Some(now);
            }
            session.frame_scheduled = true;
            AutoScrollTickOutcome::PendingContinue
        }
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
}

/// スクロールラッパ `Div` へ `MouseButton::Middle` によるオートスクロール開始ハンドラを付与する。
pub fn attach_middle_autoscroll(
    wrapper: Div,
    source: ScrollbarSource,
    bind: AutoScrollBind,
) -> Div {
    wrapper.on_mouse_down(
        MouseButton::Middle,
        move |ev: &MouseDownEvent, window, cx| {
            let dragging = (bind.is_any_scrollbar_dragging)(cx);
            let started = bind.controller.update(cx, |ctrl, _| {
                ctrl.start(
                    bind.target_key,
                    source.clone(),
                    ev.position,
                    dragging,
                    Instant::now(),
                )
            });
            if started {
                cx.stop_propagation();
                window.refresh();
            }
        },
    )
}

fn schedule_autoscroll_frame(controller: Entity<AutoScrollController>, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        let outcome = controller.update(cx, |c, _| c.step_frame(Instant::now()));
        match outcome {
            AutoScrollTickOutcome::ScrolledContinue => {
                window.refresh();
                schedule_autoscroll_frame(controller, window);
            }
            AutoScrollTickOutcome::PendingContinue => {
                schedule_autoscroll_frame(controller, window);
            }
            AutoScrollTickOutcome::CancelledUnavailable => {
                window.refresh();
            }
            AutoScrollTickOutcome::StoppedIdle | AutoScrollTickOutcome::Inactive => {}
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

/// ルート末尾に配置するオートスクロール用 Capture イベント層＋アンカーマーカー描画要素。
///
/// 非アクティブ時は一切のリスナー登録も描画も行わない。アクティブ中のみ `DispatchPhase::Capture` で
/// 任意のマウス押下・ホイール・`Escape` キーを先取り解除＋`cx.stop_propagation()` し、
/// 子要素貫通および解除→即再開始を同時に遮断する。
pub fn autoscroll_overlay(
    controller: Entity<AutoScrollController>,
    theme: Theme,
) -> impl IntoElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |canvas_bounds, _prepaint, window, cx| {
            let Some((anchor_pos, velocity)) = controller.read(cx).anchor_and_velocity() else {
                return;
            };

            // 1) 任意のマウス押下（Left/Middle/Right）を Capture で先取り解除・消費
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |_ev: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if ctrl.update(cx, |c, _| c.cancel()) {
                        cx.stop_propagation();
                        window.refresh();
                    }
                });
            }

            // 2) ホイール操作を Capture で先取り解除・消費
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |_ev: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if ctrl.update(cx, |c, _| c.cancel()) {
                        cx.stop_propagation();
                        window.refresh();
                    }
                });
            }

            // 3) 中ボタン解放を Capture で捕捉（ウィンドウ外解放含む）
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || ev.button != MouseButton::Middle {
                        return;
                    }
                    if ctrl.update(cx, |c, _| c.on_middle_up(Instant::now())) {
                        cx.stop_propagation();
                        window.refresh();
                    }
                });
            }

            // 4) マウス移動を Capture で捕捉（不感帯外・端未到達時のみ 1 回 on_next_frame を予約）
            {
                let ctrl = controller.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let (should_schedule, dir_changed) = ctrl.update(cx, |c, _| {
                        let prev_dir = c.anchor_and_velocity().map(|(_, v)| v.partial_cmp(&0.0));
                        let schedule = c.on_mouse_move(ev.position, Instant::now());
                        let next_dir = c.anchor_and_velocity().map(|(_, v)| v.partial_cmp(&0.0));
                        (schedule, prev_dir != next_dir)
                    });
                    if should_schedule {
                        schedule_autoscroll_frame(ctrl.clone(), window);
                    }
                    if dir_changed {
                        window.refresh();
                    }
                });
            }

            // 5) Escape キーを Capture で最優先解除・消費
            {
                let ctrl = controller.clone();
                window.on_key_event(move |ev: &KeyDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
                        && ctrl.update(cx, |c, _| c.cancel())
                    {
                        cx.stop_propagation();
                        window.refresh();
                    }
                });
            }

            // 6) アンカーマーカー描画（24x24 円形、`theme.bg_panel` 背景、`theme.accent` 1px 枠、上下方向インジケータ）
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use super::*;

    fn mock_source(
        viewport_h: f32,
        max_scroll_y: f32,
        scroll_top: f32,
    ) -> (ScrollbarSource, Rc<RefCell<MockScrollData>>) {
        let cell = Rc::new(RefCell::new(MockScrollData {
            viewport_h,
            max_scroll_y,
            scroll_top,
            available: true,
        }));
        (ScrollbarSource::Mock(Rc::clone(&cell)), cell)
    }

    #[test]
    fn as_sm_01_exclusivity_guards_drag_active_and_non_scrollable() {
        let now = Instant::now();
        let (src, cell) = mock_source(400.0, 1000.0, 0.0);
        let mut ctrl = AutoScrollController::new();

        // スクロールバードラッグ中は中ボタン開始を無視する（F-06）
        assert!(!ctrl.start(
            ScrollTargetKey::FeedList,
            src.clone(),
            point(px(100.0), px(200.0)),
            true,
            now
        ));
        assert!(!ctrl.is_active());

        // 非スクロール（max_scroll_y <= 0.5）は開始しない
        cell.borrow_mut().max_scroll_y = 0.0;
        assert!(!ctrl.start(
            ScrollTargetKey::FeedList,
            src.clone(),
            point(px(100.0), px(200.0)),
            false,
            now
        ));
        cell.borrow_mut().max_scroll_y = 1000.0;

        // 正常開始 -> HoldingMiddle、二重開始は拒否
        assert!(ctrl.start(
            ScrollTargetKey::FeedList,
            src.clone(),
            point(px(100.0), px(200.0)),
            false,
            now
        ));
        assert_eq!(ctrl.phase(), AutoScrollPhase::HoldingMiddle);
        assert!(ctrl.is_active_for(ScrollTargetKey::FeedList));
        assert!(!ctrl.is_active_for(ScrollTargetKey::SearchList));
        assert!(!ctrl.start(
            ScrollTargetKey::SearchList,
            src,
            point(px(100.0), px(200.0)),
            false,
            now
        ));
    }

    #[test]
    fn as_sm_02_middle_release_toggle_vs_hold_with_2d_euclidean_distance() {
        let t0 = Instant::now();
        let (src, _) = mock_source(400.0, 1000.0, 100.0);

        // 短押し（100 ms、移動 4 px）-> Toggled へ遷移
        let mut ctrl = AutoScrollController::new();
        assert!(ctrl.start(
            ScrollTargetKey::FeedList,
            src.clone(),
            point(px(100.0), px(200.0)),
            false,
            t0
        ));
        ctrl.on_mouse_move(point(px(103.0), px(202.0)), t0 + Duration::from_millis(50));
        assert!(ctrl.on_middle_up(t0 + Duration::from_millis(100)));
        assert_eq!(ctrl.phase(), AutoScrollPhase::Toggled);

        // 斜め 2D ユークリッド距離（dx=6, dy=6 -> 8.485 px >= 8 px）で短時間解放 -> ホールド終了
        let mut ctrl2 = AutoScrollController::new();
        assert!(ctrl2.start(
            ScrollTargetKey::FeedList,
            src.clone(),
            point(px(100.0), px(200.0)),
            false,
            t0
        ));
        ctrl2.on_mouse_move(point(px(106.0), px(206.0)), t0 + Duration::from_millis(30));
        assert!(ctrl2.on_middle_up(t0 + Duration::from_millis(80)));
        assert_eq!(ctrl2.phase(), AutoScrollPhase::Idle);

        // 時間閾値（220 ms 以上、移動 0 px）-> ホールド終了
        let mut ctrl3 = AutoScrollController::new();
        assert!(ctrl3.start(
            ScrollTargetKey::FeedList,
            src,
            point(px(100.0), px(200.0)),
            false,
            t0
        ));
        assert!(ctrl3.on_middle_up(t0 + Duration::from_millis(220)));
        assert_eq!(ctrl3.phase(), AutoScrollPhase::Idle);
    }

    #[test]
    fn as_sm_03_zero_idle_wake_in_deadzone_and_edge_resume_without_dt_spike() {
        let t0 = Instant::now();
        let (src, cell) = mock_source(400.0, 200.0, 100.0);
        let mut ctrl = AutoScrollController::new();
        assert!(ctrl.start(
            ScrollTargetKey::ChatPopup,
            src,
            point(px(200.0), px(200.0)),
            false,
            t0
        ));
        // 開始直後は frame_scheduled == false
        assert!(!ctrl.frame_scheduled());

        // 不感帯内（dy = 10 px）の移動では一切フレーム予約しない
        assert!(!ctrl.on_mouse_move(point(px(200.0), px(210.0)), t0 + Duration::from_millis(16)));
        assert!(!ctrl.frame_scheduled());

        // 不感帯外（dy = 42 px -> d = 30 px -> v = 1155 px/s）へ移動すると 1 回だけ予約
        let t1 = t0 + Duration::from_millis(100);
        assert!(ctrl.on_mouse_move(point(px(200.0), px(242.0)), t1));
        assert!(ctrl.frame_scheduled());
        // 予約済み中の連続移動では二重予約しない
        assert!(!ctrl.on_mouse_move(point(px(200.0), px(245.0)), t1 + Duration::from_millis(2)));

        // 1 フレーム進行 -> スクロール更新され継続
        let t2 = t1 + Duration::from_millis(16);
        assert_eq!(ctrl.step_frame(t2), AutoScrollTickOutcome::ScrolledContinue);
        assert!(cell.borrow().scroll_top > 100.0);
        assert!(ctrl.frame_scheduled());

        // 不感帯内へ戻ると次ステップで完全静止（frame_scheduled == false）
        let t3 = t2 + Duration::from_millis(16);
        assert!(!ctrl.on_mouse_move(point(px(200.0), px(204.0)), t3));
        assert_eq!(ctrl.step_frame(t3), AutoScrollTickOutcome::StoppedIdle);
        assert!(!ctrl.frame_scheduled());

        // 長時間（10 秒）静止した後に再開しても last_tick_at が再初期化されるため dt スパイクしない
        let before = cell.borrow().scroll_top;
        let t4 = t3 + Duration::from_secs(10);
        assert!(ctrl.on_mouse_move(point(px(200.0), px(232.0)), t4)); // d=20 -> v=700 px/s
        let t5 = t4 + Duration::from_millis(16);
        assert_eq!(ctrl.step_frame(t5), AutoScrollTickOutcome::ScrolledContinue);
        let delta = cell.borrow().scroll_top - before;
        assert!(
            delta > 5.0 && delta < 20.0,
            "16ms 相当の増分に収まること: delta={delta}"
        );
    }

    #[test]
    fn as_sm_04_stops_at_bottom_and_resumes_when_reversing_and_cancels_on_unavailable() {
        let t0 = Instant::now();
        let (src, cell) = mock_source(400.0, 200.0, 200.0);
        let mut ctrl = AutoScrollController::new();
        assert!(ctrl.start(
            ScrollTargetKey::EmbeddedChat(1),
            src,
            point(px(150.0), px(150.0)),
            false,
            t0
        ));

        // 既に下端到達済みで下方向へ動かしても予約しない
        assert!(!ctrl.on_mouse_move(point(px(150.0), px(210.0)), t0 + Duration::from_millis(16)));
        assert!(!ctrl.frame_scheduled());

        // 上方向（dy = -42 px）へ反転すると再開する
        let t1 = t0 + Duration::from_millis(32);
        assert!(ctrl.on_mouse_move(point(px(150.0), px(108.0)), t1));
        assert!(ctrl.frame_scheduled());
        assert_eq!(
            ctrl.step_frame(t1 + Duration::from_millis(16)),
            AutoScrollTickOutcome::ScrolledContinue
        );
        assert!(cell.borrow().scroll_top < 200.0);

        // snapshot() == None になったらセッション自体を強制解除
        cell.borrow_mut().available = false;
        assert_eq!(
            ctrl.step_frame(t1 + Duration::from_millis(32)),
            AutoScrollTickOutcome::CancelledUnavailable
        );
        assert!(!ctrl.is_active());
    }

    #[test]
    fn as_sm_05_clamp_anchor_center_stays_inside_window_margin() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(300.0), px(200.0)));
        assert_eq!(
            clamp_anchor_center(point(px(0.0), px(0.0)), bounds),
            (22.0, 32.0)
        );
        assert_eq!(
            clamp_anchor_center(point(px(500.0), px(500.0)), bounds),
            (298.0, 208.0)
        );
        assert_eq!(
            clamp_anchor_center(point(px(150.0), px(120.0)), bounds),
            (150.0, 120.0)
        );
    }
}
