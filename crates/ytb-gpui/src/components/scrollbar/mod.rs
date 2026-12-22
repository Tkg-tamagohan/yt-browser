//! 共通スクロールアダプタ・ホバー展開型垂直スクロールバー・中ボタンオートスクロール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::logic::scrollbar`・`crate::theme::Theme`・
//! `gpui` のみに依存する。`VerticalScrollbarView`・`ScrollablePane`・`AutoScrollOverlayView` を
//! 独立 `Render` Entity として構成し、ホバー・ドラッグ・オートスクロールによる再描画を
//! 対象ペインとスクロールバー／オーバーレイ Entity の `cx.notify()` へ局所化して
//! 全画面キャッシュを破棄する `window.refresh()` を排除する。

mod autoscroll;
mod overlay;
mod state;
#[cfg(test)]
mod tests;

use gpui::{div, prelude::*, App, Div, ElementId, Entity, IntoElement};

use crate::theme::Theme;

pub use autoscroll::{
    attach_middle_autoscroll, autoscroll_capture_layer, autoscroll_overlay, clamp_anchor_center,
    AutoScrollBind, AutoScrollController, AutoScrollMoveOutcome, AutoScrollPhase,
    AutoScrollTickOutcome, ScrollTargetKey,
};
pub use overlay::{vertical_scrollbar_overlay, VerticalScrollbarView};
#[cfg(test)]
pub use state::MockScrollData;
pub use state::{
    ScrollablePane, ScrollbarBlockedCb, ScrollbarPreInteractCb, ScrollbarSource, ScrollbarState,
};

#[allow(clippy::too_many_arguments)]
fn wrap_scroll_with_container(
    container: Div,
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    theme: Theme,
    autoscroll: Option<AutoScrollBind>,
    cx: &mut App,
) -> Entity<ScrollablePane> {
    let is_blocked = autoscroll.as_ref().and_then(|b| b.is_blocked.clone());
    let on_before_interact = autoscroll
        .as_ref()
        .and_then(|b| b.on_before_interact.clone());
    let pane_weak = pane.downgrade();
    let sb_weak = scrollbar.downgrade();
    scrollbar.update(cx, |v, _| {
        v.sync_binding(
            id,
            source.clone(),
            theme,
            is_blocked,
            on_before_interact,
            Some(pane_weak.clone()),
        );
    });
    let wrapped = container.child(content).child(scrollbar);
    let wrapped = if let Some(mut bind) = autoscroll {
        bind.pane = Some(pane_weak);
        bind.scrollbar = Some(sb_weak);
        attach_middle_autoscroll(wrapped, source, bind)
    } else {
        wrapped
    };
    pane.update(cx, |p, _| {
        p.set_content(wrapped);
    });
    pane
}

/// 残り高埋め（`flex1`）スクロールコンテナへ垂直スクロールバーと中ボタンオートスクロールを重ねるラッパ。
#[allow(clippy::too_many_arguments)]
pub fn wrap_scroll_flex1(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    theme: Theme,
    autoscroll: Option<AutoScrollBind>,
    cx: &mut App,
) -> Entity<ScrollablePane> {
    wrap_scroll_with_container(
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col(),
        content,
        id,
        source,
        scrollbar,
        pane,
        theme,
        autoscroll,
        cx,
    )
}

/// 子高追従（`fit`、例: `max_h(320px)` / `max_h(240px)`）スクロールコンテナへ垂直スクロールバーと中ボタンオートスクロールを重ねるラッパ。
#[allow(clippy::too_many_arguments)]
pub fn wrap_scroll_fit(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    theme: Theme,
    autoscroll: Option<AutoScrollBind>,
    cx: &mut App,
) -> Entity<ScrollablePane> {
    wrap_scroll_with_container(
        div().relative().w_full(),
        content,
        id,
        source,
        scrollbar,
        pane,
        theme,
        autoscroll,
        cx,
    )
}

/// 親の確定サイズへ全面フィット（`size_full`、仮想リスト用）しつつ垂直スクロールバーと中ボタンオートスクロールを重ねるラッパ。
#[allow(clippy::too_many_arguments)]
pub fn wrap_scroll_size_full(
    content: impl IntoElement,
    id: impl Into<ElementId>,
    source: ScrollbarSource,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    theme: Theme,
    autoscroll: Option<AutoScrollBind>,
    cx: &mut App,
) -> Entity<ScrollablePane> {
    wrap_scroll_with_container(
        div().relative().size_full(),
        content,
        id,
        source,
        scrollbar,
        pane,
        theme,
        autoscroll,
        cx,
    )
}
