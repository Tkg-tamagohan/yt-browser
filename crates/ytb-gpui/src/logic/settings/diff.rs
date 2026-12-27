//! `/settings` の変更差分一覧生成（未保存変更バー・離脱確認ダイアログ用）。

use ytb_core::model::MonitorInfo;

use crate::i18n::{t, t_fmt, Language};

use super::draft::SettingsFormState;
use super::validation::effective_quality_format;
use super::{
    compute_peak_label_key, density_label_key, font_family_label_key, language_label_key,
    live_wait_action_label_key, sponsor_action_label_key, sponsor_category_label_key,
    theme_label_key, tone_mapping_to_mpv, CUSTOM_QUALITY, DEFAULT_PIP_GEOMETRY, QUALITY_PRESETS,
    SPONSOR_CATEGORIES,
};

/// 変更内容の 1 項目（未保存変更バー・離脱確認ダイアログ表示用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsChangeItem {
    pub id: String,
    pub section_label: String,
    pub field_label: String,
    pub before_text: String,
    pub after_text: String,
    pub note: Option<String>,
}

fn quality_text(selected: &str, custom_format: &str, lang: Language) -> String {
    if selected == CUSTOM_QUALITY {
        let trimmed = custom_format.trim();
        if trimmed.is_empty() {
            t(lang, "settings.value.qualityEmpty").to_string()
        } else {
            t_fmt(lang, "settings.value.customFormat", &[("format", trimmed)])
        }
    } else if let Some(preset) = QUALITY_PRESETS.iter().find(|p| p.format == selected) {
        t(lang, preset.label_key).to_string()
    } else {
        selected.to_string()
    }
}

/// モニター選択値の表示文言を整形する。
pub fn format_screen_label(screen: &str, monitors: &[MonitorInfo], lang: Language) -> String {
    if screen.is_empty() {
        return t(lang, "settings.window.screen.auto").to_string();
    }
    let Some(found) = monitors.iter().find(|m| m.name.as_deref() == Some(screen)) else {
        return t_fmt(lang, "settings.window.screen.missing", &[("name", screen)]);
    };
    let dims = format!("{}x{}", found.width, found.height);
    if found.primary {
        t_fmt(
            lang,
            "settings.window.monitorPrimary",
            &[("name", screen), ("dims", &dims)],
        )
    } else {
        t_fmt(
            lang,
            "settings.window.monitor",
            &[("name", screen), ("dims", &dims)],
        )
    }
}

/// 保存済みスナップショットと現在の編集値を比較し、画面表示順の変更内容一覧を返す。
pub fn diff_settings_form_state(
    saved: &SettingsFormState,
    current: &SettingsFormState,
    lang: Language,
    monitors: &[MonitorInfo],
) -> Vec<SettingsChangeItem> {
    let mut items = Vec::new();

    let bool_text = |v: bool| -> String {
        if v {
            t(lang, "settings.value.on").to_string()
        } else {
            t(lang, "settings.value.off").to_string()
        }
    };
    let or_empty = |v: &str| -> String {
        if v.is_empty() {
            t(lang, "settings.value.empty").to_string()
        } else {
            v.to_string()
        }
    };
    let optional_reset_text = |v: &str, is_after: bool, def_val: &str| -> String {
        if !v.is_empty() {
            v.to_string()
        } else if is_after {
            t_fmt(lang, "settings.value.resetDefault", &[("value", def_val)])
        } else {
            t(lang, "settings.value.empty").to_string()
        }
    };

    let push_toggle = |items: &mut Vec<SettingsChangeItem>,
                       id: &str,
                       section: &'static str,
                       field: &'static str,
                       prev: bool,
                       curr: bool| {
        if prev != curr {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: bool_text(prev),
                after_text: bool_text(curr),
                note: None,
            });
        }
    };

    let push_select = |items: &mut Vec<SettingsChangeItem>,
                       id: &str,
                       section: &'static str,
                       field: &'static str,
                       prev: &str,
                       curr: &str,
                       fmt: &dyn Fn(&str) -> String| {
        if prev != curr {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: fmt(prev),
                after_text: fmt(curr),
                note: None,
            });
        }
    };

    let push_trimmed = |items: &mut Vec<SettingsChangeItem>,
                        id: &str,
                        section: &'static str,
                        field: &'static str,
                        prev: &str,
                        curr: &str,
                        fmt: &dyn Fn(&str, bool) -> String| {
        let p = prev.trim();
        let c = curr.trim();
        if p != c {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: fmt(p, false),
                after_text: fmt(c, true),
                note: None,
            });
        }
    };

    // 1. 画質（quality.format）
    let saved_q = effective_quality_format(&saved.selected, &saved.custom_format);
    let curr_q = effective_quality_format(&current.selected, &current.custom_format);
    let empty_custom = current.selected == CUSTOM_QUALITY && curr_q.is_empty();
    if empty_custom || saved_q != curr_q {
        items.push(SettingsChangeItem {
            id: "quality.format".to_string(),
            section_label: t(lang, "settings.quality.title").to_string(),
            field_label: t(lang, "settings.quality.format.label").to_string(),
            before_text: quality_text(&saved.selected, &saved.custom_format, lang),
            after_text: quality_text(&current.selected, &current.custom_format, lang),
            note: empty_custom.then(|| t(lang, "settings.value.skippedNote").to_string()),
        });
    }

    // 2. ホイール割り当て（wheel.volume_delta）
    let saved_wd = saved.wheel_delta.trim();
    let curr_wd = current.wheel_delta.trim();
    if saved_wd != curr_wd {
        items.push(SettingsChangeItem {
            id: "wheel.volume_delta".to_string(),
            section_label: t(lang, "settings.wheel.title").to_string(),
            field_label: t(lang, "settings.wheel.volumeDelta").to_string(),
            before_text: or_empty(saved_wd),
            after_text: or_empty(curr_wd),
            note: curr_wd
                .is_empty()
                .then(|| t(lang, "settings.value.skippedNote").to_string()),
        });
    }

    // 3. 再生（player.*）
    push_trimmed(
        &mut items,
        "player.backend",
        "settings.player.title",
        "settings.player.backend",
        &saved.player_backend,
        &current.player_backend,
        &|v, _| {
            if v == "ytb-player" {
                t(lang, "settings.player.backend.ytbPlayer").to_string()
            } else {
                t(lang, "settings.player.backend.mpv").to_string()
            }
        },
    );
    push_trimmed(
        &mut items,
        "player.initial_speed",
        "settings.player.title",
        "settings.player.initialSpeed",
        &saved.initial_speed,
        &current.initial_speed,
        &|v, is_after| optional_reset_text(v, is_after, "1.0"),
    );
    push_trimmed(
        &mut items,
        "player.initial_volume",
        "settings.player.title",
        "settings.player.initialVolume",
        &saved.initial_volume,
        &current.initial_volume,
        &|v, is_after| optional_reset_text(v, is_after, "100"),
    );
    push_toggle(
        &mut items,
        "player.navigate_on_play",
        "settings.player.title",
        "settings.player.navigateOnPlay",
        saved.navigate_on_play,
        current.navigate_on_play,
    );
    push_toggle(
        &mut items,
        ytb_core::mpv::SETTING_PLAYER_SMTC,
        "settings.player.title",
        "settings.player.smtc",
        saved.player_smtc,
        current.player_smtc,
    );

    // 4. 再生窓
    push_select(
        &mut items,
        "window.screen",
        "settings.window.title",
        "settings.window.screen",
        &saved.window_screen,
        &current.window_screen,
        &|v| format_screen_label(v, monitors, lang),
    );
    push_trimmed(
        &mut items,
        "pip.geometry",
        "settings.window.title",
        "settings.window.geometry",
        &saved.pip_geometry,
        &current.pip_geometry,
        &|v, is_after| optional_reset_text(v, is_after, DEFAULT_PIP_GEOMETRY),
    );
    push_toggle(
        &mut items,
        "player.close_on_eof",
        "settings.window.title",
        "settings.window.closeOnEof",
        saved.close_on_eof,
        current.close_on_eof,
    );

    // 6. HDR・mpv 引数
    push_select(
        &mut items,
        "hdr.tone_mapping",
        "settings.hdr.title",
        "settings.hdr.toneMapping",
        &saved.tone_mapping,
        &current.tone_mapping,
        &|v| {
            if v == "auto" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                tone_mapping_to_mpv(v).to_string()
            }
        },
    );
    push_select(
        &mut items,
        "hdr.compute_peak",
        "settings.hdr.title",
        "settings.hdr.computePeak",
        &saved.compute_peak,
        &current.compute_peak,
        &|v| t(lang, compute_peak_label_key(v)).to_string(),
    );
    push_trimmed(
        &mut items,
        "mpv.extra_args",
        "settings.hdr.title",
        "settings.hdr.extraArgs",
        &saved.mpv_extra_args,
        &current.mpv_extra_args,
        &|v, _| or_empty(v),
    );
    push_trimmed(
        &mut items,
        "mpv.network_timeout_ms",
        "settings.hdr.title",
        "settings.hdr.networkTimeout",
        &saved.mpv_network_timeout,
        &current.mpv_network_timeout,
        &|v, is_after| optional_reset_text(v, is_after, "30000"),
    );
    push_select(
        &mut items,
        "mpv.hwdec",
        "settings.hdr.title",
        "settings.hdr.hwdec",
        &saved.mpv_hwdec,
        &current.mpv_hwdec,
        &|v| v.to_string(),
    );
    push_select(
        &mut items,
        "mpv.demuxer_max_bytes",
        "settings.hdr.title",
        "settings.hdr.demuxerMaxBytes",
        &saved.mpv_demuxer_max_bytes,
        &current.mpv_demuxer_max_bytes,
        &|v| {
            if v == "mpv" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                v.to_string()
            }
        },
    );
    push_select(
        &mut items,
        "mpv.demuxer_max_back_bytes",
        "settings.hdr.title",
        "settings.hdr.demuxerMaxBackBytes",
        &saved.mpv_demuxer_max_back_bytes,
        &current.mpv_demuxer_max_back_bytes,
        &|v| {
            if v == "mpv" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                v.to_string()
            }
        },
    );

    // 7. SponsorBlock
    push_toggle(
        &mut items,
        "sponsor.show_segments",
        "settings.sponsor.title",
        "settings.sponsor.showSegments",
        saved.sponsor_show_segments,
        current.sponsor_show_segments,
    );
    for &cat in SPONSOR_CATEGORIES {
        let prev = saved
            .sponsor_actions
            .get(cat)
            .map(String::as_str)
            .unwrap_or("off");
        let curr = current
            .sponsor_actions
            .get(cat)
            .map(String::as_str)
            .unwrap_or("off");
        if prev != curr {
            items.push(SettingsChangeItem {
                id: format!("sponsor.categories:{cat}"),
                section_label: t(lang, "settings.sponsor.title").to_string(),
                field_label: t(lang, sponsor_category_label_key(cat)).to_string(),
                before_text: t(lang, sponsor_action_label_key(prev)).to_string(),
                after_text: t(lang, sponsor_action_label_key(curr)).to_string(),
                note: None,
            });
        }
    }

    // 8. フィード
    push_toggle(
        &mut items,
        "feed.show_shorts",
        "settings.feed.title",
        "settings.feed.showShorts",
        saved.feed_show_shorts,
        current.feed_show_shorts,
    );
    push_toggle(
        &mut items,
        "feed.notify_new",
        "settings.feed.title",
        "settings.feed.notifyNew",
        saved.feed_notify_new,
        current.feed_notify_new,
    );
    push_toggle(
        &mut items,
        "feed.auto_read_played",
        "settings.feed.title",
        "settings.feed.autoReadPlayed",
        saved.feed_auto_read_played,
        current.feed_auto_read_played,
    );
    let saved_days = saved.feed_auto_read_days.trim();
    let curr_days = current.feed_auto_read_days.trim();
    if saved_days != curr_days {
        items.push(SettingsChangeItem {
            id: "feed.auto_read_days".to_string(),
            section_label: t(lang, "settings.feed.title").to_string(),
            field_label: t(lang, "settings.feed.autoReadDays").to_string(),
            before_text: or_empty(saved_days),
            after_text: if curr_days.is_empty() {
                t(lang, "settings.value.resetZero").to_string()
            } else {
                curr_days.to_string()
            },
            note: None,
        });
    }

    // 9. ライブ待機
    push_select(
        &mut items,
        "live_wait.action",
        "settings.livewait.title",
        "settings.livewait.action",
        &saved.live_wait_action,
        &current.live_wait_action,
        &|v| t(lang, live_wait_action_label_key(v)).to_string(),
    );

    // 10. ショートカット
    push_toggle(
        &mut items,
        "ui.shortcuts",
        "settings.shortcuts.title",
        "settings.shortcuts.enabled",
        saved.shortcuts_on,
        current.shortcuts_on,
    );

    // 11. チャットポップアップ
    push_toggle(
        &mut items,
        "chat.popup_show_author",
        "settings.chatpopup.title",
        "settings.chatpopup.showAuthor",
        saved.chat_show_author,
        current.chat_show_author,
    );
    push_trimmed(
        &mut items,
        "chat.popup_font_size",
        "settings.chatpopup.title",
        "settings.chatpopup.fontSize",
        &saved.chat_font_size,
        &current.chat_font_size,
        &|v, is_after| optional_reset_text(v, is_after, "14"),
    );
    push_trimmed(
        &mut items,
        "chat.popup_opacity",
        "settings.chatpopup.title",
        "settings.chatpopup.opacity",
        &saved.chat_opacity,
        &current.chat_opacity,
        &|v, is_after| optional_reset_text(v, is_after, "1.0"),
    );
    push_toggle(
        &mut items,
        "chat.popup_close_on_end",
        "settings.chatpopup.title",
        "settings.chatpopup.closeOnEnd",
        saved.chat_close_on_end,
        current.chat_close_on_end,
    );

    // 12. 表示
    push_select(
        &mut items,
        "ui.theme",
        "settings.ui.title",
        "settings.ui.theme",
        &saved.ui_theme,
        &current.ui_theme,
        &|v| t(lang, theme_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.density",
        "settings.ui.title",
        "settings.ui.density",
        &saved.ui_density,
        &current.ui_density,
        &|v| t(lang, density_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.font_family",
        "settings.ui.title",
        "settings.ui.fontFamily",
        &saved.ui_font_family,
        &current.ui_font_family,
        &|v| t(lang, font_family_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.language",
        "settings.ui.title",
        "settings.ui.language",
        &saved.ui_language,
        &current.ui_language,
        &|v| t(lang, language_label_key(v)).to_string(),
    );
    push_toggle(
        &mut items,
        "ui.confirm_unsaved",
        "settings.ui.title",
        "settings.ui.confirmUnsaved",
        saved.confirm_unsaved,
        current.confirm_unsaved,
    );

    // 13. 依存コマンド
    push_trimmed(
        &mut items,
        "ytdlp.path",
        "settings.deps.title",
        "settings.deps.ytdlpPath",
        &saved.ytdlp_path,
        &current.ytdlp_path,
        &|v, _| or_empty(v),
    );
    push_trimmed(
        &mut items,
        ytb_core::yt::SETTING_DENO_PATH,
        "settings.deps.title",
        "settings.deps.denoPath",
        &saved.deno_path,
        &current.deno_path,
        &|v, _| or_empty(v),
    );
    // 秘匿設定は平文を出さずマスク表示する
    push_masked_secret(
        &mut items,
        "ytdlp.po_token",
        "settings.deps.poToken",
        &saved.po_token,
        &current.po_token,
        lang,
    );
    push_masked_secret(
        &mut items,
        "youtube.api_key",
        "settings.deps.youtubeApiKey",
        &saved.youtube_api_key,
        &current.youtube_api_key,
        lang,
    );
    push_masked_secret_in_section(
        &mut items,
        ytb_core::twitch::auth::SETTING_TWITCH_CLIENT_ID,
        "settings.twitch.title",
        "settings.twitch.clientId",
        &saved.twitch_client_id,
        &current.twitch_client_id,
        lang,
    );

    items
}

fn push_masked_secret(
    items: &mut Vec<SettingsChangeItem>,
    id: &str,
    field: &'static str,
    saved: &str,
    current: &str,
    lang: Language,
) {
    push_masked_secret_in_section(
        items,
        id,
        "settings.deps.title",
        field,
        saved,
        current,
        lang,
    );
}

fn push_masked_secret_in_section(
    items: &mut Vec<SettingsChangeItem>,
    id: &str,
    section: &'static str,
    field: &'static str,
    saved: &str,
    current: &str,
    lang: Language,
) {
    let s = saved.trim();
    let c = current.trim();
    if s == c {
        return;
    }
    let before_text = if s.is_empty() {
        t(lang, "settings.value.empty").to_string()
    } else {
        t(lang, "settings.value.masked").to_string()
    };
    let after_text = if c.is_empty() {
        t(lang, "settings.value.empty").to_string()
    } else if !s.is_empty() {
        t(lang, "settings.value.maskedChanged").to_string()
    } else {
        t(lang, "settings.value.masked").to_string()
    };
    items.push(SettingsChangeItem {
        id: id.to_string(),
        section_label: t(lang, section).to_string(),
        field_label: t(lang, field).to_string(),
        before_text,
        after_text,
        note: None,
    });
}
