//! テーマ・密度・フォント・言語・トースト・`SetupWizard`・依存検出・ナビバー描画（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、親 `shell/mod.rs` の共通型および `impl ShellView` メソッド経由で連携する。

use std::time::Duration;

use gpui::{div, img, prelude::*, px, Context, IntoElement, SharedString, Window};
use ytb_core::deps::{collect_deps_status, SETTING_SETUP_DEPS_SHOWN};
use ytb_core::model::YtDlpStatus;
use ytb_core::yt;

use crate::components::button::{button, ButtonVariant};
use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{t, t_fmt, Language};
use crate::logic::settings_mgmt::{now_epoch_ms, NoticeHistoryEntry};
use crate::nav_icons::{self, nav_icon_source};
use crate::platform;
use crate::theme::{Density, Theme, ThemeMode, UiFontFamily, UiFontGlobal};

use super::{nav_bar_is_compact, NavTab, ShellView, NORMAL_TOAST_DURATION};

impl ShellView {
    // =========================================================================
    // テーマ・密度・フォント・言語・トースト（UI 状態反映専用；DB 書込は workflow::system::settings_set 経由）
    // =========================================================================

    pub(super) fn apply_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        self.theme = Theme::from_mode(mode);
        let theme = self.theme;
        self.play_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.context_menu.input().update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.feed.sync_theme(theme, cx);
        self.search.sync_theme(theme, cx);
        self.library.sync_theme(theme, cx);
        self.settings.sync_theme(theme, cx);
        self.toast_overlay.update(cx, |v, cx| {
            v.set_theme(theme, cx);
        });
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        for panel in self.chat_panels.values() {
            panel.view.update(cx, |v, cx| {
                if v.sync_prefs(theme, lang, tz) {
                    cx.notify();
                }
            });
        }
        let show = self.sponsor_show_segments;
        for entry in self.cards.values() {
            let pos = entry.state.position;
            let dur = entry.state.duration;
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(pos, dur, theme, show, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn apply_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.density = density;
        cx.notify();
    }

    pub(crate) fn apply_ui_font(&mut self, font: UiFontFamily, cx: &mut Context<Self>) {
        self.ui_font = font;
        cx.set_global(UiFontGlobal(font));
        cx.notify();
    }

    pub(super) fn apply_language(&mut self, lang: Language, cx: &mut Context<Self>) {
        self.lang = lang;
        let placeholder = t(lang, "play.input.placeholder");
        self.play_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
        });
        let save_pl_placeholder = t(lang, "library.playlist.newPlaceholder");
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        self.context_menu.input().update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        let bm_placeholder = t(lang, "bookmark.labelPlaceholder");
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_placeholder(bm_placeholder, cx);
        });
        self.feed.sync_theme_and_lang(self.theme, lang, cx);
        self.search.sync_theme_and_lang(self.theme, lang, cx);
        self.library.sync_theme_and_lang(self.theme, lang, cx);
        self.settings.sync_theme_and_lang(self.theme, lang, cx);
        let theme = self.theme;
        let tz = self.tz_offset_minutes;
        for panel in self.chat_panels.values() {
            panel.view.update(cx, |v, cx| {
                if v.sync_prefs(theme, lang, tz) {
                    cx.notify();
                }
            });
        }
        for entry in self.cards.values() {
            entry.seek_bar.update(cx, |sb, cx| {
                sb.set_lang(lang, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn apply_sponsor_show_segments(&mut self, show: bool, cx: &mut Context<Self>) {
        self.sponsor_show_segments = show;
        let theme = self.theme;
        for entry in self.cards.values() {
            let pos = entry.state.position;
            let dur = entry.state.duration;
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(pos, dur, theme, show, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn push_toast(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_with_action(message, kind, None, None, NORMAL_TOAST_DURATION, cx);
    }

    pub(super) fn push_toast_with_action(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        action_label: Option<SharedString>,
        action: Option<ToastAction>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let msg_shared: SharedString = message.into();
        let action_label_for_history = action_label.as_ref().map(|s| s.to_string());
        let id = self.toast_overlay.update(cx, |overlay, cx| {
            overlay.push_with_action(msg_shared.clone(), kind, action_label, action, duration, cx)
        });
        self.notice_history.push(NoticeHistoryEntry {
            id,
            msg: msg_shared.to_string(),
            at_epoch_ms: now_epoch_ms(),
            action_label: action_label_for_history,
        });
        if self.active_tab == NavTab::Settings {
            cx.notify();
        }
    }

    pub(super) fn handle_toast_action(&mut self, action: ToastAction, cx: &mut Context<Self>) {
        match action {
            ToastAction::OpenDeps => {
                // 既存の節検索フィルタ・カテゴリ絞り込みで依存・診断節が隠れないよう解除してから遷移する（FR-95）
                self.settings.filter_query.clear();
                self.settings.active_category = None;
                self.settings.sections_scroll_handle = gpui::ScrollHandle::new();
                self.cancel_autoscroll(cx);
                self.settings
                    .filter_input
                    .update(cx, |i, cx| i.set_text("", cx));
                self.switch_tab(NavTab::Settings, cx);
                self.refresh_deps_status(cx);
            }
            ToastAction::OpenLogs => {
                if let Err(e) = std::fs::create_dir_all(&self.paths.log_dir) {
                    tracing::warn!(error = %e, "ログフォルダの作成に失敗しました");
                } else if let Err(e) = platform::reveal_path(&self.paths.log_dir) {
                    tracing::warn!(error = %e, "ログフォルダを開けませんでした");
                }
            }
            ToastAction::OpenFolder(path) => {
                let target = path.parent().unwrap_or(&path);
                if let Err(e) = platform::reveal_path(target) {
                    tracing::warn!(error = %e, "フォルダを開けませんでした");
                }
            }
            ToastAction::RestoreFavorite(entry) => {
                self.restore_favorite(entry, cx);
            }
            ToastAction::RestoreHistory(entry) => {
                self.restore_history(entry, cx);
            }
            ToastAction::RestorePlaylistItem {
                playlist_id,
                entry,
                lowered_tail_on_remove,
            } => {
                self.library_playlist_restore_item(playlist_id, entry, lowered_tail_on_remove, cx);
            }
            ToastAction::PlayVideo(video_id) => {
                self.play_video_from_toast(video_id, cx);
            }
        }
        cx.notify();
    }

    // =========================================================================
    // SetupWizard & 依存検出 / yt-dlp
    // =========================================================================

    pub(super) fn dismiss_setup_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.setup_open {
            return;
        }
        self.setup_open = false;
        self.setup_modal_focus_index = 0;
        if self.is_update_modal_open() {
            self.update_modal_focus_state.clear();
            self.update_modal_focus_index = 0;
            window.focus(&self.update_modal_focus, cx);
        } else {
            window.blur(cx);
            self.restore_modal_prev_focus_after_blur(window, cx);
        }
        if let Err(e) = self.db.setting_set(SETTING_SETUP_DEPS_SHOWN, "on") {
            tracing::warn!(error = %e, "setup.deps_shown の保存に失敗");
        }
        cx.notify();
    }

    pub(super) fn refresh_deps_status(&mut self, cx: &mut Context<Self>) {
        self.deps_req = self.deps_req.wrapping_add(1);
        let req = self.deps_req;
        self.deps_loading = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { collect_deps_status(&db, &resolver).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.deps_req != req {
                    return;
                }
                view.deps_loading = false;
                match res {
                    Ok(list) => {
                        view.deps_list = list;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        tracing::warn!(error = %msg, "依存ツールの確認タスクに失敗");
                        view.push_toast(
                            t_fmt(view.lang, "deps.loadFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn refresh_ytdlp_status(&mut self, cx: &mut Context<Self>) {
        self.ytdlp_req = self.ytdlp_req.wrapping_add(1);
        let req = self.ytdlp_req;
        self.ytdlp_checking = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let (path, version) = resolver.status(&db).await;
                    YtDlpStatus { path, version }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.ytdlp_req != req {
                    return;
                }
                view.ytdlp_checking = false;
                view.ytdlp_status = res.ok();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_ytdlp_update(&mut self, cx: &mut Context<Self>) {
        if self.ytdlp_updating {
            return;
        }
        self.ytdlp_updating = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let path = resolver.resolve(&db).await.ok_or(yt::YtError::NotFound)?;
                    yt::update(&path).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ytdlp_updating = false;
                match res {
                    Ok(Ok(out)) => {
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updated", &[("output", &out)]),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_ytdlp_status(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updateFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updateFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // =========================================================================
    // 描画ヘルパ
    // =========================================================================

    pub(super) fn render_nav_bar(&self, vp_w: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let compact = nav_bar_is_compact(vp_w);
        let item_gap = if compact { px(4.0) } else { px(6.0) };

        let mut nav_items = div()
            .flex()
            .items_center()
            .min_w_0()
            .when(compact, |el| el.gap_2p5())
            .when(!compact, |el| el.gap_4().flex_shrink_0());
        for tab in NavTab::ALL {
            let active = self.active_tab == tab;
            let label = t(lang, tab.label_key()).to_string();
            let group_name = match tab {
                NavTab::Play => "nav-tab-play",
                NavTab::Feed => "nav-tab-feed",
                NavTab::Search => "nav-tab-search",
                NavTab::Library => "nav-tab-library",
                NavTab::Settings => "nav-tab-settings",
            };
            let icon = img(nav_icon_source(tab.icon_path(active)))
                .w(px(16.0))
                .h(px(16.0))
                .flex_shrink_0()
                .opacity(if active { 1.0 } else { 0.88 })
                .group_hover(group_name, |s| s.opacity(1.0));
            nav_items = nav_items.child(
                div()
                    .id(("ytb-nav", tab as usize))
                    .group(group_name)
                    .flex()
                    .items_center()
                    .gap(item_gap)
                    .text_sm()
                    .whitespace_nowrap()
                    .text_color(if active {
                        theme.nav_active_fg
                    } else {
                        theme.fg_muted
                    })
                    .when(active, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
                    .when(!active, |el| el.hover(move |s| s.text_color(theme.fg)))
                    .active(move |s| s.opacity(0.75))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.request_switch_tab(tab, window, cx);
                    }))
                    .child(icon)
                    .child(label),
            );
        }

        // 共通ナビのキュー入口（右端配置・一時キュー件数バッジ付きトグル）
        let temp_count = self.queue_store.temp_queue().items.len();
        let queue_open = self.queue_store.panel_open;
        let queue_label = if temp_count > 0 {
            format!("{} ({temp_count})", t(lang, "nav.queue"))
        } else {
            t(lang, "nav.queue").to_string()
        };
        let queue_icon_path = if queue_open {
            nav_icons::QUEUE_FILLED
        } else {
            nav_icons::QUEUE
        };
        let queue_icon = img(nav_icon_source(queue_icon_path))
            .w(px(16.0))
            .h(px(16.0))
            .flex_shrink_0()
            .opacity(if queue_open { 1.0 } else { 0.88 })
            .group_hover("nav-tab-queue", |s| s.opacity(1.0));
        let queue_btn = div()
            .id("ytb-nav-queue")
            .group("nav-tab-queue")
            .flex()
            .items_center()
            .gap(item_gap)
            .text_sm()
            .whitespace_nowrap()
            .flex_shrink_0()
            .text_color(if queue_open {
                theme.nav_active_fg
            } else {
                theme.fg_muted
            })
            .when(queue_open, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
            .when(!queue_open, |el| el.hover(move |s| s.text_color(theme.fg)))
            .active(move |s| s.opacity(0.75))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_queue_panel(cx);
                cx.notify();
            }))
            .child(queue_icon)
            .child(queue_label);

        div()
            .w_full()
            .when(compact, |el| el.px_3().gap_2())
            .when(!compact, |el| el.px_6().gap_4())
            .py_3()
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .child(nav_items)
            .child(queue_btn)
    }

    pub(super) fn render_deps_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut container = div().flex().flex_col().gap_2();
        if self.deps_loading {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "deps.loading").to_string()),
            );
        }
        for dep in &self.deps_list {
            let badge_text = if dep.detected {
                t(lang, "deps.ok")
            } else {
                t(lang, "deps.missing")
            };
            let badge_color = if dep.detected {
                theme.success
            } else {
                theme.danger
            };
            let detail = match (&dep.version, &dep.path) {
                (Some(v), Some(p)) => format!("{v} — {p}"),
                (Some(v), None) => v.clone(),
                (None, Some(p)) => p.clone(),
                (None, None) => "-".to_string(),
            };
            container = container.child(
                div()
                    .p_2()
                    .rounded_sm()
                    .bg(theme.bg_inset)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().text_sm().text_color(theme.fg).child(dep.name.clone()))
                            .child(div().text_xs().text_color(theme.fg_muted).child(detail)),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(badge_color)
                            .text_xs()
                            .text_color(badge_color)
                            .child(badge_text.to_string()),
                    ),
            );
        }
        container.child(div().flex().justify_end().child(button(
            "deps-recheck",
            t(lang, "deps.recheck"),
            ButtonVariant::Ghost,
            self.deps_loading,
            theme,
            cx.listener(|this, _, _, cx| {
                this.refresh_deps_status(cx);
            }),
        )))
    }
}
