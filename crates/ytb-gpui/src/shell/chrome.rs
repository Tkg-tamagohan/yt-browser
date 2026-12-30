//! テーマ・密度・フォント・言語・トースト・`SetupWizard`・依存検出・ナビバー描画（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、親 `shell/mod.rs` の共通型および `impl ShellView` メソッド経由で連携する。

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{div, img, prelude::*, px, Context, IntoElement, SharedString, Window};
use ytb_core::deps::managed::{
    install_managed_tool, InstallCancel, ManagedInstallError, ManagedInstallPhase, ManagedTool,
};
use ytb_core::deps::{collect_deps_status, SETTING_SETUP_DEPS_SHOWN};
use ytb_core::model::YtDlpStatus;
use ytb_core::yt;

use crate::components::button::{button, ButtonVariant};
use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{t, t_fmt, Language};
use crate::logic::deps_install::{
    format_download_progress, install_event_channel, is_managed_tool_path,
    managed_tool_for_dep_name, phase_label_key, sanitize_error_message, setting_overrides_managed,
    ManagedInstallErrorKind, ManagedToolOverride, ManagedToolOverrides, ToolInstallState,
};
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
            if let Some(sb) = &entry.seek_bar {
                let pos = entry.state.position;
                let dur = entry.state.duration;
                sb.update(cx, |sb, cx| {
                    sb.update_state(pos, dur, theme, show, cx);
                });
            }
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
        self.toast_overlay.update(cx, |v, cx| {
            v.set_lang(lang, cx);
        });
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
            if let Some(sb) = &entry.seek_bar {
                sb.update(cx, |sb, cx| {
                    sb.set_lang(lang, cx);
                });
            }
        }
        self.sync_overlay_meta_for_active_cards(None, cx);
        cx.notify();
    }

    pub(super) fn apply_sponsor_show_segments(&mut self, show: bool, cx: &mut Context<Self>) {
        self.sponsor_show_segments = show;
        let theme = self.theme;
        for entry in self.cards.values() {
            if let Some(sb) = &entry.seek_bar {
                let pos = entry.state.position;
                let dur = entry.state.duration;
                sb.update(cx, |sb, cx| {
                    sb.update_state(pos, dur, theme, show, cx);
                });
            }
        }
        self.sync_overlay_meta_for_active_cards(None, cx);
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
                // 既存の節検索フィルタを解除し、依存ツールとデータ保守カテゴリへ直接遷移する（FR-95）
                self.settings.filter_query.clear();
                self.settings.active_category = Some(open_deps_target_category());
                self.reset_settings_scroll(cx);
                self.settings
                    .filter_input
                    .update(cx, |i, cx| i.set_text("", cx));
                self.switch_tab(NavTab::Settings, cx);
                self.refresh_deps_status(cx);
            }
            ToastAction::OpenLogs => {
                let fut = platform::create_and_reveal_dir_async(&self.paths.log_dir);
                cx.spawn(async move |this, cx| {
                    if let Err(e) = fut.await {
                        tracing::warn!(error = %e, "ログフォルダを開けませんでした");
                        let _ = this.update(cx, |this, cx| {
                            this.push_toast(
                                t_fmt(this.lang, "toast.openFolderFailed", &[("message", &e)]),
                                ToastKind::Danger,
                                cx,
                            );
                        });
                    }
                })
                .detach();
            }
            ToastAction::OpenFolder(path) => {
                let target = path.parent().unwrap_or(&path);
                let fut = platform::reveal_path_async(target);
                cx.spawn(async move |this, cx| {
                    if let Err(e) = fut.await {
                        tracing::warn!(error = %e, "フォルダを開けませんでした");
                        let _ = this.update(cx, |this, cx| {
                            this.push_toast(
                                t_fmt(this.lang, "toast.openFolderFailed", &[("message", &e)]),
                                ToastKind::Danger,
                                cx,
                            );
                        });
                    }
                })
                .detach();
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
        let managed_bin_dir = self.paths.managed_bin_dir.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let list = collect_deps_status(&db, &resolver).await;
                    let overrides = tokio::task::spawn_blocking(move || {
                        let ytdlp_setting = db.setting_get(yt::SETTING_YTDLP_PATH).ok().flatten();
                        let deno_setting = db.setting_get(yt::SETTING_DENO_PATH).ok().flatten();
                        let bundled_ytdlp = std::env::current_exe()
                            .ok()
                            .and_then(|p| p.parent().map(Path::to_path_buf))
                            .is_some_and(|dir| {
                                yt::managed_executable(&dir, yt::YTDLP_PROGRAM).is_some()
                            });
                        let yt_dlp = if setting_overrides_managed(
                            ManagedTool::YtDlp,
                            ytdlp_setting.as_deref(),
                            &managed_bin_dir,
                        ) {
                            ManagedToolOverride::Setting(yt::SETTING_YTDLP_PATH)
                        } else if bundled_ytdlp {
                            ManagedToolOverride::Bundled
                        } else {
                            ManagedToolOverride::None
                        };
                        let deno = if setting_overrides_managed(
                            ManagedTool::Deno,
                            deno_setting.as_deref(),
                            &managed_bin_dir,
                        ) {
                            ManagedToolOverride::Setting(yt::SETTING_DENO_PATH)
                        } else {
                            ManagedToolOverride::None
                        };
                        ManagedToolOverrides { yt_dlp, deno }
                    })
                    .await
                    .unwrap_or_default();
                    (list, overrides)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.deps_req != req {
                    return;
                }
                view.deps_loading = false;
                match res {
                    Ok((list, overrides)) => {
                        view.deps_list = list;
                        view.deps_overrides = overrides;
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
        if self.ytdlp_updating || self.deps_install.is_any_running() {
            return;
        }
        enum YtDlpUpdateOutcome {
            DelegateManaged,
            Updated(Result<String, yt::YtError>),
        }
        self.ytdlp_updating = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let managed_bin_dir = self.paths.managed_bin_dir.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let Some(path) = resolver.resolve(&db).await else {
                        return YtDlpUpdateOutcome::Updated(Err(yt::YtError::NotFound));
                    };
                    if is_managed_tool_path(ManagedTool::YtDlp, Path::new(&path), &managed_bin_dir)
                    {
                        return YtDlpUpdateOutcome::DelegateManaged;
                    }
                    YtDlpUpdateOutcome::Updated(yt::update(&path).await)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ytdlp_updating = false;
                match res {
                    Ok(YtDlpUpdateOutcome::DelegateManaged) => {
                        view.start_managed_tool_install(ManagedTool::YtDlp, cx);
                        return;
                    }
                    Ok(YtDlpUpdateOutcome::Updated(Ok(out))) => {
                        view.players.refresh_prefetch_all();
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updated", &[("output", &out)]),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_ytdlp_status(cx);
                        view.refresh_deps_status(cx);
                    }
                    Ok(YtDlpUpdateOutcome::Updated(Err(e))) => {
                        let msg = sanitize_error_message(&e.to_string());
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updateFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = sanitize_error_message(&e.to_string());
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

    /// ユーザーの明示操作から `yt-dlp` / `deno` の管理導入・更新を開始する。
    pub(super) fn start_managed_tool_install(&mut self, tool: ManagedTool, cx: &mut Context<Self>) {
        if self.ytdlp_updating || !self.deps_install.begin(tool) {
            return;
        }
        let cancel = InstallCancel::new();
        let (producer, consumer, mut rx) = install_event_channel(cancel.clone());
        self.deps_install_cancel = Some(cancel.clone());
        let cancel_worker = cancel.clone();
        let http = self.http_clients.clone();
        let bin_dir = self.paths.managed_bin_dir.clone();
        let rt = self.rt_handle.clone();
        let install_task = rt.spawn(async move {
            let on_event = |ev| producer.send(ev);
            let res = install_managed_tool(&http, tool, &bin_dir, &on_event, &cancel_worker).await;
            drop(producer);
            res
        });

        cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                let resolved = consumer.resolve(ev);
                let updated = this.update(cx, |view, cx| {
                    view.deps_install.apply_event(&resolved);
                    cx.notify();
                });
                if updated.is_err() {
                    cancel.cancel();
                    break;
                }
            }
            let res = install_task.await;
            let _ = this.update(cx, |view, cx| {
                view.finish_managed_tool_install(tool, res, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// 進行中の管理導入へキャンセルを指示する。
    pub(super) fn cancel_managed_tool_install(
        &mut self,
        tool: ManagedTool,
        cx: &mut Context<Self>,
    ) {
        if self.deps_install.request_cancel(tool) {
            if let Some(cancel) = &self.deps_install_cancel {
                cancel.cancel();
            }
            cx.notify();
        }
    }

    fn finish_managed_tool_install(
        &mut self,
        tool: ManagedTool,
        res: Result<Result<PathBuf, ManagedInstallError>, tokio::task::JoinError>,
        cx: &mut Context<Self>,
    ) {
        let _ = self.deps_install_cancel.take();
        match res {
            Ok(Ok(path)) => {
                self.deps_install.finish_ok(tool);
                self.players.refresh_prefetch_all();
                let path_s = path.display().to_string();
                self.push_toast(
                    t_fmt(
                        self.lang,
                        "deps.install.succeeded",
                        &[("tool", tool.program()), ("path", &path_s)],
                    ),
                    ToastKind::Success,
                    cx,
                );
            }
            Ok(Err(err)) => {
                let kind = ManagedInstallErrorKind::from_error(&err);
                let msg = sanitize_error_message(&err.to_string());
                self.deps_install.finish_err(tool, kind, &msg);
                match kind {
                    ManagedInstallErrorKind::Cancelled => {
                        self.push_toast(
                            t_fmt(
                                self.lang,
                                "deps.install.cancelled",
                                &[("tool", tool.program())],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    ManagedInstallErrorKind::ReplaceBusy => {
                        self.push_toast(
                            t_fmt(
                                self.lang,
                                "deps.install.replaceBusyToast",
                                &[("tool", tool.program())],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    _ => {
                        self.push_toast(
                            t_fmt(
                                self.lang,
                                "deps.install.failed",
                                &[("tool", tool.program()), ("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            }
            Err(join_err) => {
                let msg = sanitize_error_message(&join_err.to_string());
                self.deps_install
                    .finish_err(tool, ManagedInstallErrorKind::Other, &msg);
                self.push_toast(
                    t_fmt(
                        self.lang,
                        "deps.install.failed",
                        &[("tool", tool.program()), ("message", &msg)],
                    ),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        // 成功・失敗・キャンセルを問わず依存検出を再評価し、yt-dlp 時は再生タブ状態も更新する
        self.refresh_deps_status(cx);
        if tool == ManagedTool::YtDlp {
            self.refresh_ytdlp_status(cx);
        }
        cx.notify();
    }

    // =========================================================================
    // 描画ヘルパ
    // =========================================================================

    fn dismiss_overlays_on_nav_mouse_down(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        capture_prev_focus: bool,
    ) {
        if capture_prev_focus {
            self.capture_mouse_down_prev_focus(window, cx);
        } else {
            self.mouse_down_prev_focus = None;
        }
        // 競合オーバーレイ閉鎖より先に TextInput のフォーカス・IME 未確定状態を解除する
        self.blur_any_focused_text_input(window, cx);
        self.close_video_context_menu(cx);
        self.close_feed_dropdown(cx);
        self.close_play_dropdown(cx);
    }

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
                    .rounded_sm()
                    .border_1()
                    .border_color(gpui::transparent_black())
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
                    .track_focus(&self.nav_tab_focus[tab as usize])
                    .focus(move |s| s.border_color(theme.accent_bright))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.dismiss_overlays_on_nav_mouse_down(window, cx, true);
                        }),
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.dismiss_overlays_on_nav_mouse_down(window, cx, false);
                        }),
                    )
                    .on_key_down(
                        cx.listener(move |this, ev: &gpui::KeyDownEvent, window, cx| {
                            if crate::components::button::is_activate_key(ev.keystroke.key.as_str())
                            {
                                cx.stop_propagation();
                                this.request_switch_tab(tab, window, cx);
                            }
                        }),
                    )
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
        let any_install_running = self.deps_install.is_any_running() || self.ytdlp_updating;

        let mut container = div().flex().flex_col().gap_2();
        if self.deps_loading && self.deps_list.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "deps.loading").to_string()),
            );
        }
        for (idx, dep) in self.deps_list.iter().enumerate() {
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
            let tool = managed_tool_for_dep_name(&dep.name);
            let is_managed = dep.detected
                && tool.zip(dep.path.as_deref()).is_some_and(|(t, p)| {
                    is_managed_tool_path(t, Path::new(p), &self.paths.managed_bin_dir)
                });
            let detail = match (&dep.version, &dep.path) {
                (Some(v), Some(p)) => format!("{v} — {p}"),
                (Some(v), None) => v.clone(),
                (None, Some(p)) => p.clone(),
                (None, None) => "—".to_string(),
            };
            let mut badges = div().flex().items_center().gap_1p5().flex_shrink_0();
            if is_managed {
                badges = badges.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "deps.managedBadge").to_string()),
                );
            }
            badges = badges.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(badge_color)
                    .text_xs()
                    .text_color(badge_color)
                    .child(badge_text.to_string()),
            );

            let mut item = div()
                .p_2()
                .rounded_sm()
                .bg(theme.bg_inset)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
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
                                .child({
                                    let detail_tooltip = detail.clone();
                                    let el = div()
                                        .id(("deps-detail", idx))
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .truncate()
                                        .child(detail);
                                    if detail_tooltip != "—" {
                                        el.tooltip(crate::components::tooltip::text_tooltip(
                                            detail_tooltip,
                                            theme,
                                        ))
                                    } else {
                                        el
                                    }
                                }),
                        )
                        .child(badges),
                );

            if let Some(tool) = tool {
                match self.deps_install.tool_state(tool) {
                    ToolInstallState::Running {
                        phase,
                        downloaded,
                        total,
                        cancel_requested,
                    } => {
                        let mut status_text = t(lang, phase_label_key(*phase)).to_string();
                        if *phase == ManagedInstallPhase::Downloading {
                            status_text.push(' ');
                            status_text.push_str(&format_download_progress(*downloaded, *total));
                        }
                        let cancel_label = if *cancel_requested {
                            t(lang, "deps.install.cancelling")
                        } else {
                            t(lang, "deps.install.cancel")
                        };
                        item = item.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(div().text_xs().text_color(theme.fg_dim).child(status_text))
                                .child(button(
                                    ("deps-cancel", idx),
                                    cancel_label,
                                    ButtonVariant::Ghost,
                                    *cancel_requested,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.cancel_managed_tool_install(tool, cx);
                                    }),
                                )),
                        );
                    }
                    ToolInstallState::Idle | ToolInstallState::Failed { .. } => {
                        if let ToolInstallState::Failed { kind, message } =
                            self.deps_install.tool_state(tool)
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
                            item = item
                                .child(div().text_xs().text_color(theme.danger).child(err_text));
                        }
                        if !dep.detected {
                            let tool_override = self.deps_overrides.for_tool(tool);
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
                                item = item.child(
                                    div().text_xs().text_color(theme.fg_muted).child(notice),
                                );
                            } else {
                                item = item.child(div().flex().justify_end().child(button(
                                    ("deps-install", idx),
                                    t(lang, "deps.install.button"),
                                    ButtonVariant::Primary,
                                    any_install_running,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.start_managed_tool_install(tool, cx);
                                    }),
                                )));
                            }
                        } else if is_managed {
                            item = item.child(div().flex().justify_end().child(button(
                                ("deps-install", idx),
                                t(lang, "deps.install.reinstall"),
                                ButtonVariant::Ghost,
                                any_install_running,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.start_managed_tool_install(tool, cx);
                                }),
                            )));
                        }
                    }
                }
            }
            container = container.child(item);
        }
        container.child(div().flex().justify_end().child(button(
            "deps-recheck",
            if self.deps_loading {
                t(lang, "deps.loading")
            } else {
                t(lang, "deps.recheck")
            },
            ButtonVariant::Ghost,
            self.deps_loading,
            theme,
            cx.listener(|this, _, _, cx| {
                this.refresh_deps_status(cx);
            }),
        )))
    }
}

/// `ToastAction::OpenDeps` 遷移先の設定カテゴリを返す。
pub(super) fn open_deps_target_category() -> crate::logic::settings::SettingsCategory {
    crate::logic::settings::SettingsCategory::DepsAndData
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::settings::SettingsCategory;

    /// CH-OPEN-DEPS-01: `ToastAction::OpenDeps` が `DepsAndData` カテゴリへ遷移し、失敗通知キーが JA/EN 双方に定義されている。
    #[test]
    fn ch_open_deps_01_target_category_and_open_folder_error_key() {
        assert_eq!(open_deps_target_category(), SettingsCategory::DepsAndData);
        let ja = t(Language::Ja, "toast.openFolderFailed");
        let en = t(Language::En, "toast.openFolderFailed");
        assert!(ja.contains("{message}") && ja != "toast.openFolderFailed");
        assert!(en.contains("{message}") && en != "toast.openFolderFailed");
    }
}
