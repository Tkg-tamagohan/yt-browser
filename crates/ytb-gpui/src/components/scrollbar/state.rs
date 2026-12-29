//! スクロール対象アダプタ・対話状態・描画境界 Entity。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    div, point, px, AnyElement, App, Bounds, Context, ElementId, IntoElement, ListState, Pixels,
    Render, ScrollHandle, UniformListScrollHandle, Window,
};

use crate::logic::scrollbar::ScrollMetrics;

#[cfg(test)]
#[derive(Clone, Debug)]
pub struct MockScrollData {
    pub(super) viewport_h: f32,
    pub(super) max_scroll_y: f32,
    pub(super) scroll_top: f32,
    pub(super) available: bool,
}

/// `ScrollHandle`（通常スクロールコンテナ）・`UniformListScrollHandle`（固定高仮想リスト）・
/// `ListState`（可変高仮想リスト）を統一的に読み書きする短命アダプタ。
#[derive(Clone)]
pub enum ScrollbarSource {
    Scroll(ScrollHandle),
    Uniform(UniformListScrollHandle),
    List(ListState),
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
            Self::List(state) => {
                let bounds = state.viewport_bounds();
                let offset = state.scroll_px_offset_for_scrollbar();
                let max_offset = state.max_offset_for_scrollbar();
                let metrics = ScrollMetrics::from_gpui(
                    f32::from(bounds.size.height),
                    f32::from(offset.y),
                    f32::from(max_offset.y),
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
                let bounds = Bounds::new(
                    point(px(0.0), px(0.0)),
                    gpui::size(px(400.0), px(d.viewport_h)),
                );
                Some((bounds, metrics))
            }
        }
    }

    /// 正規化済み `ScrollMetrics` のみを返す（チャット下端追従判定などで利用）。
    #[allow(dead_code)]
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
            Self::List(state) => {
                state.set_offset_from_scrollbar(point(px(0.0), px(-clamped)));
            }
            #[cfg(test)]
            Self::Mock(cell) => {
                cell.borrow_mut().scroll_top = clamped;
            }
        }
    }

    /// スクロールバードラッグ開始を通知する（`ListState` の高さ凍結用）。
    pub(super) fn scrollbar_drag_started(&self) {
        if let Self::List(state) = self {
            state.scrollbar_drag_started();
        }
    }

    /// スクロールバードラッグ終了を通知する（`ListState` の高さ凍結解除用）。
    pub(super) fn scrollbar_drag_ended(&self) {
        if let Self::List(state) = self {
            state.scrollbar_drag_ended();
        }
    }

    /// `sync_binding` 差し替え時に現在のドラッグ状態を継続してよいかを判定する（#710）。
    ///
    /// `gpui::ListState`（0.3.0）は内部 `Rc` の同一性比較 API を公開していないため、
    /// `List` 同士は `ElementId` 一致かつ `next.is_scrollbar_dragging()` を継続条件とする。
    /// 別 `id`・未ドラッグの新規 `ListState`・別バリアントへ差し替わる場合は `false` を返し、
    /// 旧 `ListState` の高さ凍結を確実に解放させる。
    /// （同一 `id` かつ双方とも別々にドラッグ中という構成は `gpui 0.3.0` では識別不能。）
    pub(super) fn should_keep_drag_across_binding(
        &self,
        prev_id: &ElementId,
        next_id: &ElementId,
        next: &Self,
    ) -> bool {
        if prev_id != next_id {
            return false;
        }
        match (self, next) {
            (Self::List(_), Self::List(new_list)) => new_list.is_scrollbar_dragging(),
            (Self::Scroll(_), Self::Scroll(_)) | (Self::Uniform(_), Self::Uniform(_)) => true,
            (Self::List(_), _)
            | (_, Self::List(_))
            | (Self::Scroll(_), Self::Uniform(_))
            | (Self::Uniform(_), Self::Scroll(_)) => false,
            #[cfg(test)]
            (Self::Mock(a), Self::Mock(b)) => Rc::ptr_eq(a, b),
            #[cfg(test)]
            (Self::Mock(_), Self::Scroll(_) | Self::Uniform(_))
            | (Self::Scroll(_) | Self::Uniform(_), Self::Mock(_)) => false,
        }
    }
}

/// 1 スクロール領域のスクロールバー対話状態（`Render` 非実装）。
///
/// ハンドルを保持せず毎フレーム値渡しされるため、タブ切替や検索条件変更時の
/// ハンドル再生成に対して孤立参照を生じない。
#[derive(Debug)]
pub struct ScrollbarState {
    pub(super) dragging_grab_offset_y: Option<f32>,
    pub(super) hovered: bool,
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

    /// 対象ペインのアンマウント時や非スクロール化時にドラッグ状態・ホバー状態をまとめて解除する。
    pub fn reset_interaction(&mut self) -> bool {
        let mut changed = self.cancel_drag();
        changed |= self.set_hovered(false);
        changed
    }

    pub(super) fn set_hovered(&mut self, hovered: bool) -> bool {
        if self.hovered != hovered {
            self.hovered = hovered;
            true
        } else {
            false
        }
    }

    pub(super) fn begin_drag(&mut self, grab_offset_y: f32) -> bool {
        self.dragging_grab_offset_y = grab_offset_y.is_finite().then_some(grab_offset_y);
        self.dragging_grab_offset_y.is_some()
    }

    pub(super) fn local_y_from_window(&self, window_y: f32) -> Option<f32> {
        if !window_y.is_finite() {
            return None;
        }
        let (origin_y, _height) = self.track_bounds_y.get()?;
        if !origin_y.is_finite() {
            return None;
        }
        Some(window_y - origin_y)
    }

    pub(super) fn track_bounds_cell(&self) -> Rc<Cell<Option<(f32, f32)>>> {
        Rc::clone(&self.track_bounds_y)
    }
}

/// モーダル等でスクロールバー／オートスクロール操作開始を抑止すべき状態か判定するフック。
pub type ScrollbarBlockedCb = Rc<dyn Fn(&App) -> bool + 'static>;
/// スクロールバー左押下・中ボタン開始時に外クリック相当のオーバーレイ閉鎖・フォーカス解除を行う事前フック。
pub type ScrollbarPreInteractCb = Rc<dyn Fn(&mut Window, &mut App) + 'static>;

/// スクロール対象コンテンツの描画境界を独立 `Render` Entity 化するラッパビュー。
///
/// ドラッグやオートスクロールでのオフセット更新時に `window.refresh()` を使わず、
/// 対象ペインとスクロールバーのみを `cx.notify()` で再描画する。
#[derive(Default)]
pub struct ScrollablePane {
    frame_element: Option<AnyElement>,
}

impl ScrollablePane {
    pub fn new() -> Self {
        Self {
            frame_element: None,
        }
    }

    pub fn set_content(&mut self, element: impl IntoElement) {
        self.frame_element = Some(element.into_any_element());
    }
}

impl Render for ScrollablePane {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_element
            .take()
            .unwrap_or_else(|| div().into_any_element())
    }
}
