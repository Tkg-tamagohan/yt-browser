//! ホバー展開型垂直スクロールバーの描画・ドラッグ対話 Entity。

use gpui::{
    canvas, div, fill, point, prelude::*, px, size, App, Bounds, Context, DispatchPhase, ElementId,
    Entity, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    WeakEntity, Window,
};

use super::state::{
    ScrollablePane, ScrollbarBlockedCb, ScrollbarPreInteractCb, ScrollbarSource, ScrollbarState,
};
use crate::logic::scrollbar::{
    compute_thumb_geometry, scroll_top_from_drag, scroll_top_from_track_click,
    SCROLLBAR_RIGHT_MARGIN_PX, SCROLLBAR_TRACK_WIDTH_PX, THUMB_ACTIVE_WIDTH_PX,
    THUMB_IDLE_WIDTH_PX,
};
use crate::theme::Theme;

#[derive(Clone)]
struct ScrollbarBinding {
    id: ElementId,
    source: ScrollbarSource,
    theme: Theme,
    is_blocked: Option<ScrollbarBlockedCb>,
    on_before_interact: Option<ScrollbarPreInteractCb>,
    pane: Option<WeakEntity<ScrollablePane>>,
}

/// ホバー展開・ドラッグ状態の視覚再描画を自己完結させる独立 `Render` スクロールバー Entity。
pub struct VerticalScrollbarView {
    pub(super) state: ScrollbarState,
    binding: Option<ScrollbarBinding>,
}

impl Default for VerticalScrollbarView {
    fn default() -> Self {
        Self::new()
    }
}

impl VerticalScrollbarView {
    pub fn new() -> Self {
        Self {
            state: ScrollbarState::new(),
            binding: None,
        }
    }

    #[allow(dead_code)]
    pub fn state(&self) -> &ScrollbarState {
        &self.state
    }

    pub fn is_dragging(&self) -> bool {
        self.state.is_dragging()
    }

    pub fn is_hovered(&self) -> bool {
        self.state.is_hovered()
    }

    /// ドラッグ中であれば解除して自身を `cx.notify()` し、`true` を返す。
    pub fn cancel_drag(&mut self, cx: &mut Context<Self>) -> bool {
        if self.state.cancel_drag() {
            if let Some(binding) = &self.binding {
                binding.source.scrollbar_drag_ended();
            }
            cx.notify();
            true
        } else {
            false
        }
    }

    /// アンマウント時等にドラッグ・ホバー状態を解除して自身を `cx.notify()` する。
    pub fn reset_interaction(&mut self, cx: &mut Context<Self>) -> bool {
        let was_dragging = self.state.is_dragging();
        if self.state.reset_interaction() {
            if was_dragging {
                if let Some(binding) = &self.binding {
                    binding.source.scrollbar_drag_ended();
                }
            }
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(super) fn sync_binding(
        &mut self,
        id: impl Into<ElementId>,
        source: ScrollbarSource,
        theme: Theme,
        is_blocked: Option<ScrollbarBlockedCb>,
        on_before_interact: Option<ScrollbarPreInteractCb>,
        pane: Option<WeakEntity<ScrollablePane>>,
    ) {
        let next_id = id.into();
        if self.state.is_dragging() {
            if let Some(prev) = &self.binding {
                if !prev
                    .source
                    .should_keep_drag_across_binding(&prev.id, &next_id, &source)
                {
                    prev.source.scrollbar_drag_ended();
                    self.state.cancel_drag();
                }
            }
        }
        self.binding = Some(ScrollbarBinding {
            id: next_id,
            source,
            theme,
            is_blocked,
            on_before_interact,
            pane,
        });
    }
}

impl Render for VerticalScrollbarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(b) = self.binding.as_ref() else {
            return div().into_any_element();
        };
        vertical_scrollbar_overlay(
            b.id.clone(),
            b.source.clone(),
            cx.entity(),
            b.theme,
            b.is_blocked.clone(),
            b.on_before_interact.clone(),
            b.pane.clone(),
        )
        .into_any_element()
    }
}

fn notify_scroll_targets(
    scrollbar: &Entity<VerticalScrollbarView>,
    pane: Option<&WeakEntity<ScrollablePane>>,
    cx: &mut App,
) {
    if let Some(p) = pane.and_then(WeakEntity::upgrade) {
        p.update(cx, |_, cx| cx.notify());
    }
    scrollbar.update(cx, |_, cx| cx.notify());
}

/// `begin_drag` の非有限値ガード成功後にのみ `source.scrollbar_drag_started()` を呼ぶ（#710）。
/// 既にドラッグ中で非有限値が渡された場合は旧ドラッグの `ListState` 高さ凍結も解放する。
pub(super) fn start_scrollbar_drag(
    state: &mut ScrollbarState,
    source: &ScrollbarSource,
    grab_offset_y: f32,
) -> bool {
    let was_dragging = state.is_dragging();
    if state.begin_drag(grab_offset_y) {
        source.scrollbar_drag_started();
        true
    } else {
        if was_dragging {
            source.scrollbar_drag_ended();
        }
        false
    }
}

/// 非スクロール／極小領域化時にドラッグ・ホバーを解除し、`ListState` の高さ凍結も解放する。
pub(super) fn reset_scrollbar_on_unavailable(
    state: &mut ScrollbarState,
    source: &ScrollbarSource,
    dragging: bool,
    hovered: bool,
) {
    if dragging {
        source.scrollbar_drag_ended();
    }
    if dragging || hovered {
        state.reset_interaction();
    }
}

/// ホバー展開型の垂直スクロールバーオーバーレイ要素を構築する。
///
/// 親コンテナは `.relative()` とし、必ず「先にスクロール本体、後に本オーバーレイ」の順で配置する。
pub fn vertical_scrollbar_overlay(
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    state: Entity<VerticalScrollbarView>,
    theme: Theme,
    is_blocked: Option<ScrollbarBlockedCb>,
    on_before_interact: Option<ScrollbarPreInteractCb>,
    pane: Option<WeakEntity<ScrollablePane>>,
) -> impl IntoElement {
    let state_hover = state.clone();
    let source_hover = source.clone();
    let blocked_hover = is_blocked.clone();
    let state_down = state.clone();
    let source_down = source.clone();
    let blocked_down = is_blocked;
    let pane_down = pane.clone();
    let state_up = state.clone();
    let state_up_out = state.clone();
    let state_paint = state.clone();
    let source_paint = source;
    let pane_paint = pane;

    let canvas_el = canvas(
        {
            let state_prepaint = state.clone();
            move |bounds, _window, cx| {
                let cell = state_prepaint.read(cx).state.track_bounds_cell();
                cell.set(Some((
                    f32::from(bounds.origin.y),
                    f32::from(bounds.size.height),
                )));
                bounds
            }
        },
        move |canvas_bounds, _prepaint, window, cx| {
            let (hovered, dragging_grab) = {
                let s = &state_paint.read(cx).state;
                (s.hovered, s.dragging_grab_offset_y)
            };

            let metrics_opt = source_paint.snapshot().map(|(_, m)| m);
            let geom_opt = metrics_opt.and_then(compute_thumb_geometry);

            let Some(geom) = geom_opt else {
                // リサイズ・DPI 変更・コンテンツ減少等で非スクロール／極小領域になったらドラッグとホバーを安全解除する
                if dragging_grab.is_some() || hovered {
                    let dragging = dragging_grab.is_some();
                    state_paint.update(cx, |s, _| {
                        reset_scrollbar_on_unavailable(
                            &mut s.state,
                            &source_paint,
                            dragging,
                            hovered,
                        );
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
                let pane_move = pane_paint.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    if ev.pressed_button != Some(MouseButton::Left) {
                        state_move.update(cx, |s, cx| {
                            s.cancel_drag(cx);
                        });
                        return;
                    }
                    let grab_offset_y = {
                        let s = &state_move.read(cx).state;
                        s.dragging_grab_offset_y
                    };
                    let Some(grab_offset_y) = grab_offset_y else {
                        return;
                    };
                    let Some((src_bounds, metrics)) = source_move.snapshot() else {
                        state_move.update(cx, |s, cx| {
                            s.cancel_drag(cx);
                        });
                        return;
                    };
                    let Some(cur_geom) = compute_thumb_geometry(metrics) else {
                        state_move.update(cx, |s, cx| {
                            s.cancel_drag(cx);
                        });
                        return;
                    };
                    let local_y = state_move
                        .read(cx)
                        .state
                        .local_y_from_window(f32::from(ev.position.y))
                        .unwrap_or_else(|| {
                            f32::from(ev.position.y) - f32::from(src_bounds.origin.y)
                        });
                    if let Some(next_top) =
                        scroll_top_from_drag(local_y, grab_offset_y, cur_geom, metrics.max_scroll_y)
                    {
                        source_move.set_scroll_top(next_top);
                        notify_scroll_targets(&state_move, pane_move.as_ref(), cx);
                    }
                });

                let state_win_up = state_paint.clone();
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                        return;
                    }
                    state_win_up.update(cx, |s, cx| {
                        s.cancel_drag(cx);
                    });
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
        .on_hover(move |hovered: &bool, _window, cx| {
            // モーダル表示中や非スクロール領域へのホバー進入では状態変更も再描画も行わない（完全透過）
            if *hovered
                && (blocked_hover.as_ref().is_some_and(|f| f(cx))
                    || source_hover
                        .snapshot()
                        .and_then(|(_, m)| compute_thumb_geometry(m))
                        .is_none())
            {
                return;
            }
            state_hover.update(cx, |s, cx| {
                if s.state.set_hovered(*hovered) {
                    cx.notify();
                }
            });
        })
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            if blocked_down.as_ref().is_some_and(|f| f(cx)) {
                return;
            }
            let Some((src_bounds, metrics)) = source_down.snapshot() else {
                // 非スクロール時はイベント完全透過
                return;
            };
            let Some(geom) = compute_thumb_geometry(metrics) else {
                return;
            };
            let local_y = state_down
                .read(cx)
                .state
                .local_y_from_window(f32::from(ev.position.y))
                .unwrap_or_else(|| f32::from(ev.position.y) - f32::from(src_bounds.origin.y));

            if let Some(cb) = &on_before_interact {
                cb(window, cx);
            }
            cx.stop_propagation();

            if geom.contains_y(local_y) {
                let grab_offset_y = local_y - geom.thumb_top;
                state_down.update(cx, |s, cx| {
                    let was_dragging = s.state.is_dragging();
                    if start_scrollbar_drag(&mut s.state, &source_down, grab_offset_y)
                        || was_dragging
                    {
                        cx.notify();
                    }
                });
            } else if let Some((new_scroll_top, grab_offset_y)) =
                scroll_top_from_track_click(local_y, geom, metrics.max_scroll_y)
            {
                source_down.set_scroll_top(new_scroll_top);
                state_down.update(cx, |s, cx| {
                    let was_dragging = s.state.is_dragging();
                    if start_scrollbar_drag(&mut s.state, &source_down, grab_offset_y)
                        || was_dragging
                    {
                        cx.notify();
                    }
                });
                if let Some(p) = pane_down.as_ref().and_then(WeakEntity::upgrade) {
                    p.update(cx, |_, cx| cx.notify());
                }
            }
        })
        .on_mouse_up(MouseButton::Left, move |_, _window, cx| {
            state_up.update(cx, |s, cx| {
                s.cancel_drag(cx);
            });
        })
        .on_mouse_up_out(MouseButton::Left, move |_, _window, cx| {
            state_up_out.update(cx, |s, cx| {
                s.cancel_drag(cx);
            });
        })
        .child(canvas_el)
}
