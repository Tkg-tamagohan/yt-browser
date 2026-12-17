//! 最小自社トーストコンポーネント（手動 `×` 閉鎖・単発タイマー自動消去）。
//!
//! 常時ポーリングを行わず、トースト投入時のみ単発タイマーをスケジュールするため
//! 待機時アイドル起床（`M5 == 0.0`）を阻害しない。

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, App, ClickEvent, Context, IntoElement, Render, SharedString, Window,
};

use crate::theme::Theme;

/// トースト内アクション実行時のコールバック。
pub type ToastActionCb = Rc<dyn Fn(ToastAction, &mut Window, &mut App) + 'static>;

/// トーストの重要度種別。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastKind {
    #[default]
    Info,
    Success,
    Warn,
    Danger,
}

/// トースト内アクションボタンの種別。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToastAction {
    OpenDeps,
    OpenLogs,
    OpenFolder(PathBuf),
    RestoreFavorite(ytb_core::model::FavoriteEntry),
    RestoreHistory(ytb_core::model::WatchHistory),
    RestorePlaylistItem {
        playlist_id: i64,
        entry: ytb_core::model::PlaylistEntry,
        lowered_tail_on_remove: bool,
    },
    PlayVideo(String),
}

/// 表示中の 1 件のトースト。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub message: SharedString,
    pub kind: ToastKind,
    pub action_label: Option<SharedString>,
    pub action: Option<ToastAction>,
}

/// 有界件数でトースト一覧を管理する状態コンテナ。
#[derive(Clone, Debug, Default)]
pub struct ToastQueue {
    next_id: u64,
    items: Vec<ToastItem>,
    max_items: usize,
}

impl ToastQueue {
    pub fn new(max_items: usize) -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
            max_items: max_items.max(1),
        }
    }

    /// 新しいトーストを追加し、割り当てた `id` を返す。
    pub fn push(&mut self, message: impl Into<SharedString>, kind: ToastKind) -> u64 {
        self.push_with_action(message, kind, None, None)
    }

    /// アクションボタン付きトーストを追加し、割り当てた `id` を返す。
    pub fn push_with_action(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        action_label: Option<SharedString>,
        action: Option<ToastAction>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.items.push(ToastItem {
            id,
            message: message.into(),
            kind,
            action_label,
            action,
        });
        while self.items.len() > self.max_items {
            self.items.remove(0);
        }
        id
    }

    /// 指定 `id` のトーストを除去する。除去できた場合 `true`。
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    pub fn items(&self) -> &[ToastItem] {
        &self.items
    }
}

/// トースト表示と自動消去タイマーを `ShellView` から分離する独立 `Render` Entity。
pub struct ToastOverlayView {
    queue: ToastQueue,
    theme: Theme,
    on_action: Option<ToastActionCb>,
}

impl ToastOverlayView {
    pub fn new(max_items: usize, theme: Theme, on_action: Option<ToastActionCb>) -> Self {
        Self {
            queue: ToastQueue::new(max_items),
            theme,
            on_action,
        }
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        if self.theme.kind != theme.kind {
            self.theme = theme;
            if !self.queue.items().is_empty() {
                cx.notify();
            }
        }
    }

    pub fn push_with_action(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        action_label: Option<SharedString>,
        action: Option<ToastAction>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self
            .queue
            .push_with_action(message, kind, action_label, action);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                view.dismiss(id, cx);
            });
        })
        .detach();
        cx.notify();
        id
    }

    pub fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        if self.queue.dismiss(id) {
            cx.notify();
            true
        } else {
            false
        }
    }
}

impl Render for ToastOverlayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.queue.items().is_empty() {
            return div().into_any_element();
        }
        let dismiss_entity = cx.entity().clone();
        let action_entity = cx.entity().clone();
        toast_stack(
            self.queue.items(),
            self.theme,
            move |id, _, _, cx| {
                dismiss_entity.update(cx, |this, cx| {
                    this.dismiss(id, cx);
                });
            },
            move |id, act, _, win, cx| {
                let cb = action_entity.update(cx, |this, cx| {
                    this.dismiss(id, cx);
                    this.on_action.clone()
                });
                if let Some(cb) = cb {
                    cb(act, win, cx);
                }
            },
        )
        .into_any_element()
    }
}

/// 画面右下に表示するトースト一覧オーバーレイを生成する。
pub fn toast_stack(
    items: &[ToastItem],
    theme: Theme,
    on_dismiss: impl Fn(u64, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_action: impl Fn(u64, ToastAction, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let mut stack = div()
        .absolute()
        .bottom(px(16.0))
        .right(px(16.0))
        .w(px(380.0))
        .flex()
        .flex_col()
        .gap_2();

    for item in items {
        let accent_border = match item.kind {
            ToastKind::Info => theme.accent,
            ToastKind::Success => theme.success,
            ToastKind::Warn => theme.warn,
            ToastKind::Danger => theme.danger,
        };
        let id = item.id;
        let dismiss_cb = on_dismiss.clone();
        let mut right_controls = div().flex().items_center().gap_1p5().flex_shrink_0();
        if let (Some(label), Some(act)) = (item.action_label.clone(), item.action.clone()) {
            let action_cb = on_action.clone();
            right_controls = right_controls.child(
                div()
                    .id(("ytb-toast-action", id as usize))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme.bg_inset)
                    .border_1()
                    .border_color(accent_border)
                    .text_xs()
                    .text_color(theme.fg)
                    .hover(move |s| s.bg(theme.bg_hover))
                    .active(move |s| s.bg(theme.bg_active))
                    .on_click(move |ev, win, cx| action_cb(id, act.clone(), ev, win, cx))
                    .child(label),
            );
        }
        right_controls = right_controls.child(
            div()
                .id(("ytb-toast-close", id as usize))
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .text_color(theme.fg_muted)
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |ev, win, cx| dismiss_cb(id, ev, win, cx))
                .child("×"),
        );

        stack = stack.child(
            div()
                .id(("ytb-toast", id as usize))
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.bg_panel)
                .border_1()
                .border_color(accent_border)
                .shadow_lg()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(item.message.clone()),
                )
                .child(right_controls),
        );
    }

    stack
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_queue_bounds_and_dismisses() {
        let mut q = ToastQueue::new(3);
        let id1 = q.push("a", ToastKind::Info);
        let id2 = q.push("b", ToastKind::Success);
        let id3 = q.push("c", ToastKind::Warn);
        let id4 = q.push("d", ToastKind::Danger);
        assert_eq!(q.items().len(), 3);
        assert_eq!(q.items()[0].id, id2);
        assert_eq!(q.items()[2].id, id4);
        assert!(!q.dismiss(id1));
        assert!(q.dismiss(id3));
        assert_eq!(q.items().len(), 2);
    }
}
