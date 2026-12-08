//! 全タブ共通のアプリ更新確認モーダル（Phase 4-8c / Issue #318）。
//!
//! `src/routes/+layout.svelte` の更新ダイアログに準拠し、
//! 検出バージョン本文・「後で」「更新する」ボタン・適用中表示（ボタン非表示＋閉鎖抑止）を描画する。

use std::rc::Rc;

use gpui::{div, prelude::*, AnyElement, App, FocusHandle, Window};
use ytb_core::updater::AvailableUpdate;

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{modal_overlay_closable, DismissModal};
use crate::i18n::{t, t_fmt, Language};
use crate::theme::Theme;

type UnitCb = Rc<dyn Fn(&mut Window, &mut App)>;

/// アプリ更新確認モーダルを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_update_modal(
    focus_handle: &FocusHandle,
    update: &AvailableUpdate,
    installing: bool,
    apply_disabled: bool,
    theme: Theme,
    lang: Language,
    on_dismiss: UnitCb,
    on_apply: UnitCb,
) -> AnyElement {
    let on_dismiss_action = on_dismiss.clone();
    let on_dismiss_close = on_dismiss.clone();
    let on_dismiss_later = on_dismiss;

    let mut body =
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().text_color(theme.fg).child(t_fmt(
                lang,
                "update.body",
                &[("version", update.version.as_str())],
            )));

    if installing {
        body = body.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "update.installing").to_string()),
        );
    } else {
        body = body.child(
            div()
                .flex()
                .flex_wrap()
                .justify_end()
                .gap_2()
                .pt_2()
                .child(button(
                    "update-modal-later",
                    t(lang, "update.later"),
                    ButtonVariant::Default,
                    false,
                    theme,
                    move |_, win, cx| on_dismiss_later(win, cx),
                ))
                .child(button(
                    "update-modal-apply",
                    t(lang, "update.apply"),
                    ButtonVariant::Primary,
                    apply_disabled,
                    theme,
                    move |_, win, cx| on_apply(win, cx),
                )),
        );
    }

    modal_overlay_closable(
        focus_handle,
        t(lang, "update.title"),
        t(lang, "common.close"),
        !installing,
        body.into_any_element(),
        theme,
        move |_: &DismissModal, win, cx| on_dismiss_action(win, cx),
        move |_, win, cx| on_dismiss_close(win, cx),
    )
    .into_any_element()
}
