//! 最小自社モーダルコンポーネント（フォーカストラップ・Tab 循環・可視フォーカス枠・Enter/Space 確定・ESC 閉鎖・背景暗転）。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    actions, div, prelude::*, px, AnyElement, App, FocusHandle, IntoElement, KeyBinding,
    MouseButton, SharedString, Window,
};

use crate::components::button::{button, ButtonVariant};
use crate::theme::Theme;

actions!(
    ytb_modal,
    [DismissModal, TrapTab, TrapShiftTab, ActivateModalFocus]
);

/// モーダル内アクションおよび閉じる操作の共通コールバック型。
pub type ModalActionCb = Rc<dyn Fn(&mut Window, &mut App) + 'static>;

/// モーダル内フォーカスインデックス更新コールバック型。
pub type ModalFocusIndexCb = Rc<dyn Fn(usize, &mut Window, &mut App) + 'static>;

/// モーダル内でフォーカス対象となるスロット種別。
///
/// スロット順序は「フッタアクション左から右（`0..actions.len()`）→ 右上閉じるボタン（`closable == true` 時のみ末尾 `actions.len()`）」で固定する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalFocusSlot {
    Action(usize),
    CloseButton,
}

/// モーダルフッタへ描画する構造化アクションボタン定義。
pub struct ModalAction {
    pub id: SharedString,
    pub label: SharedString,
    pub variant: ButtonVariant,
    pub disabled: bool,
    pub on_activate: ModalActionCb,
}

/// モーダル用のキーバインド（ESC 閉鎖・Tab 循環・Enter/Space 確定）を登録する。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", DismissModal, Some("YtbModal")),
        KeyBinding::new("tab", TrapTab, Some("YtbModal")),
        KeyBinding::new("shift-tab", TrapShiftTab, Some("YtbModal")),
        KeyBinding::new("enter", ActivateModalFocus, Some("YtbModal")),
        KeyBinding::new("space", ActivateModalFocus, Some("YtbModal")),
    ]);
}

/// 要求インデックスを有効なモーダル内フォーカススロットへ解決する。
///
/// 動的 `disabled` 化や `closable` 変化で要求先が無効になった場合は先頭有効スロット（安全側）へクランプし、
/// 有効スロットが 0 件（`installing` / `saving` / `busy` 等）なら `None` を返す。
pub fn resolve_modal_focus(
    requested: usize,
    action_disabled: &[bool],
    closable: bool,
) -> Option<ModalFocusSlot> {
    if requested < action_disabled.len() && !action_disabled[requested] {
        return Some(ModalFocusSlot::Action(requested));
    }
    if closable && requested == action_disabled.len() {
        return Some(ModalFocusSlot::CloseButton);
    }
    if let Some(first_enabled) = action_disabled.iter().position(|disabled| !disabled) {
        return Some(ModalFocusSlot::Action(first_enabled));
    }
    if closable {
        return Some(ModalFocusSlot::CloseButton);
    }
    None
}

/// `Tab`（`forward = true`）または `Shift+Tab`（`forward = false`）で次の有効スロットのフラットインデックスを算出する。
///
/// 有効スロットが 0 件なら `None` を返す。
pub fn step_modal_focus(
    current: usize,
    action_disabled: &[bool],
    closable: bool,
    forward: bool,
) -> Option<usize> {
    let total = action_disabled.len() + usize::from(closable);
    if total == 0 {
        return None;
    }
    let base = match resolve_modal_focus(current, action_disabled, closable)? {
        ModalFocusSlot::Action(idx) => idx,
        ModalFocusSlot::CloseButton => action_disabled.len(),
    };
    for step in 1..=total {
        let candidate = if forward {
            (base + step) % total
        } else {
            (base + total - step) % total
        };
        let is_enabled = if candidate < action_disabled.len() {
            !action_disabled[candidate]
        } else {
            closable
        };
        if is_enabled {
            return Some(candidate);
        }
    }
    None
}

/// 背景色やボタン配色と同化しない二重フォーカスリングで子要素を包む。
///
/// フォーカス有無にかかわらず `2px` パディングと `2px` 外枠を常時確保するため、
/// `Tab` 移動時に再レイアウトを起こさず、内側の `bg_panel` 分離帯＋外側の `theme.accent_bright` で高コントラストを維持する。
pub fn modal_focus_ring(
    focused: bool,
    radius_px: f32,
    theme: Theme,
    child: impl IntoElement,
) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .p(px(2.0))
        .border_2()
        .rounded(px(radius_px))
        .border_color(if focused {
            theme.accent_bright
        } else {
            gpui::transparent_black()
        })
        .child(child)
}

/// フォーカストラップと ESC 閉鎖を備えたモーダルオーバーレイ要素を生成する。
#[allow(clippy::too_many_arguments)]
pub fn modal_overlay(
    focus_handle: &FocusHandle,
    title: impl Into<SharedString>,
    close_label: impl Into<SharedString>,
    body: AnyElement,
    actions: Vec<ModalAction>,
    focused_index: usize,
    theme: Theme,
    on_focus_index_change: ModalFocusIndexCb,
    on_dismiss_action: impl Fn(&DismissModal, &mut Window, &mut App) + 'static,
    on_close: ModalActionCb,
) -> impl IntoElement {
    modal_overlay_closable(
        focus_handle,
        title,
        close_label,
        true,
        body,
        actions,
        focused_index,
        theme,
        on_focus_index_change,
        on_dismiss_action,
        on_close,
    )
}

/// 1 描画フレーム内で同期ディスパッチされる連続キー入力（`Tab` / `Shift+Tab` / `Enter` / `Space`）間で
/// 最新のフォーカスインデックスと 1 回限り発火ガードを共有する状態。
struct ModalFocusFrameState {
    current_index: Cell<usize>,
    action_disabled: Vec<bool>,
    closable: bool,
    activated: Cell<bool>,
}

impl ModalFocusFrameState {
    fn new(initial_index: usize, action_disabled: Vec<bool>, closable: bool) -> Self {
        Self {
            current_index: Cell::new(initial_index),
            action_disabled,
            closable,
            activated: Cell::new(false),
        }
    }

    fn step(&self, forward: bool) -> Option<usize> {
        let next = step_modal_focus(
            self.current_index.get(),
            &self.action_disabled,
            self.closable,
            forward,
        )?;
        self.current_index.set(next);
        Some(next)
    }

    fn try_activate(&self) -> Option<ModalFocusSlot> {
        if self.activated.replace(true) {
            return None;
        }
        resolve_modal_focus(
            self.current_index.get(),
            &self.action_disabled,
            self.closable,
        )
    }
}

/// 右上の閉じるボタン表示有無を切り替えられるモーダルオーバーレイ要素を生成する。
///
/// 更新適用中や保存処理中など途中閉鎖を抑止したいモーダルでは `closable = false` を渡す。
#[allow(clippy::too_many_arguments)]
pub fn modal_overlay_closable(
    focus_handle: &FocusHandle,
    title: impl Into<SharedString>,
    close_label: impl Into<SharedString>,
    closable: bool,
    body: AnyElement,
    actions: Vec<ModalAction>,
    focused_index: usize,
    theme: Theme,
    on_focus_index_change: ModalFocusIndexCb,
    on_dismiss_action: impl Fn(&DismissModal, &mut Window, &mut App) + 'static,
    on_close: ModalActionCb,
) -> impl IntoElement {
    let focus_for_trap = focus_handle.clone();
    let focus_for_shift_trap = focus_handle.clone();

    let action_disabled: Vec<bool> = actions.iter().map(|action| action.disabled).collect();
    let active_slot = resolve_modal_focus(focused_index, &action_disabled, closable);

    let frame_state = Rc::new(ModalFocusFrameState::new(
        focused_index,
        action_disabled,
        closable,
    ));
    let action_callbacks: Rc<Vec<ModalActionCb>> = Rc::new(
        actions
            .iter()
            .map(|action| action.on_activate.clone())
            .collect(),
    );
    let close_cb_for_activate = on_close.clone();

    let frame_state_tab = frame_state.clone();
    let on_focus_tab = on_focus_index_change.clone();
    let frame_state_shift_tab = frame_state.clone();
    let on_focus_shift_tab = on_focus_index_change;
    let frame_state_activate = frame_state;

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .flex_shrink_0()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_base()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(title.into()),
        );
    if closable {
        let close_focused = active_slot == Some(ModalFocusSlot::CloseButton);
        let on_close_click = on_close;
        header = header.child(modal_focus_ring(
            close_focused,
            6.0,
            theme,
            div()
                .id("ytb-modal-close-btn")
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(theme.bg_button)
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.fg)
                .hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |_, win, cx| on_close_click(win, cx))
                .child(close_label.into()),
        ));
    }

    let mut dialog = div()
        .id("ytb-modal-dialog")
        .w(px(440.0))
        .max_w_full()
        .max_h_full()
        .rounded_lg()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .shadow_lg()
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .child(header)
        .child(
            div()
                .id("ytb-modal-body-scroll")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .child(body),
        );

    if !actions.is_empty() {
        let mut footer = div()
            .flex()
            .flex_wrap()
            .flex_shrink_0()
            .justify_end()
            .items_center()
            .gap_1p5()
            .pt_1();
        for (idx, action) in actions.into_iter().enumerate() {
            let is_focused = active_slot == Some(ModalFocusSlot::Action(idx));
            let on_activate = action.on_activate;
            footer = footer.child(modal_focus_ring(
                is_focused,
                8.0,
                theme,
                button(
                    action.id,
                    action.label,
                    action.variant,
                    action.disabled,
                    theme,
                    move |_, win, cx| on_activate(win, cx),
                ),
            ));
        }
        dialog = dialog.child(footer);
    }

    div()
        .id("ytb-modal-backdrop")
        .absolute()
        .inset_0()
        .p_3()
        .bg(theme.overlay)
        .flex()
        .items_center()
        .justify_center()
        .key_context("YtbModal")
        .track_focus(focus_handle)
        .on_action(on_dismiss_action)
        .on_action(move |_: &TrapTab, window, cx| {
            // フォーカスがモーダル外へ抜けないようモーダル内スロットを順循環する
            if let Some(next_idx) = frame_state_tab.step(true) {
                on_focus_tab(next_idx, window, cx);
            }
            window.focus(&focus_for_trap, cx);
        })
        .on_action(move |_: &TrapShiftTab, window, cx| {
            // モーダル内スロットを逆循環する
            if let Some(next_idx) = frame_state_shift_tab.step(false) {
                on_focus_shift_tab(next_idx, window, cx);
            }
            window.focus(&focus_for_shift_trap, cx);
        })
        .on_action(move |_: &ActivateModalFocus, window, cx| {
            // 同一描画フレーム内の連続移動（Tab/Shift+Tab）結果を反映した最新スロットを 1 回だけ確定する
            if let Some(slot) = frame_state_activate.try_activate() {
                match slot {
                    ModalFocusSlot::Action(idx) => {
                        if let Some(cb) = action_callbacks.get(idx) {
                            cb(window, cx);
                        }
                    }
                    ModalFocusSlot::CloseButton if closable => {
                        close_cb_for_activate(window, cx);
                    }
                    ModalFocusSlot::CloseButton => {}
                }
            }
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(dialog)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MODAL-01: 有効ボタン N 個（1・2・3 個）＋ `closable = true` で Tab 順循環・Shift+Tab 逆循環が成立する。
    #[test]
    fn modal_01_tab_and_shift_tab_cycle_for_1_2_3_actions_with_close() {
        for n in [1usize, 2, 3] {
            let disabled = vec![false; n];
            let total = n + 1;

            // Tab 順循環（0 -> 1 -> ... -> n(Close) -> 0）
            let mut idx = 0;
            for step in 1..=total {
                let next = step_modal_focus(idx, &disabled, true, true)
                    .expect("enabled slots must advance on Tab");
                assert_eq!(next, step % total, "Tab step {step} for n={n}");
                idx = next;
            }
            assert_eq!(idx, 0);

            // Shift+Tab 逆循環（0 -> n(Close) -> ... -> 1 -> 0）
            for step in 1..=total {
                let prev = step_modal_focus(idx, &disabled, true, false)
                    .expect("enabled slots must advance on Shift+Tab");
                assert_eq!(
                    prev,
                    (total - (step % total)) % total,
                    "Shift+Tab step {step} for n={n}"
                );
                idx = prev;
            }
            assert_eq!(idx, 0);
        }
    }

    /// MODAL-02: 途中または末尾のボタンが `disabled = true` の場合にスキップして循環する（`AppUpdate` の `apply_disabled` 相当）。
    #[test]
    fn modal_02_disabled_middle_or_last_action_is_skipped() {
        // 末尾アクション無効（AppUpdate: [later=enabled, apply=disabled] + Close）
        let app_update_disabled = [false, true];
        assert_eq!(
            step_modal_focus(0, &app_update_disabled, true, true),
            Some(2)
        );
        assert_eq!(
            step_modal_focus(2, &app_update_disabled, true, true),
            Some(0)
        );
        assert_eq!(
            step_modal_focus(0, &app_update_disabled, true, false),
            Some(2)
        );
        assert_eq!(
            step_modal_focus(2, &app_update_disabled, true, false),
            Some(0)
        );

        // 途中アクション無効（[cancel=enabled, discard=disabled, save=enabled] + Close）
        let mid_disabled = [false, true, false];
        assert_eq!(step_modal_focus(0, &mid_disabled, true, true), Some(2));
        assert_eq!(step_modal_focus(2, &mid_disabled, true, true), Some(3));
        assert_eq!(step_modal_focus(3, &mid_disabled, true, true), Some(0));
        assert_eq!(step_modal_focus(2, &mid_disabled, true, false), Some(0));
    }

    /// MODAL-03: 描画間の動的 `disabled` 化や `closable` 変化時に先頭有効スロット（安全側）へクランプされる。
    #[test]
    fn modal_03_dynamic_disable_clamps_to_first_enabled_safe_slot() {
        // index 1（apply）にフォーカス中に apply_disabled = true へ変化 -> index 0（later）へクランプ
        assert_eq!(
            resolve_modal_focus(1, &[false, true], true),
            Some(ModalFocusSlot::Action(0))
        );
        // クランプ位置（0）から Tab すると CloseButton（2）へ進む
        assert_eq!(step_modal_focus(1, &[false, true], true, true), Some(2));

        // CloseButton（index 2）にフォーカス中に closable = false へ変化 -> 先頭有効スロット（0）へクランプ
        assert_eq!(
            resolve_modal_focus(2, &[false, false], false),
            Some(ModalFocusSlot::Action(0))
        );

        // 全フッタアクション無効だが closable = true -> CloseButton へフォールバック
        assert_eq!(
            resolve_modal_focus(0, &[true, true], true),
            Some(ModalFocusSlot::CloseButton)
        );
    }

    /// MODAL-04: `closable = false` かつ全アクション無効または空配列（`installing` / `saving` / `busy` 相当）で `None` を返す。
    #[test]
    fn modal_04_zero_enabled_slots_return_none() {
        // AppUpdate (installing == true): actions 空かつ closable = false
        assert_eq!(resolve_modal_focus(0, &[], false), None);
        assert_eq!(step_modal_focus(0, &[], false, true), None);
        assert_eq!(step_modal_focus(0, &[], false, false), None);

        // SettingsUnsavedLeave (saving == true): 3 ボタン全 disabled かつ closable = false
        let saving = [true, true, true];
        assert_eq!(resolve_modal_focus(0, &saving, false), None);
        assert_eq!(step_modal_focus(0, &saving, false, true), None);
        assert_eq!(step_modal_focus(0, &saving, false, false), None);

        // SettingsOpsConfirm (busy == true): 2 ボタン全 disabled かつ closable = false
        let busy = [true, true];
        assert_eq!(resolve_modal_focus(0, &busy, false), None);
        assert_eq!(step_modal_focus(0, &busy, false, true), None);
        assert_eq!(step_modal_focus(0, &busy, false, false), None);
    }

    /// MODAL-05: 全 4 モーダル相当の構成で初期インデックス `0` が安全側ボタンを解決する。
    #[test]
    fn modal_05_initial_index_zero_resolves_safe_button_for_all_four_modals() {
        let modals = [
            // (モーダル名, action_disabled, closable, 期待される先頭ボタンID)
            ("SetupWizard", vec![false], true, "setup-wizard-ok"),
            ("AppUpdate", vec![false, false], true, "update-modal-later"),
            (
                "SettingsUnsavedLeave",
                vec![false, false, false],
                true,
                "unsaved-leave-cancel",
            ),
            (
                "SettingsOpsConfirm",
                vec![false, false],
                true,
                "ops-confirm-cancel",
            ),
        ];

        for (name, action_disabled, closable, safe_id) in modals {
            let slot = resolve_modal_focus(0, &action_disabled, closable);
            assert_eq!(
                slot,
                Some(ModalFocusSlot::Action(0)),
                "{name} initial index 0 must resolve safe button {safe_id}"
            );
            // 末尾スロットは CloseButton
            let close_slot = resolve_modal_focus(action_disabled.len(), &action_disabled, closable);
            assert_eq!(
                close_slot,
                Some(ModalFocusSlot::CloseButton),
                "{name} trailing slot must resolve CloseButton"
            );
        }
    }

    /// MODAL-06: 同一描画フレーム内の連続キー入力（`Shift+Tab -> Enter`、`Tab -> Tab -> Enter`、二重 `Enter`）で
    /// 最新の移動先スロットが 1 回だけ解決され、移動前の破壊的操作が誤発火しない。
    #[test]
    fn modal_06_same_frame_rapid_key_rollover_activates_latest_slot_once() {
        // Danger ボタン（index 1）から Shift+Tab -> Enter を同一フレーム内で行うと index 0（安全側）が確定し、2 回目は抑止される
        let rollover_cancel = ModalFocusFrameState::new(1, vec![false, false], true);
        assert_eq!(rollover_cancel.step(false), Some(0));
        assert_eq!(
            rollover_cancel.try_activate(),
            Some(ModalFocusSlot::Action(0))
        );
        assert_eq!(rollover_cancel.try_activate(), None);

        // 3 ボタン構成で同一フレーム内に Tab -> Tab -> Enter すると 2 段進んだ index 2 が確定する
        let double_tab = ModalFocusFrameState::new(0, vec![false, false, false], true);
        assert_eq!(double_tab.step(true), Some(1));
        assert_eq!(double_tab.step(true), Some(2));
        assert_eq!(double_tab.try_activate(), Some(ModalFocusSlot::Action(2)));
        assert_eq!(double_tab.try_activate(), None);

        // 無効アクションをスキップして CloseButton へ進み、同一フレーム内で確定できる
        let skip_to_close = ModalFocusFrameState::new(0, vec![false, true], true);
        assert_eq!(skip_to_close.step(true), Some(2));
        assert_eq!(
            skip_to_close.try_activate(),
            Some(ModalFocusSlot::CloseButton)
        );

        // 有効 0 件では step / try_activate とも None
        let disabled_all = ModalFocusFrameState::new(0, vec![true, true], false);
        assert_eq!(disabled_all.step(true), None);
        assert_eq!(disabled_all.try_activate(), None);
    }
}
