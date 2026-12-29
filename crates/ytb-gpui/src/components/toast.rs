//! 最小自社トーストコンポーネント（手動 `×` 閉鎖・単発タイマー自動消去）。
//!
//! 常時ポーリングを行わず、トースト投入時のみ単発タイマーをスケジュールするため
//! 待機時アイドル起床（`M5 == 0.0`）を阻害しない。

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, App, ClickEvent, Context, FocusHandle, IntoElement, MouseButton, Render,
    SharedString, Window,
};

use crate::components::button::is_activate_key;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, Language};
use crate::theme::Theme;

/// トースト最大幅（px）。
pub const TOAST_MAX_WIDTH_PX: f32 = 380.0;
/// トースト左右マージン合計（px、`right(16px)` + 左側余白 `16px`）。
const TOAST_HORIZONTAL_MARGIN_PX: f32 = 32.0;

/// ビューポート幅に応じたトーストスタック幅を算出する（狭幅はみ出し防止）。
pub fn toast_stack_width(viewport_width: f32) -> f32 {
    (viewport_width - TOAST_HORIZONTAL_MARGIN_PX).clamp(160.0, TOAST_MAX_WIDTH_PX)
}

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

/// 有界件数でトースト一覧とホバー遅延消去状態を管理するコンテナ。
#[derive(Clone, Debug, Default)]
pub struct ToastQueue {
    next_id: u64,
    items: Vec<ToastItem>,
    max_items: usize,
    hovered_ids: HashSet<u64>,
    pending_expire_ids: HashSet<u64>,
}

impl ToastQueue {
    pub fn new(max_items: usize) -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
            max_items: max_items.max(1),
            hovered_ids: HashSet::new(),
            pending_expire_ids: HashSet::new(),
        }
    }

    /// 新しいトーストを追加し、割り当てた `id` を返す。
    #[cfg(test)]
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
            let evicted = self.items.remove(0);
            self.hovered_ids.remove(&evicted.id);
            self.pending_expire_ids.remove(&evicted.id);
        }
        id
    }

    /// 指定 `id` のトーストを除去する。除去できた場合 `true`。
    pub fn dismiss(&mut self, id: u64) -> bool {
        self.hovered_ids.remove(&id);
        self.pending_expire_ids.remove(&id);
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    /// 単発タイマー満了を処理する。ホバー中は削除を保留して `pending_expire_ids` へ記録し `false` を返す。
    pub fn on_timer_expired(&mut self, id: u64) -> bool {
        if !self.items.iter().any(|item| item.id == id) {
            self.hovered_ids.remove(&id);
            self.pending_expire_ids.remove(&id);
            return false;
        }
        if self.hovered_ids.contains(&id) {
            self.pending_expire_ids.insert(id);
            return false;
        }
        self.dismiss(id)
    }

    /// ホバー状態を更新する。ホバー解除時に期限到来済みであれば即座に消去して `true` を返す。
    pub fn set_hovered(&mut self, id: u64, hovered: bool) -> bool {
        if hovered {
            if self.items.iter().any(|item| item.id == id) {
                self.hovered_ids.insert(id);
            }
            false
        } else {
            self.hovered_ids.remove(&id);
            if self.pending_expire_ids.remove(&id) {
                self.dismiss(id)
            } else {
                false
            }
        }
    }

    #[cfg(test)]
    pub fn hovered_ids(&self) -> &HashSet<u64> {
        &self.hovered_ids
    }

    #[cfg(test)]
    pub fn pending_expire_ids(&self) -> &HashSet<u64> {
        &self.pending_expire_ids
    }

    pub fn items(&self) -> &[ToastItem] {
        &self.items
    }
}

/// トースト表示と自動消去タイマーを `ShellView` から分離する独立 `Render` Entity。
pub struct ToastOverlayView {
    queue: ToastQueue,
    theme: Theme,
    lang: Language,
    on_action: Option<ToastActionCb>,
}

impl ToastOverlayView {
    pub fn new(max_items: usize, theme: Theme, on_action: Option<ToastActionCb>) -> Self {
        Self {
            queue: ToastQueue::new(max_items),
            theme,
            lang: Language::Ja,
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

    pub fn set_lang(&mut self, lang: Language, cx: &mut Context<Self>) {
        if self.lang != lang {
            self.lang = lang;
            if !self.queue.items().is_empty() {
                cx.notify();
            }
        }
    }

    #[cfg(test)]
    pub fn items(&self) -> &[ToastItem] {
        self.queue.items()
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
                view.expire_from_timer(id, cx);
            });
        })
        .detach();
        cx.notify();
        id
    }

    pub fn expire_from_timer(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        if self.queue.on_timer_expired(id) {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn set_hovered(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) -> bool {
        if self.queue.set_hovered(id, hovered) {
            cx.notify();
            true
        } else {
            false
        }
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.queue.items().is_empty() {
            return div().into_any_element();
        }
        let vp_w = f32::from(window.viewport_size().width);
        let dismiss_entity = cx.entity().clone();
        let action_entity = cx.entity().clone();
        let hover_entity = cx.entity().clone();
        toast_stack_with_options(
            self.queue.items(),
            self.theme,
            self.lang,
            vp_w,
            None,
            move |id, hovered, cx| {
                hover_entity.update(cx, |this, cx| {
                    this.set_hovered(id, hovered, cx);
                });
            },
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
#[allow(dead_code)]
pub fn toast_stack(
    items: &[ToastItem],
    theme: Theme,
    on_dismiss: impl Fn(u64, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_action: impl Fn(u64, ToastAction, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    toast_stack_with_options(
        items,
        theme,
        Language::Ja,
        TOAST_MAX_WIDTH_PX + TOAST_HORIZONTAL_MARGIN_PX,
        None,
        |_, _, _| {},
        on_dismiss,
        on_action,
    )
}

/// ホバー通知・狭幅クランプ・翻訳ツールチップ・Opt-in フォーカス対応のトーストスタックを生成する。
#[allow(clippy::too_many_arguments)]
pub fn toast_stack_with_options(
    items: &[ToastItem],
    theme: Theme,
    lang: Language,
    viewport_width: f32,
    focus_handle: Option<&FocusHandle>,
    on_hover: impl Fn(u64, bool, &mut App) + Clone + 'static,
    on_dismiss: impl Fn(u64, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_action: impl Fn(u64, ToastAction, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let mut stack = div()
        .absolute()
        .bottom(px(16.0))
        .right(px(16.0))
        .w(px(toast_stack_width(viewport_width)))
        .flex()
        .flex_col()
        .gap_2();

    let close_tooltip = t(lang, "toast.close.tooltip");
    for item in items {
        let accent_border = match item.kind {
            ToastKind::Info => theme.accent,
            ToastKind::Success => theme.success,
            ToastKind::Warn => theme.warn,
            ToastKind::Danger => theme.danger,
        };
        let id = item.id;
        let dismiss_cb = on_dismiss.clone();
        let hover_cb = on_hover.clone();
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
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |ev, win, cx| action_cb(id, act.clone(), ev, win, cx))
                    .child(label),
            );
        }
        let close_btn = div()
            .id(("ytb-toast-close", id as usize))
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .border_1()
            .border_color(gpui::transparent_black())
            .text_xs()
            .text_color(theme.fg_muted)
            .tooltip(text_tooltip(close_tooltip, theme))
            .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
            .active(move |s| s.bg(theme.bg_active))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |ev, win, cx| dismiss_cb(id, ev, win, cx))
            .child("×");
        let close_btn = if let Some(fh) = focus_handle {
            let dismiss_key = on_dismiss.clone();
            close_btn
                .track_focus(fh)
                .focus(move |s| s.border_color(theme.accent_bright))
                .on_key_down(move |ev, win, cx| {
                    if is_activate_key(ev.keystroke.key.as_str()) {
                        cx.stop_propagation();
                        dismiss_key(id, &ClickEvent::default(), win, cx);
                    }
                })
        } else {
            close_btn
        };
        right_controls = right_controls.child(close_btn);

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
                .hover_listener_mode(gpui::HoverListenerMode::InputModalityIndependent)
                .on_hover(move |hovered, _, cx| {
                    hover_cb(id, *hovered, cx);
                })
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

    /// TOAST-HOVER-01: ホバー中は期限満了を保留し、解除時に即時除去する。狭幅クランプと閉鎖時クリーンアップも検証する。
    #[test]
    fn toast_hover_01_defers_expire_until_unhover_and_clamps_width() {
        let mut q = ToastQueue::new(2);
        let id1 = q.push("first", ToastKind::Info);
        let id2 = q.push("second", ToastKind::Warn);

        // id1 はホバー中にタイマー満了 -> pending_expire_ids へ保留され残る
        assert!(!q.set_hovered(id1, true));
        assert!(q.hovered_ids().contains(&id1));
        assert!(!q.on_timer_expired(id1));
        assert!(q.pending_expire_ids().contains(&id1));
        assert_eq!(q.items().len(), 2);

        // ホバー解除で即時消去され両集合もクリア
        assert!(q.set_hovered(id1, false));
        assert!(!q.hovered_ids().contains(&id1));
        assert!(!q.pending_expire_ids().contains(&id1));
        assert_eq!(q.items().len(), 1);
        assert_eq!(q.items()[0].id, id2);

        // 非ホバー時のタイマー満了は即座に消去
        assert!(q.on_timer_expired(id2));
        assert!(q.items().is_empty());

        // 手動 dismiss と上限退避で hovered / pending 集合がリークしない
        let id3 = q.push("third", ToastKind::Success);
        q.set_hovered(id3, true);
        q.on_timer_expired(id3);
        assert!(q.dismiss(id3));
        assert!(q.hovered_ids().is_empty());
        assert!(q.pending_expire_ids().is_empty());

        let id4 = q.push("fourth", ToastKind::Info);
        q.set_hovered(id4, true);
        q.on_timer_expired(id4);
        let _id5 = q.push("fifth", ToastKind::Info);
        let _id6 = q.push("sixth", ToastKind::Info);
        assert!(!q.hovered_ids().contains(&id4));
        assert!(!q.pending_expire_ids().contains(&id4));

        // 狭幅クランプ
        assert_eq!(toast_stack_width(1280.0), 380.0);
        assert_eq!(toast_stack_width(600.0), 380.0);
        assert_eq!(toast_stack_width(360.0), 328.0);
        assert_eq!(toast_stack_width(180.0), 160.0);
    }
}
