//! `/settings` の再生・画質・ウィンドウ・HDR・SponsorBlock・チャットポップアップ・外観セクション描画。

use gpui::{div, prelude::*, px, AnyElement};

use crate::components::toggle::toggle;
use crate::i18n::t;
use crate::logic::settings::{
    compute_peak_label_key, density_label_key, font_family_label_key, format_screen_label,
    language_label_key, sponsor_action_label_key, sponsor_category_label_key, theme_label_key,
    tone_mapping_to_mpv, SettingsSectionId, COMPUTE_PEAK_OPTIONS, CUSTOM_QUALITY,
    DEMUXER_MAX_BACK_BYTES_OPTIONS, DEMUXER_MAX_BYTES_OPTIONS, HWDEC_MODES, QUALITY_PRESETS,
    SPONSOR_ACTIONS, SPONSOR_CATEGORIES, TONE_MAPPINGS,
};

use super::{chip_select, field_block, section_card, SettingsSectionRenderCtx};

pub(super) fn push_playback_sections(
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
    // ---- 1. quality（画質） ----
    if visible.contains(&SettingsSectionId::Quality) {
        let mut opts: Vec<(String, String)> = QUALITY_PRESETS
            .iter()
            .map(|p| (p.format.to_string(), t(lang, p.label_key).to_string()))
            .collect();
        opts.push((
            CUSTOM_QUALITY.to_string(),
            t(lang, "settings.quality.custom").to_string(),
        ));
        let mut card = section_card(
            t(lang, "settings.quality.title"),
            Some(t(lang, "settings.quality.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.quality.format.label"),
            None,
            chip_select(
                "set-quality",
                &opts,
                &state.form.selected,
                busy,
                theme,
                cb.on_select_quality.clone(),
            ),
            theme,
        ));
        if state.form.selected == CUSTOM_QUALITY {
            card = card.child(field_block(
                t(lang, "settings.quality.custom"),
                None,
                state.custom_format_input.clone().into_any_element(),
                theme,
            ));
        }
        cards.push(card.into_any_element());
    }

    // ---- 2. wheel（ホイール割り当て） ----
    if visible.contains(&SettingsSectionId::Wheel) {
        let card = section_card(
            t(lang, "settings.wheel.title"),
            Some(t(lang, "settings.wheel.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.wheel.volumeDelta"),
            None,
            div()
                .w(px(160.0))
                .child(state.wheel_delta_input.clone())
                .into_any_element(),
            theme,
        ));
        cards.push(card.into_any_element());
    }

    // ---- 3. player（再生） ----
    if visible.contains(&SettingsSectionId::Player) {
        let on_nav = cb.on_toggle_navigate_on_play.clone();
        let on_smtc = cb.on_toggle_player_smtc.clone();
        let backend_opts: Vec<(String, String)> = crate::logic::settings::PLAYER_BACKEND_OPTIONS
            .iter()
            .map(|&v| {
                let label_key = if v == "ytb-player" {
                    "settings.player.backend.ytbPlayer"
                } else {
                    "settings.player.backend.mpv"
                };
                (v.to_string(), t(lang, label_key).to_string())
            })
            .collect();
        let card = section_card(
            t(lang, "settings.player.title"),
            Some(t(lang, "settings.player.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.player.backend"),
            Some(t(lang, "settings.player.backend.desc").to_string().into()),
            chip_select(
                "set-player-backend",
                &backend_opts,
                &state.form.player_backend,
                busy,
                theme,
                cb.on_select_player_backend.clone(),
            ),
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_4()
                .child(field_block(
                    t(lang, "settings.player.initialSpeed"),
                    Some(
                        t(lang, "settings.player.initialSpeed.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(160.0))
                        .child(state.initial_speed_input.clone())
                        .into_any_element(),
                    theme,
                ))
                .child(field_block(
                    t(lang, "settings.player.initialVolume"),
                    Some(
                        t(lang, "settings.player.initialVolume.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(160.0))
                        .child(state.initial_volume_input.clone())
                        .into_any_element(),
                    theme,
                )),
        )
        .child(toggle(
            "set-navigate-on-play",
            t(lang, "settings.player.navigateOnPlay"),
            state.form.navigate_on_play,
            busy,
            theme,
            move |_, win, cx| on_nav(win, cx),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-player-smtc",
                    t(lang, "settings.player.smtc"),
                    state.form.player_smtc,
                    busy,
                    theme,
                    move |_, win, cx| on_smtc(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.player.smtc.desc").to_string()),
                ),
        );
        cards.push(card.into_any_element());
    }

    // ---- 4. window（再生窓） ----
    if visible.contains(&SettingsSectionId::Window) {
        let mut screen_opts = vec![(
            String::new(),
            t(lang, "settings.window.screen.auto").to_string(),
        )];
        for m in &state.monitors {
            if let Some(name) = &m.name {
                screen_opts.push((
                    name.clone(),
                    format_screen_label(name, &state.monitors, lang),
                ));
            }
        }
        if !state.form.window_screen.is_empty()
            && !screen_opts
                .iter()
                .any(|(v, _)| v == &state.form.window_screen)
        {
            screen_opts.push((
                state.form.window_screen.clone(),
                format_screen_label(&state.form.window_screen, &state.monitors, lang),
            ));
        }
        let screen_desc = if state.monitors.is_empty() {
            t(lang, "settings.window.screen.none").to_string()
        } else {
            t(lang, "settings.window.screen.desc").to_string()
        };
        let on_eof = cb.on_toggle_close_on_eof.clone();
        let card = section_card(
            t(lang, "settings.window.title"),
            Some(t(lang, "settings.window.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.window.screen"),
            Some(screen_desc.into()),
            chip_select(
                "set-window-screen",
                &screen_opts,
                &state.form.window_screen,
                busy,
                theme,
                cb.on_select_window_screen.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.window.geometry"),
            Some(t(lang, "settings.window.geometry.desc").to_string().into()),
            div()
                .w(px(260.0))
                .max_w_full()
                .child(state.pip_geometry_input.clone())
                .into_any_element(),
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-close-on-eof",
                    t(lang, "settings.window.closeOnEof"),
                    state.form.close_on_eof,
                    busy,
                    theme,
                    move |_, win, cx| on_eof(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.window.closeOnEof.desc").to_string()),
                ),
        );
        cards.push(card.into_any_element());
    }

    // ---- 6. hdr（HDR・mpv 引数） ----
    if visible.contains(&SettingsSectionId::Hdr) {
        let tone_opts: Vec<(String, String)> = TONE_MAPPINGS
            .iter()
            .map(|&id| {
                let label = if id == "auto" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    tone_mapping_to_mpv(id).to_string()
                };
                (id.to_string(), label)
            })
            .collect();
        let peak_opts: Vec<(String, String)> = COMPUTE_PEAK_OPTIONS
            .iter()
            .map(|&v| {
                (
                    v.to_string(),
                    t(lang, compute_peak_label_key(v)).to_string(),
                )
            })
            .collect();
        let hwdec_opts: Vec<(String, String)> = HWDEC_MODES
            .iter()
            .map(|&v| (v.to_string(), v.to_string()))
            .collect();
        let demux_max_opts: Vec<(String, String)> = DEMUXER_MAX_BYTES_OPTIONS
            .iter()
            .map(|&v| {
                let label = if v == "mpv" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    v.to_string()
                };
                (v.to_string(), label)
            })
            .collect();
        let demux_back_opts: Vec<(String, String)> = DEMUXER_MAX_BACK_BYTES_OPTIONS
            .iter()
            .map(|&v| {
                let label = if v == "mpv" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    v.to_string()
                };
                (v.to_string(), label)
            })
            .collect();

        let card = section_card(
            t(lang, "settings.hdr.title"),
            Some(t(lang, "settings.hdr.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.hdr.toneMapping"),
            None,
            chip_select(
                "set-hdr-tone",
                &tone_opts,
                &state.form.tone_mapping,
                busy,
                theme,
                cb.on_select_tone_mapping.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.computePeak"),
            None,
            chip_select(
                "set-hdr-peak",
                &peak_opts,
                &state.form.compute_peak,
                busy,
                theme,
                cb.on_select_compute_peak.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.extraArgs"),
            Some(t(lang, "settings.hdr.extraArgs.desc").to_string().into()),
            state.mpv_extra_args_input.clone().into_any_element(),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.networkTimeout"),
            Some(
                t(lang, "settings.hdr.networkTimeout.desc")
                    .to_string()
                    .into(),
            ),
            div()
                .w(px(180.0))
                .child(state.mpv_network_timeout_input.clone())
                .into_any_element(),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.hwdec"),
            Some(t(lang, "settings.hdr.hwdec.desc").to_string().into()),
            chip_select(
                "set-hdr-hwdec",
                &hwdec_opts,
                &state.form.mpv_hwdec,
                busy,
                theme,
                cb.on_select_hwdec.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.demuxerMaxBytes"),
            None,
            chip_select(
                "set-hdr-demux-max",
                &demux_max_opts,
                &state.form.mpv_demuxer_max_bytes,
                busy,
                theme,
                cb.on_select_demuxer_max_bytes.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.demuxerMaxBackBytes"),
            None,
            chip_select(
                "set-hdr-demux-back",
                &demux_back_opts,
                &state.form.mpv_demuxer_max_back_bytes,
                busy,
                theme,
                cb.on_select_demuxer_max_back_bytes.clone(),
            ),
            theme,
        ));
        cards.push(card.into_any_element());
    }

    // ---- 7. sponsor（SponsorBlock） ----
    if visible.contains(&SettingsSectionId::Sponsor) {
        let on_show_seg = cb.on_toggle_sponsor_show_segments.clone();
        let mut card = section_card(
            t(lang, "settings.sponsor.title"),
            Some(t(lang, "settings.sponsor.desc").to_string().into()),
            theme,
            pad,
        )
        .child(toggle(
            "set-sponsor-show-seg",
            t(lang, "settings.sponsor.showSegments"),
            state.form.sponsor_show_segments,
            busy,
            theme,
            move |_, win, cx| on_show_seg(win, cx),
        ));

        let mut rows = div().flex().flex_col().gap_1p5();
        for (cat_idx, &cat) in SPONSOR_CATEGORIES.iter().enumerate() {
            let current_act = state
                .form
                .sponsor_actions
                .get(cat)
                .map(String::as_str)
                .unwrap_or("off");
            let mut action_btns = div().flex().flex_wrap().items_center().gap_1();
            for (act_idx, &act) in SPONSOR_ACTIONS.iter().enumerate() {
                let active = current_act == act;
                let cat_s = cat.to_string();
                let act_s = act.to_string();
                let on_act = cb.on_select_sponsor_action.clone();
                let btn = div()
                    .id(("set-sponsor-act", cat_idx * 4 + act_idx))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .bg(if active {
                        theme.bg_selected
                    } else {
                        theme.bg_deep
                    })
                    .text_xs()
                    .text_color(if active {
                        theme.accent_bright
                    } else {
                        theme.fg_dim
                    })
                    .child(t(lang, sponsor_action_label_key(act)).to_string());
                let btn = if busy {
                    btn.opacity(0.5)
                } else {
                    btn.hover(move |s| s.bg(theme.bg_hover))
                        .active(move |s| s.bg(theme.bg_active))
                        .on_click(move |_, win, cx| on_act(cat_s.clone(), act_s.clone(), win, cx))
                };
                action_btns = action_btns.child(btn);
            }
            rows = rows.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .py_0p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.fg)
                            .child(t(lang, sponsor_category_label_key(cat)).to_string()),
                    )
                    .child(action_btns),
            );
        }
        card = card.child(rows);
        cards.push(card.into_any_element());
    }
}

pub(super) fn push_ui_and_chat_sections(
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
    // ---- 11. chatpopup（チャットポップアップ） ----
    if visible.contains(&SettingsSectionId::ChatPopup) {
        let on_author = cb.on_toggle_chat_show_author.clone();
        let on_close_end = cb.on_toggle_chat_close_on_end.clone();
        let card = section_card(
            t(lang, "settings.chatpopup.title"),
            Some(t(lang, "settings.chatpopup.desc").to_string().into()),
            theme,
            pad,
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-chat-show-author",
                    t(lang, "settings.chatpopup.showAuthor"),
                    state.form.chat_show_author,
                    busy,
                    theme,
                    move |_, win, cx| on_author(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.chatpopup.showAuthor.desc").to_string()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_4()
                .child(field_block(
                    t(lang, "settings.chatpopup.fontSize"),
                    Some(
                        t(lang, "settings.chatpopup.fontSize.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(140.0))
                        .child(state.chat_font_size_input.clone())
                        .into_any_element(),
                    theme,
                ))
                .child(field_block(
                    t(lang, "settings.chatpopup.opacity"),
                    Some(
                        t(lang, "settings.chatpopup.opacity.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(140.0))
                        .child(state.chat_opacity_input.clone())
                        .into_any_element(),
                    theme,
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-chat-close-on-end",
                    t(lang, "settings.chatpopup.closeOnEnd"),
                    state.form.chat_close_on_end,
                    busy,
                    theme,
                    move |_, win, cx| on_close_end(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.chatpopup.closeOnEnd.desc").to_string()),
                ),
        );
        cards.push(card.into_any_element());
    }

    // ---- 12. ui（表示） ----
    if visible.contains(&SettingsSectionId::Ui) {
        let theme_opts = ["dark", "light", "system"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, theme_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let density_opts = ["comfortable", "compact"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, density_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let font_opts = ["meiryo_ui", "biz_udp_gothic", "system"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, font_family_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let lang_opts = ["ja", "en"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, language_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let on_confirm = cb.on_toggle_confirm_unsaved.clone();

        let card = section_card(t(lang, "settings.ui.title"), None, theme, pad)
            .child(field_block(
                t(lang, "settings.ui.theme"),
                None,
                chip_select(
                    "set-ui-theme",
                    &theme_opts,
                    &state.form.ui_theme,
                    busy,
                    theme,
                    cb.on_select_ui_theme.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.density"),
                None,
                chip_select(
                    "set-ui-density",
                    &density_opts,
                    &state.form.ui_density,
                    busy,
                    theme,
                    cb.on_select_ui_density.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.fontFamily"),
                None,
                chip_select(
                    "set-ui-font-family",
                    &font_opts,
                    &state.form.ui_font_family,
                    busy,
                    theme,
                    cb.on_select_ui_font_family.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.language"),
                None,
                chip_select(
                    "set-ui-language",
                    &lang_opts,
                    &state.form.ui_language,
                    busy,
                    theme,
                    cb.on_select_ui_language.clone(),
                ),
                theme,
            ))
            .child(toggle(
                "set-ui-confirm-unsaved",
                t(lang, "settings.ui.confirmUnsaved"),
                state.form.confirm_unsaved,
                busy,
                theme,
                move |_, win, cx| on_confirm(win, cx),
            ));
        cards.push(card.into_any_element());
    }
}
