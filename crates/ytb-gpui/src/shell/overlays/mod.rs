//! 共有オーバーレイ・タブ切替・フォーカス/ショートカット・サムネイル先読み・関連動画・共有メニュー。

mod focus_and_thumbnails;
mod menus_and_dropdowns;
mod modals;
mod video_actions;

use gpui::Context;

use crate::logic::feed::{player_navigate_on_play, SETTING_PLAYER_NAVIGATE_ON_PLAY};
use crate::logic::shortcuts::{shortcuts_enabled, SETTING_UI_SHORTCUTS};

use super::{NavTab, ShellView};

pub(super) use focus_and_thumbnails::ModalPrevFocus;
pub(super) use menus_and_dropdowns::{
    ManagedVideoContextMenu, PlayDropdownKind, PlayDropdownState,
};

impl ShellView {
    // =========================================================================
    // Phase 4-3c 共通動画行・関連動画パネル・コンテキストメニュー・一覧ショートカット
    // =========================================================================

    pub(super) fn switch_tab(&mut self, tab: NavTab, cx: &mut Context<Self>) {
        let changed = self.active_tab != tab;
        self.active_tab = tab;
        if tab != NavTab::Settings {
            // 非 /settings タブへ実際に遷移した際は離脱確認・運用確認モーダルの孤立残留を防ぐ
            self.settings_leave_target = None;
            self.settings_ops_confirm = None;
            self.settings_leave_modal_focus_index = 0;
            self.settings_ops_confirm_focus_index = 0;
            self.settings_leave_modal_focus_state.clear();
        }
        if changed {
            self.main_scroll_handle
                .set_offset(gpui::point(gpui::px(0.0), gpui::px(0.0)));
            self.cancel_all_scrollbar_drags(cx);
            self.cancel_autoscroll(cx);
            self.modal_prev_focus = None;
            self.mouse_down_prev_focus = None;
            self.clear_protected_thumbnail_keys();
            self.close_video_context_menu(cx);
            self.close_feed_dropdown(cx);
            self.close_play_dropdown(cx);
            self.shortcut_selected = None;
            if tab == NavTab::Play {
                // `/` 復帰時は開いている関連動画パネルの行アクション状態と未取得サムネイルを同期する
                self.refresh_all_open_related_video_actions(cx);
                self.ensure_visible_related_thumbnails(cx);
            } else if tab == NavTab::Feed {
                self.feed.initialized = true;
                self.feed_refresh_all(cx);
                self.refresh_feed_video_actions(cx);
            } else if tab == NavTab::Search {
                self.search.session.initialized = true;
                self.search.session.prefetch_guard.clear();
                self.refresh_search_video_actions(cx);
            } else if tab == NavTab::Library {
                self.library_refresh_all(cx);
            } else if tab == NavTab::Settings {
                self.settings_on_enter(cx);
            }
        }
    }

    /// `RecvError::Lagged` 復帰時に `ShellView` が購読する全表示設定（`ui.theme`・`ui.density`・
    /// `ui.font_family`・`ui.language`・`ui.confirm_unsaved`・
    /// `sponsor.show_segments`）を各自の世代ガード付きで DB から非同期再読込する。
    pub(super) fn refresh_display_settings_after_lag(&mut self, cx: &mut Context<Self>) {
        self.ui_theme_req = self.ui_theme_req.wrapping_add(1);
        self.ui_density_req = self.ui_density_req.wrapping_add(1);
        self.ui_font_req = self.ui_font_req.wrapping_add(1);
        self.ui_lang_req = self.ui_lang_req.wrapping_add(1);
        self.confirm_unsaved_req = self.confirm_unsaved_req.wrapping_add(1);
        self.sponsor_show_segments_req = self.sponsor_show_segments_req.wrapping_add(1);
        let theme_req = self.ui_theme_req;
        let density_req = self.ui_density_req;
        let font_req = self.ui_font_req;
        let lang_req = self.ui_lang_req;
        let confirm_req = self.confirm_unsaved_req;
        let seg_req = self.sponsor_show_segments_req;

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let theme_raw = db.setting_get(crate::theme::SETTING_UI_THEME).ok();
                    let density_raw = db.setting_get(crate::theme::SETTING_UI_DENSITY).ok();
                    let font_raw = db.setting_get(crate::theme::SETTING_UI_FONT_FAMILY).ok();
                    let lang_raw = db.setting_get(crate::i18n::SETTING_UI_LANGUAGE).ok();
                    let confirm_raw = db
                        .setting_get(crate::logic::settings::SETTING_UI_CONFIRM_UNSAVED)
                        .ok();
                    let seg_raw = db
                        .setting_get(ytb_core::sponsor::SETTING_SHOW_SEGMENTS)
                        .ok();
                    (
                        theme_raw,
                        density_raw,
                        font_raw,
                        lang_raw,
                        confirm_raw,
                        seg_raw,
                    )
                })
                .await;
            let Ok((theme_raw, density_raw, font_raw, lang_raw, confirm_raw, seg_raw)) = res else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.ui_theme_req == theme_req {
                    if let Some(val) = theme_raw {
                        let mode = crate::theme::ThemeMode::from_setting(val.as_deref());
                        if view.theme_mode != mode {
                            view.apply_theme_mode(mode, cx);
                        }
                    }
                }
                if view.ui_density_req == density_req {
                    if let Some(val) = density_raw {
                        let density = crate::theme::Density::from_setting(val.as_deref());
                        if view.density != density {
                            view.apply_density(density, cx);
                        }
                    }
                }
                if view.ui_font_req == font_req {
                    if let Some(val) = font_raw {
                        let font = crate::theme::UiFontFamily::from_setting(val.as_deref());
                        if view.ui_font != font {
                            view.apply_ui_font(font, cx);
                        }
                    }
                }
                if view.ui_lang_req == lang_req {
                    if let Some(val) = lang_raw {
                        let lang = crate::i18n::Language::from_setting(val.as_deref());
                        if view.lang != lang {
                            view.apply_language(lang, cx);
                        }
                    }
                }
                if view.confirm_unsaved_req == confirm_req {
                    if let Some(val) = confirm_raw {
                        view.confirm_unsaved =
                            crate::logic::settings::ui_confirm_unsaved_enabled(val.as_deref());
                    }
                }
                if view.sponsor_show_segments_req == seg_req {
                    if let Some(val) = seg_raw {
                        let show = ytb_core::util::setting_off_disabled(val);
                        if view.sponsor_show_segments != show {
                            view.apply_sponsor_show_segments(show, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 起動時に `player.navigate_on_play` を非同期読込する（既定 `true`、イベント上書き防止付き）。
    pub(super) fn init_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || {
                    db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY)
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, _| {
                if !view.navigate_on_play_event_seen && view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(raw.as_deref());
                }
            });
        })
        .detach();
    }

    /// DB から `player.navigate_on_play` を再読込して反映する（Lagged 再同期用）。
    pub(super) fn refresh_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, _| {
                if view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(val.as_deref());
                }
            });
        })
        .detach();
    }

    /// 起動時に `ui.shortcuts` を非同期読込する。
    /// 読込完了前に `settings://changed` または後続の `refresh_shortcuts` が走った場合は上書きしない。
    pub(super) fn init_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS).ok().flatten())
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, cx| {
                if !view.shortcuts_event_seen && view.shortcuts_req == req {
                    view.shortcuts_enabled = shortcuts_enabled(raw.as_deref());
                    if !view.shortcuts_enabled {
                        view.shortcut_selected = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// DB から `ui.shortcuts` を再読込して反映する（データインポート後・Lagged 再同期用）。
    pub fn refresh_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.shortcuts_req != req {
                    return;
                }
                view.shortcuts_enabled = shortcuts_enabled(val.as_deref());
                if !view.shortcuts_enabled {
                    view.shortcut_selected = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 起動時に `quality.custom_format`（未設定時は `quality.format` のプリセット外値）を非同期読込する
    /// （イベント上書き防止付き）。
    pub(super) fn init_custom_quality_format(&mut self, cx: &mut Context<Self>) {
        self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
        let req = self.custom_quality_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let custom_raw = db
                        .setting_get(ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT)
                        .ok()
                        .flatten();
                    let fmt_raw = db
                        .setting_get(ytb_core::yt::SETTING_QUALITY_FORMAT)
                        .ok()
                        .flatten();
                    (custom_raw, fmt_raw)
                })
                .await
                .ok();
            let Some((custom_raw, fmt_raw)) = res else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if !view.custom_quality_event_seen && view.custom_quality_req == req {
                    view.custom_quality_format = crate::logic::format::resolve_saved_custom_quality(
                        custom_raw.as_deref(),
                        fmt_raw.as_deref(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// DB から `quality.custom_format` を再読込して反映する（データインポート後・Lagged 再同期用）。
    pub(super) fn refresh_custom_quality_format(&mut self, cx: &mut Context<Self>) {
        self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
        let req = self.custom_quality_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let custom_raw = db.setting_get(ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT)?;
                    let fmt_raw = db.setting_get(ytb_core::yt::SETTING_QUALITY_FORMAT)?;
                    Ok::<_, ytb_core::db::DbError>((custom_raw, fmt_raw))
                })
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some((custom_raw, fmt_raw)) = res else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.custom_quality_req == req {
                    view.custom_quality_format = crate::logic::format::resolve_saved_custom_quality(
                        custom_raw.as_deref(),
                        fmt_raw.as_deref(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::pages::settings::SettingsTextInputSlot;

    use super::focus_and_thumbnails::TextInputSlotId;

    /// TIR-02: マクロ生成された `TextInputSlotId::all()` に重複がなく、直接 13 スロット + `/settings` 16 スロットの全 29 要素を 1 対 1 で網羅していることを検証する。
    #[test]
    fn tir_02_text_input_slot_id_all_is_unique_and_exhaustive() {
        let all = TextInputSlotId::all();
        let unique: HashSet<TextInputSlotId> = all.into_iter().collect();
        assert_eq!(unique.len(), all.len());
        assert_eq!(
            all.len(),
            TextInputSlotId::DIRECT_SLOTS.len() + SettingsTextInputSlot::ALL.len()
        );
        assert_eq!(all.len(), 29);

        // 直接スロットと `/settings` の全 16 スロットが 1 対 1 で含まれること
        for slot in TextInputSlotId::DIRECT_SLOTS {
            assert!(unique.contains(&slot));
        }
        for s in SettingsTextInputSlot::ALL {
            assert!(unique.contains(&TextInputSlotId::Settings(s)));
        }
    }
}
