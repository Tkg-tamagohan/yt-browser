//! 共通スクロールアダプタおよびホバー展開型垂直スクロールバー。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::logic::scrollbar`・`crate::theme::Theme`・
//! `gpui` のみに依存する。`ScrollbarState` は `Render` 非実装の状態専用 `Entity` とし、
//! ホバー・ドラッグによる更新は `ShellView::render` を誘発しない `window.refresh()` で
//! `canvas::paint` のみを再駆動する。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    canvas, div, fill, point, prelude::*, px, size, Bounds, DispatchPhase, Div, ElementId, Entity,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollHandle,
    UniformListScrollHandle,
};

use crate::logic::scrollbar::{
    compute_thumb_geometry, scroll_top_from_drag, scroll_top_from_track_click, ScrollMetrics,
    SCROLLBAR_RIGHT_MARGIN_PX, SCROLLBAR_TRACK_WIDTH_PX, THUMB_ACTIVE_WIDTH_PX,
    THUMB_IDLE_WIDTH_PX,
};
use crate::theme::Theme;

/// `ScrollHandle`（通常スクロールコンテナ）と `UniformListScrollHandle`（仮想リスト）を
/// 統一的に読み書きする短命アダプタ。
#[derive(Clone)]
pub enum ScrollbarSource {
    Scroll(ScrollHandle),
    Uniform(UniformListScrollHandle),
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
