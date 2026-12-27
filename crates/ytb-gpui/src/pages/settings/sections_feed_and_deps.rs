//! `/settings` のフィード・カテゴリ・ライブ待機・依存コマンド・PO Token・YouTube API・診断セクション描画。

use std::path::Path;

use gpui::{div, prelude::*, px, AnyElement};
use ytb_core::deps::managed::ManagedInstallPhase;
use ytb_core::model::{TwitchConnectionState, YtApiAvailability, YtApiStatus};

use crate::components::button::{button, ButtonVariant};
use crate::components::toggle::toggle;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::deps_install::{
    format_download_progress, is_managed_tool_path, managed_tool_for_dep_name, phase_label_key,
    ManagedInstallErrorKind, ManagedToolOverride, ToolInstallState,
};
use crate::logic::format::fmt_broadcast_datetime;
use crate::logic::settings::{
    live_wait_action_label_key, should_show_ytapi_test_result, SettingsSectionId, LIVE_WAIT_ACTIONS,
};
use crate::logic::settings_mgmt::can_start_settings_ops;
use crate::pages::settings_mgmt::render_categories_section;
use crate::theme::Theme;

use super::{
    chip_select, field_block, section_card, SettingsSectionRenderCtx, StrCb, TwitchLoginPhase,
};

fn unreadable_secret_notice(
    id: &'static str,
    key: &'static str,
    disabled: bool,
    theme: Theme,
    lang: Language,
    on_discard: StrCb,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded_md()
        .bg(theme.bg_subtle)
        .border_1()
        .border_color(theme.warn)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.warn)
                .child(t(lang, "settings.deps.secretUnreadable.desc").to_string()),
        )
        .child(button(
            id,
            t(lang, "settings.deps.secretUnreadable.discard"),
            ButtonVariant::Danger,
            disabled,
            theme,
            move |_, win, cx| on_discard(key.to_string(), win, cx),
        ))
        .into_any_element()
}

fn ytapi_status_label_key(status: Option<&YtApiStatus>) -> &'static str {
    match status.map(|s| s.state) {
        Some(YtApiAvailability::Active) => "settings.deps.youtubeApiKeyStatusActive",
        Some(YtApiAvailability::KeyInvalid) => "settings.deps.youtubeApiKeyStatusKeyInvalid",
        Some(YtApiAvailability::SharedQuota) => "settings.deps.youtubeApiKeyStatusSharedQuota",
        Some(YtApiAvailability::SearchQuota) => "settings.deps.youtubeApiKeyStatusSearchQuota",
        _ => "settings.deps.youtubeApiKeyStatusUnset",
    }
}

pub(super) fn push_feed_sections(ctx: &SettingsSectionRenderCtx<'_>, cards: &mut Vec<AnyElement>) {
    let SettingsSectionRenderCtx {
        state,
        visible,
        busy,
        pad,
        theme,
        lang,
        cb,
        mgmt_cb,
        ..
    } = *ctx;
    // ---- 8. feed（フィード） ----
    if visible.contains(&SettingsSectionId::Feed) {
        let on_shorts = cb.on_toggle_feed_show_shorts.clone();
        let on_notify = cb.on_toggle_feed_notify_new.clone();
        let on_played = cb.on_toggle_feed_auto_read_played.clone();
        let card = section_card(
            t(lang, "settings.feed.title"),
            Some(t(lang, "settings.feed.desc").to_string().into()),
            theme,
            pad,
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-feed-shorts",
                    t(lang, "settings.feed.showShorts"),
                    state.form.feed_show_shorts,
                    busy,
                    theme,
                    move |_, win, cx| on_shorts(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.feed.showShorts.desc").to_string()),
                ),
        )
        .child(toggle(
            "set-feed-notify",
            t(lang, "settings.feed.notifyNew"),
            state.form.feed_notify_new,
            busy,
            theme,
            move |_, win, cx| on_notify(win, cx),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-feed-auto-read-played",
                    t(lang, "settings.feed.autoReadPlayed"),
                    state.form.feed_auto_read_played,
                    busy,
                    theme,
                    move |_, win, cx| on_played(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.feed.autoReadPlayed.desc").to_string()),
                ),
        )
        .child(field_block(
            t(lang, "settings.feed.autoReadDays"),
            Some(
                t(lang, "settings.feed.autoReadDays.desc")
                    .to_string()
                    .into(),
            ),
            div()
                .w(px(140.0))
                .child(state.feed_auto_read_days_input.clone())
                .into_any_element(),
            theme,
        ));
        cards.push(card.into_any_element());
    }

    // ---- 9. categories（カテゴリ並べ替え: 即時保存） ----
    if visible.contains(&SettingsSectionId::Categories) {
        let mgmt_busy = !can_start_settings_ops(
            state.mgmt.ops_busy.is_active(),
            state.mgmt.ops_dialog_open,
            state.saving || state.twitch_importing_follows,
        );
        cards.push(render_categories_section(
            &state.mgmt,
            mgmt_busy,
            theme,
            pad,
            lang,
            mgmt_cb.on_move_category.clone(),
        ));
    }

    // ---- 10. livewait（ライブ待機） ----
    if visible.contains(&SettingsSectionId::LiveWait) {
        let lw_opts: Vec<(String, String)> = LIVE_WAIT_ACTIONS
            .iter()
            .map(|&v| {
                (
                    v.to_string(),
                    t(lang, live_wait_action_label_key(v)).to_string(),
                )
            })
            .collect();
        let card = section_card(
            t(lang, "settings.livewait.title"),
            Some(t(lang, "settings.livewait.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.livewait.action"),
            None,
            chip_select(
                "set-livewait-action",
                &lw_opts,
                &state.form.live_wait_action,
                busy,
                theme,
                cb.on_select_live_wait_action.clone(),
            ),
            theme,
        ));
        cards.push(card.into_any_element());
    }
}

pub(super) fn push_deps_and_diag_sections(
    ctx: &SettingsSectionRenderCtx<'_>,
    cards: &mut Vec<AnyElement>,
) {
    let SettingsSectionRenderCtx {
        state,
        visible,
        deps_list,
        deps_loading,
        deps_install,
        deps_overrides,
        managed_bin_dir,
        ytdlp_updating,
        tz_offset_minutes,
        busy,
        pad,
        theme,
        lang,
        cb,
        ..
    } = *ctx;
    // ---- 17. deps（依存コマンド・PO Token・YouTube Data API キー） ----
    if visible.contains(&SettingsSectionId::Deps) {
        let on_clear_ytdlp = cb.on_clear_ytdlp_path.clone();
        let on_clear_deno = cb.on_clear_deno_path.clone();
        let on_toggle_po = cb.on_toggle_show_po_token.clone();
        let on_clear_po = cb.on_clear_po_token.clone();
        let on_toggle_api = cb.on_toggle_show_api_key.clone();
        let on_clear_api = cb.on_clear_api_key.clone();
        let on_discard_secret = cb.on_discard_unreadable_secret.clone();
        let on_test_api = cb.on_test_ytapi.clone();

        let badge_key = ytapi_status_label_key(state.ytapi_status.as_ref());
        let badge_color = match state.ytapi_status.as_ref().map(|s| s.state) {
            Some(YtApiAvailability::Active) => theme.success,
            Some(YtApiAvailability::KeyInvalid) => theme.danger,
            Some(YtApiAvailability::SharedQuota | YtApiAvailability::SearchQuota) => theme.warn,
            _ => theme.fg_muted,
        };
        let reset_ms = state.ytapi_status.as_ref().and_then(|s| match s.state {
            YtApiAvailability::SharedQuota => s.shared_reset_ms,
            YtApiAvailability::SearchQuota => s.search_reset_ms,
            _ => s.shared_reset_ms.or(s.search_reset_ms),
        });
        let reset_text = reset_ms
            .map(|ms| fmt_broadcast_datetime(ms, tz_offset_minutes))
            .filter(|s| !s.is_empty());

        let mut ytapi_status_row = div().flex().flex_wrap().items_center().gap_2().child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(theme.bg_subtle)
                .border_1()
                .border_color(badge_color)
                .text_xs()
                .text_color(badge_color)
                .child(t(lang, badge_key).to_string()),
        );
        if let Some(rt) = reset_text {
            ytapi_status_row =
                ytapi_status_row.child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "settings.deps.youtubeApiKeyResetAt",
                    &[("time", &rt)],
                )));
        }
        let test_label = if state.ytapi_testing {
            t(lang, "settings.deps.youtubeApiKeyTesting")
        } else {
            t(lang, "settings.deps.youtubeApiKeyTest")
        };
        ytapi_status_row = ytapi_status_row.child(button(
            "set-ytapi-test-btn",
            test_label,
            ButtonVariant::Default,
            busy || state.ytapi_testing || state.form.youtube_api_key.trim().is_empty(),
            theme,
            move |_, win, cx| on_test_api(win, cx),
        ));

        let mut card = section_card(t(lang, "settings.deps.title"), None, theme, pad)
            .child(field_block(
                t(lang, "settings.deps.ytdlpPath"),
                Some(t(lang, "settings.deps.ytdlpPath.desc").to_string().into()),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(state.ytdlp_path_input.clone()),
                    )
                    .child(button(
                        "set-ytdlp-clear",
                        t(lang, "settings.deps.clear"),
                        ButtonVariant::Default,
                        ytdlp_clear_button_disabled(busy, &state.form.ytdlp_path),
                        theme,
                        move |_, win, cx| on_clear_ytdlp(win, cx),
                    ))
                    .into_any_element(),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.deps.denoPath"),
                Some(t(lang, "settings.deps.denoPath.desc").to_string().into()),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(state.deno_path_input.clone()),
                    )
                    .child(button(
                        "set-deno-clear",
                        t(lang, "settings.deps.clear"),
                        ButtonVariant::Default,
                        busy || state.form.deno_path.is_empty(),
                        theme,
                        move |_, win, cx| on_clear_deno(win, cx),
                    ))
                    .into_any_element(),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.deps.poToken"),
                Some(t(lang, "settings.deps.poToken.desc").to_string().into()),
                {
                    let mut col = div().flex().flex_col().gap_1p5().child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(state.po_token_input.clone()))
                            .child(button(
                                "set-po-toggle-vis",
                                if state.show_po_token {
                                    t(lang, "settings.deps.youtubeApiKeyHide")
                                } else {
                                    t(lang, "settings.deps.youtubeApiKeyShow")
                                },
                                ButtonVariant::Default,
                                false,
                                theme,
                                move |_, win, cx| on_toggle_po(win, cx),
                            ))
                            .child(button(
                                "set-po-clear",
                                t(lang, "settings.deps.clear"),
                                ButtonVariant::Default,
                                busy || state.form.po_token.is_empty(),
                                theme,
                                move |_, win, cx| on_clear_po(win, cx),
                            )),
                    );
                    let po_key = ytb_core::yt::SETTING_PO_TOKEN;
                    if state.unreadable_secrets.contains(po_key) {
                        let discard_disabled =
                            busy || state.discarding_secret_keys.contains(po_key);
                        col = col.child(unreadable_secret_notice(
                            "set-po-discard-unreadable",
                            po_key,
                            discard_disabled,
                            theme,
                            lang,
                            on_discard_secret.clone(),
                        ));
                    }
                    col.into_any_element()
                },
                theme,
            ))
            .child(field_block(
                t(lang, "settings.deps.youtubeApiKey"),
                Some(
                    t(lang, "settings.deps.youtubeApiKeyDesc")
                        .to_string()
                        .into(),
                ),
                {
                    let mut col = div().flex().flex_col().gap_1p5().child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(state.youtube_api_key_input.clone()),
                            )
                            .child(button(
                                "set-ytapi-toggle-vis",
                                if state.show_api_key {
                                    t(lang, "settings.deps.youtubeApiKeyHide")
                                } else {
                                    t(lang, "settings.deps.youtubeApiKeyShow")
                                },
                                ButtonVariant::Default,
                                false,
                                theme,
                                move |_, win, cx| on_toggle_api(win, cx),
                            ))
                            .child(button(
                                "set-ytapi-clear",
                                t(lang, "settings.deps.clear"),
                                ButtonVariant::Default,
                                busy || state.form.youtube_api_key.is_empty(),
                                theme,
                                move |_, win, cx| on_clear_api(win, cx),
                            )),
                    );
                    let api_key = ytb_core::ytapi::SETTING_YOUTUBE_API_KEY;
                    if state.unreadable_secrets.contains(api_key) {
                        let discard_disabled =
                            busy || state.discarding_secret_keys.contains(api_key);
                        col = col.child(unreadable_secret_notice(
                            "set-ytapi-discard-unreadable",
                            api_key,
                            discard_disabled,
                            theme,
                            lang,
                            on_discard_secret,
                        ));
                    }
                    col.child(ytapi_status_row).into_any_element()
                },
                theme,
            ));

        if let Some((tested_key, res)) = &state.ytapi_test_result {
            if should_show_ytapi_test_result(tested_key, &state.form.youtube_api_key) {
                let (msg, color) = if res.ok {
                    (
                        t(lang, "settings.deps.youtubeApiKeyTestOk").to_string(),
                        theme.success,
                    )
                } else {
                    let reason = res.reason.as_deref().unwrap_or("unknown");
                    (
                        t_fmt(
                            lang,
                            "settings.deps.youtubeApiKeyTestFailed",
                            &[("reason", reason)],
                        ),
                        theme.danger,
                    )
                };
                card = card.child(div().text_xs().text_color(color).child(msg));
            }
        }

        cards.push(card.into_any_element());
    }

    // ---- 18. twitch（外部サービス連携：Twitch 任意 OAuth 2.0 Device Code Grant） ----
    if visible.contains(&SettingsSectionId::Twitch) {
        let on_toggle_cid = cb.on_toggle_show_twitch_client_id.clone();
        let on_clear_cid = cb.on_clear_twitch_client_id.clone();
        let on_login = cb.on_twitch_start_login.clone();
        let on_cancel = cb.on_twitch_cancel_login.clone();
        let on_copy_code = cb.on_twitch_copy_code.clone();
        let on_open_uri = cb.on_twitch_open_verification.clone();
        let on_sign_out = cb.on_twitch_sign_out.clone();
        let on_import_follows = cb.on_twitch_import_follows.clone();
        let on_discard_secret = cb.on_discard_unreadable_secret.clone();

        let status = state.twitch_auth_status.as_ref();
        let conn_state = status
            .map(|s| s.state)
            .unwrap_or(TwitchConnectionState::Disconnected);
        let twitch_unreadable_keys: Vec<&'static str> = [
            ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN,
            ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN,
        ]
        .into_iter()
        .filter(|k| state.unreadable_secrets.contains(*k))
        .collect();
        let has_unreadable =
            conn_state == TwitchConnectionState::Unreadable || !twitch_unreadable_keys.is_empty();
        let client_id_configured = status.is_some_and(|s| s.client_id_configured);
        let client_id_dirty =
            state.form.twitch_client_id.trim() != state.saved_snapshot.twitch_client_id.trim();

        let (status_label, status_color) = if has_unreadable {
            (
                t(lang, "settings.twitch.status.unreadable").to_string(),
                theme.warn,
            )
        } else {
            match conn_state {
                TwitchConnectionState::Connected => {
                    let label = status
                        .and_then(|s| s.user_login.as_deref())
                        .filter(|s| !s.is_empty())
                        .map(|login| {
                            t_fmt(
                                lang,
                                "settings.twitch.status.connected",
                                &[("login", login)],
                            )
                        })
                        .unwrap_or_else(|| {
                            t(lang, "settings.twitch.status.connectedAnon").to_string()
                        });
                    (label, theme.success)
                }
                TwitchConnectionState::Unreadable => (
                    t(lang, "settings.twitch.status.unreadable").to_string(),
                    theme.warn,
                ),
                TwitchConnectionState::Disconnected => (
                    t(lang, "settings.twitch.status.disconnected").to_string(),
                    theme.fg_muted,
                ),
            }
        };

        let mut card = section_card(
            t(lang, "settings.twitch.title"),
            Some(t(lang, "settings.twitch.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.twitch.clientId"),
            Some(t(lang, "settings.twitch.clientId.desc").to_string().into()),
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(state.twitch_client_id_input.clone()),
                )
                .child(button(
                    "set-twitch-cid-toggle-vis",
                    if state.show_twitch_client_id {
                        t(lang, "settings.deps.youtubeApiKeyHide")
                    } else {
                        t(lang, "settings.deps.youtubeApiKeyShow")
                    },
                    ButtonVariant::Default,
                    false,
                    theme,
                    move |_, win, cx| on_toggle_cid(win, cx),
                ))
                .child(button(
                    "set-twitch-cid-clear",
                    t(lang, "settings.deps.clear"),
                    ButtonVariant::Default,
                    busy || state.form.twitch_client_id.is_empty(),
                    theme,
                    move |_, win, cx| on_clear_cid(win, cx),
                ))
                .into_any_element(),
            theme,
        ));

        let mut status_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "settings.twitch.status.label").to_string()),
            )
            .child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme.bg_subtle)
                    .border_1()
                    .border_color(theme.border_row)
                    .text_xs()
                    .text_color(status_color)
                    .child(status_label),
            );

        let is_logging_in = !matches!(state.twitch_login_phase, TwitchLoginPhase::Idle);
        match &state.twitch_login_phase {
            TwitchLoginPhase::Idle => {
                if !has_unreadable && conn_state == TwitchConnectionState::Connected {
                    let import_label = if state.twitch_importing_follows {
                        t(lang, "settings.twitch.importingFollows")
                    } else {
                        t(lang, "settings.twitch.importFollows")
                    };
                    let sign_out_label = if state.twitch_signing_out {
                        t(lang, "settings.twitch.signingOut")
                    } else {
                        t(lang, "settings.twitch.signOut")
                    };
                    status_row = status_row
                        .child(button(
                            "set-twitch-import-follows-btn",
                            import_label,
                            ButtonVariant::Primary,
                            busy || state.twitch_signing_out || state.twitch_importing_follows,
                            theme,
                            move |_, win, cx| on_import_follows(win, cx),
                        ))
                        .child(button(
                            "set-twitch-signout-btn",
                            sign_out_label,
                            ButtonVariant::Danger,
                            busy || state.twitch_signing_out || state.twitch_importing_follows,
                            theme,
                            move |_, win, cx| on_sign_out(win, cx),
                        ));
                } else {
                    let login_disabled = busy
                        || has_unreadable
                        || !client_id_configured
                        || client_id_dirty
                        || state.twitch_signing_out;
                    status_row = status_row.child(button(
                        "set-twitch-login-btn",
                        t(lang, "settings.twitch.login"),
                        ButtonVariant::Primary,
                        login_disabled,
                        theme,
                        move |_, win, cx| on_login(win, cx),
                    ));
                }
            }
            TwitchLoginPhase::Starting => {
                status_row = status_row
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(t(lang, "settings.twitch.starting").to_string()),
                    )
                    .child(button(
                        "set-twitch-cancel-btn",
                        t(lang, "settings.twitch.cancel"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, win, cx| on_cancel(win, cx),
                    ));
            }
            TwitchLoginPhase::Polling { .. } => {
                status_row = status_row.child(button(
                    "set-twitch-cancel-btn",
                    t(lang, "settings.twitch.cancel"),
                    ButtonVariant::Default,
                    false,
                    theme,
                    move |_, win, cx| on_cancel(win, cx),
                ));
            }
        }
        card = card.child(status_row);

        if !has_unreadable && conn_state != TwitchConnectionState::Connected && !is_logging_in {
            if client_id_dirty {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(theme.warn)
                        .child(t(lang, "settings.twitch.clientId.unsaved").to_string()),
                );
            } else if !client_id_configured {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(theme.warn)
                        .child(t(lang, "settings.twitch.clientId.missing").to_string()),
                );
            }
        }

        if let TwitchLoginPhase::Polling {
            user_code,
            verification_uri,
            ..
        } = &state.twitch_login_phase
        {
            let copy_label = if state.twitch_code_copied {
                t(lang, "settings.twitch.copied")
            } else {
                t(lang, "settings.twitch.copyCode")
            };
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.bg_subtle)
                    .border_1()
                    .border_color(theme.accent)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.fg_muted)
                                    .child(t(lang, "settings.twitch.codeLabel").to_string()),
                            )
                            .child(
                                div()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(theme.bg_panel)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_base()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(theme.fg_strong)
                                    .child(user_code.clone()),
                            )
                            .child(button(
                                "set-twitch-copy-code",
                                copy_label,
                                ButtonVariant::Default,
                                false,
                                theme,
                                move |_, win, cx| on_copy_code(win, cx),
                            ))
                            .child(button(
                                "set-twitch-open-browser",
                                t(lang, "settings.twitch.openBrowser"),
                                ButtonVariant::Primary,
                                false,
                                theme,
                                move |_, win, cx| on_open_uri(win, cx),
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(verification_uri.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(t(lang, "settings.twitch.polling").to_string()),
                    ),
            );
        }

        if let Some(err_msg) = &state.twitch_login_error {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(err_msg.clone()),
            );
        }

        for (idx, secret_key) in twitch_unreadable_keys.into_iter().enumerate() {
            let discard_id = if idx == 0 {
                "set-twitch-discard-unreadable-0"
            } else {
                "set-twitch-discard-unreadable-1"
            };
            let discard_disabled = busy || state.discarding_secret_keys.contains(secret_key);
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(theme.warn).child(t_fmt(
                        lang,
                        "settings.twitch.unreadableKeyLabel",
                        &[("key", secret_key)],
                    )))
                    .child(unreadable_secret_notice(
                        discard_id,
                        secret_key,
                        discard_disabled,
                        theme,
                        lang,
                        on_discard_secret.clone(),
                    )),
            );
        }

        cards.push(card.into_any_element());
    }

    // ---- 14. diag（依存診断） ----
    if visible.contains(&SettingsSectionId::Diag) {
        let on_refresh_deps = cb.on_refresh_deps.clone();
        let any_install_running = deps_install.is_any_running() || ytdlp_updating;
        let mut list = div().flex().flex_col().gap_1p5();
        if deps_loading && deps_list.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "deps.loading").to_string()),
            );
        } else {
            for (idx, dep) in deps_list.iter().enumerate() {
                let (status_text, status_color) = if dep.detected {
                    (t(lang, "deps.ok"), theme.success)
                } else {
                    (t(lang, "deps.missing"), theme.danger)
                };
                let tool = managed_tool_for_dep_name(&dep.name);
                let is_managed = dep.detected
                    && tool.zip(dep.path.as_deref()).is_some_and(|(t, p)| {
                        is_managed_tool_path(t, Path::new(p), managed_bin_dir)
                    });
                let path_display = dep.path.clone().unwrap_or_else(|| "—".to_string());
                let path_cell = div()
                    .id(("set-dep-path", idx))
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.fg_muted)
                    .truncate()
                    .child(path_display);
                let path_cell = match dep.path.as_deref() {
                    Some(raw_path) if !raw_path.is_empty() => {
                        path_cell.tooltip(text_tooltip(raw_path.to_string(), theme))
                    }
                    _ => path_cell,
                };
                let mut row = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .gap_y_1()
                    .child(
                        div()
                            .w(px(72.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.fg)
                            .child(dep.name.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .w(px(56.0))
                                    .text_color(status_color)
                                    .child(status_text.to_string()),
                            )
                            .when(is_managed, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(theme.border)
                                        .text_color(theme.fg_muted)
                                        .child(t(lang, "deps.managedBadge").to_string()),
                                )
                            }),
                    )
                    .child({
                        let version_text = dep.version.clone().unwrap_or_else(|| "—".to_string());
                        let version_cell = div()
                            .id(("set-dep-ver", idx))
                            .w(px(150.0))
                            .min_w_0()
                            .text_color(theme.fg_muted)
                            .truncate()
                            .child(version_text);
                        match dep.version.as_deref() {
                            Some(raw_ver) if !raw_ver.is_empty() => {
                                version_cell.tooltip(text_tooltip(raw_ver.to_string(), theme))
                            }
                            _ => version_cell,
                        }
                    })
                    .child(path_cell);

                let mut extra: Option<AnyElement> = None;
                if let Some(tool) = tool {
                    match deps_install.tool_state(tool) {
                        ToolInstallState::Running {
                            phase,
                            downloaded,
                            total,
                            cancel_requested,
                        } => {
                            let mut status = t(lang, phase_label_key(*phase)).to_string();
                            if *phase == ManagedInstallPhase::Downloading {
                                status.push(' ');
                                status.push_str(&format_download_progress(*downloaded, *total));
                            }
                            let cancel_label = if *cancel_requested {
                                t(lang, "deps.install.cancelling")
                            } else {
                                t(lang, "deps.install.cancel")
                            };
                            let on_cancel = cb.on_cancel_managed_tool.clone();
                            row = row.child(button(
                                ("set-deps-cancel", idx),
                                cancel_label,
                                ButtonVariant::Ghost,
                                *cancel_requested,
                                theme,
                                move |_, win, cx| on_cancel(tool, win, cx),
                            ));
                            extra = Some(
                                div()
                                    .text_xs()
                                    .text_color(theme.fg_dim)
                                    .child(status)
                                    .into_any_element(),
                            );
                        }
                        ToolInstallState::Idle | ToolInstallState::Failed { .. } => {
                            let mut notes: Vec<AnyElement> = Vec::new();
                            if !dep.detected {
                                let tool_override = deps_overrides.for_tool(tool);
                                if tool_override.is_active() {
                                    let notice = match tool_override {
                                        ManagedToolOverride::Setting(key) => t_fmt(
                                            lang,
                                            "deps.install.overriddenBySetting",
                                            &[("key", key)],
                                        ),
                                        ManagedToolOverride::Bundled => {
                                            t(lang, "deps.install.overriddenByBundled").to_string()
                                        }
                                        ManagedToolOverride::None => String::new(),
                                    };
                                    notes.push(
                                        div()
                                            .text_xs()
                                            .text_color(theme.fg_muted)
                                            .child(notice)
                                            .into_any_element(),
                                    );
                                } else {
                                    let on_install = cb.on_install_managed_tool.clone();
                                    row = row.child(button(
                                        ("set-deps-install", idx),
                                        t(lang, "deps.install.button"),
                                        ButtonVariant::Primary,
                                        any_install_running,
                                        theme,
                                        move |_, win, cx| on_install(tool, win, cx),
                                    ));
                                }
                            } else if is_managed {
                                let on_install = cb.on_install_managed_tool.clone();
                                row = row.child(button(
                                    ("set-deps-install", idx),
                                    t(lang, "deps.install.reinstall"),
                                    ButtonVariant::Ghost,
                                    any_install_running,
                                    theme,
                                    move |_, win, cx| on_install(tool, win, cx),
                                ));
                            }
                            if let ToolInstallState::Failed { kind, message } =
                                deps_install.tool_state(tool)
                            {
                                let summary = t(lang, kind.i18n_key());
                                let err_text = if *kind == ManagedInstallErrorKind::ReplaceBusy
                                    || message.is_empty()
                                {
                                    summary.to_string()
                                } else {
                                    t_fmt(
                                        lang,
                                        "deps.install.errorDetail",
                                        &[("summary", summary), ("detail", message)],
                                    )
                                };
                                notes.push(
                                    div()
                                        .text_xs()
                                        .text_color(theme.danger)
                                        .child(err_text)
                                        .into_any_element(),
                                );
                            }
                            if !notes.is_empty() {
                                extra = Some(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .children(notes)
                                        .into_any_element(),
                                );
                            }
                        }
                    }
                }

                list = list.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .py_1()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .text_xs()
                        .child(row)
                        .when_some(extra, |el, extra_el| el.child(extra_el)),
                );
            }
        }
        let refresh_label = if deps_loading {
            t(lang, "deps.loading")
        } else {
            t(lang, "deps.recheck")
        };
        let card = section_card(t(lang, "settings.diag.title"), None, theme, pad)
            .child(list)
            .child(div().pt_1().child(button(
                "set-deps-refresh",
                refresh_label,
                ButtonVariant::Default,
                deps_loading,
                theme,
                move |_, win, cx| on_refresh_deps(win, cx),
            )));
        cards.push(card.into_any_element());
    }
}

/// `yt-dlp` パスのクリアボタンを無効化すべきか判定する。
pub(super) fn ytdlp_clear_button_disabled(busy: bool, ytdlp_path: &str) -> bool {
    busy || ytdlp_path.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::settings::{default_settings_form_state, diff_settings_form_state};

    /// ST-YTDLP-CLEAR-01: `yt-dlp` パスのクリアボタン無効判定と自動検出復帰時の差分検出を検証する。
    #[test]
    fn st_ytdlp_clear_01_button_guard_and_clear_diff() {
        assert!(ytdlp_clear_button_disabled(false, ""));
        assert!(ytdlp_clear_button_disabled(true, ""));
        assert!(ytdlp_clear_button_disabled(true, r"C:\bin\yt-dlp.exe"));
        assert!(!ytdlp_clear_button_disabled(false, r"C:\bin\yt-dlp.exe"));

        let mut saved = default_settings_form_state();
        saved.ytdlp_path = r"C:\bin\yt-dlp.exe".to_string();
        let mut form = saved.clone();
        form.ytdlp_path.clear();
        assert!(form.ytdlp_path.is_empty());
        assert!(ytdlp_clear_button_disabled(false, &form.ytdlp_path));

        let rows = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, ytb_core::yt::SETTING_YTDLP_PATH);
        assert_eq!(rows[0].before_text, r"C:\bin\yt-dlp.exe");
    }
}
