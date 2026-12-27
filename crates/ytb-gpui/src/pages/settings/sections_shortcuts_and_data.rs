//! `/settings` のショートカット・管理（ブロック/NG）・データ運用・通知履歴・更新・離脱確認モーダル描画。

use gpui::{div, prelude::*, px, AnyElement, FocusHandle};

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{
    modal_overlay_closable, DismissModal, ModalAction, ModalFocusIndexCb,
};
use crate::components::toggle::toggle;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::settings::{SettingsChangeItem, SettingsSectionId};
use crate::logic::settings_mgmt::can_start_settings_ops;
use crate::pages::settings_mgmt::{
    render_blocked_section, render_filters_section, render_ngusers_section, render_notices_section,
    render_ops_section,
};
use crate::theme::Theme;

use super::{section_card, SettingsSectionRenderCtx, UnitCb};

pub(super) fn push_shortcuts_section(
    ctx: &SettingsSectionRenderCtx<'_>,
    cards: &mut Vec<AnyElement>,
) {
    let SettingsSectionRenderCtx {
        state,
        visible,
        busy,
        pad,
        theme,
        lang,
        cb,
        ..
    } = *ctx;
    // ---- 10. shortcuts（ショートカット） ----
    if visible.contains(&SettingsSectionId::Shortcuts) {
        let on_sc = cb.on_toggle_shortcuts.clone();
        let card = section_card(t(lang, "settings.shortcuts.title"), None, theme, pad)
            .child(toggle(
                "set-shortcuts-on",
                t(lang, "settings.shortcuts.enabled"),
                state.form.shortcuts_on,
                busy,
                theme,
                move |_, win, cx| on_sc(win, cx),
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "settings.shortcuts.enabled.desc").to_string()),
            );
        cards.push(card.into_any_element());
    }
}

pub(super) fn push_management_sections(
    ctx: &SettingsSectionRenderCtx<'_>,
    cards: &mut Vec<AnyElement>,
) {
    let SettingsSectionRenderCtx {
        state,
        visible,
        pad,
        theme,
        lang,
        mgmt_cb,
        ..
    } = *ctx;
    let mgmt_busy = !can_start_settings_ops(
        state.mgmt.ops_busy.is_active(),
        state.mgmt.ops_dialog_open,
        state.saving || state.twitch_importing_follows,
    );
    // ---- 14. blocked（ブロック中チャンネル） ----
    if visible.contains(&SettingsSectionId::Blocked) {
        cards.push(render_blocked_section(
            &state.mgmt,
            mgmt_busy,
            theme,
            pad,
            lang,
            mgmt_cb.on_unblock_channel.clone(),
        ));
    }

    // ---- 15. filters（NG フィルタ） ----
    if visible.contains(&SettingsSectionId::Filters) {
        cards.push(render_filters_section(
            &state.mgmt,
            mgmt_busy,
            theme,
            pad,
            lang,
            mgmt_cb.on_select_filter_target.clone(),
            mgmt_cb.on_select_filter_kind.clone(),
            mgmt_cb.on_add_filter.clone(),
            mgmt_cb.on_remove_filter.clone(),
        ));
    }

    // ---- 16. ngusers（NG ユーザー） ----
    if visible.contains(&SettingsSectionId::NgUsers) {
        cards.push(render_ngusers_section(
            &state.mgmt,
            mgmt_busy,
            theme,
            pad,
            lang,
            mgmt_cb.on_add_nguser.clone(),
            mgmt_cb.on_remove_filter.clone(),
        ));
    }
}

pub(super) fn push_ops_notices_update_sections(
    ctx: &SettingsSectionRenderCtx<'_>,
    cards: &mut Vec<AnyElement>,
) {
    let SettingsSectionRenderCtx {
        state,
        visible,
        notice_history,
        tz_offset_minutes,
        update_checking,
        update_installing,
        pad,
        theme,
        lang,
        cb,
        mgmt_cb,
        ..
    } = *ctx;
    // ---- 19. ops（データ入出力・診断 zip・DB 保守） ----
    if visible.contains(&SettingsSectionId::Ops) {
        cards.push(render_ops_section(
            &state.mgmt,
            state.saving || state.twitch_importing_follows,
            theme,
            pad,
            lang,
            mgmt_cb.on_ops_export.clone(),
            mgmt_cb.on_ops_import.clone(),
            mgmt_cb.on_ops_diag.clone(),
            mgmt_cb.on_ops_vacuum.clone(),
            mgmt_cb.on_ops_cleanup.clone(),
            mgmt_cb.on_ops_clear_thumb_cache.clone(),
        ));
    }

    // ---- 20. notices（通知履歴） ----
    if visible.contains(&SettingsSectionId::Notices) {
        cards.push(render_notices_section(
            notice_history,
            tz_offset_minutes,
            theme,
            pad,
            lang,
            mgmt_cb.on_clear_notices.clone(),
        ));
    }

    // ---- 21. update（アプリの更新） ----
    if visible.contains(&SettingsSectionId::Update) {
        let on_check_update = cb.on_check_update.clone();
        let update_label = if update_checking {
            t(lang, "settings.update.checking")
        } else {
            t(lang, "settings.update.check")
        };
        let card = section_card(
            t(lang, "settings.update.title"),
            Some(t(lang, "settings.update.desc").to_string().into()),
            theme,
            pad,
        )
        .child(div().pt_1().child(button(
            "set-update-check",
            update_label,
            ButtonVariant::Default,
            update_checking || update_installing,
            theme,
            move |_, win, cx| on_check_update(win, cx),
        )));
        cards.push(card.into_any_element());
    }
}

/// 未保存離脱確認モーダルを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_unsaved_leave_modal(
    focus_handle: &FocusHandle,
    changes: &[SettingsChangeItem],
    saving: bool,
    focused_index: usize,
    theme: Theme,
    lang: Language,
    on_focus_index_change: ModalFocusIndexCb,
    on_cancel: UnitCb,
    on_discard: UnitCb,
    on_save_and_leave: UnitCb,
) -> AnyElement {
    let count_str = changes.len().to_string();
    let mut summary = div()
        .id("unsaved-leave-summary")
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(180.0))
        .overflow_y_scroll();
    for item in changes {
        summary = summary.child(div().text_xs().text_color(theme.fg).child(format!(
            "[{}] {}: {} → {}",
            item.section_label, item.field_label, item.before_text, item.after_text
        )));
    }

    let on_cancel_btn = on_cancel.clone();
    let on_cancel_dismiss = on_cancel.clone();
    let on_cancel_close = on_cancel;

    let body = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.unsavedDialog.body").to_string()),
        )
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.fg)
                .child(t_fmt(
                    lang,
                    "settings.changes.count",
                    &[("count", &count_str)],
                )),
        )
        .child(summary)
        .into_any_element();

    let actions = vec![
        ModalAction {
            id: "unsaved-leave-cancel".into(),
            label: t(lang, "settings.unsavedDialog.cancel").into(),
            variant: ButtonVariant::Default,
            disabled: saving,
            on_activate: on_cancel_btn,
        },
        ModalAction {
            id: "unsaved-leave-discard".into(),
            label: t(lang, "settings.unsavedDialog.discard").into(),
            variant: ButtonVariant::Danger,
            disabled: saving,
            on_activate: on_discard,
        },
        ModalAction {
            id: "unsaved-leave-save".into(),
            label: if saving {
                t(lang, "settings.saving")
            } else {
                t(lang, "settings.unsavedDialog.save")
            }
            .into(),
            variant: ButtonVariant::Primary,
            disabled: saving,
            on_activate: on_save_and_leave,
        },
    ];

    modal_overlay_closable(
        focus_handle,
        t(lang, "settings.unsavedDialog.title"),
        t(lang, "common.close"),
        !saving,
        body,
        actions,
        focused_index,
        theme,
        on_focus_index_change,
        move |_: &DismissModal, win, cx| on_cancel_dismiss(win, cx),
        on_cancel_close,
    )
    .into_any_element()
}
