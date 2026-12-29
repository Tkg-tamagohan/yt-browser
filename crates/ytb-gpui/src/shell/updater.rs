//! ネイティブ自動更新の非同期オーケストレーション・更新モーダル連携（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、`shell/mod.rs` の共通型および `self.*` 経由で連携する。

use std::rc::Rc;

use gpui::{Context, IntoElement, Window};

use crate::components::toast::ToastKind;
use crate::i18n::{t, t_fmt};
use crate::logic::updater::{UpdateCheckOrigin, UpdateNotification};
use crate::pages::updater::render_update_modal;
use crate::platform;

use super::ShellView;

/// `this.update` が失敗（ウィンドウ破棄等）した場合に検証済み一時インストーラーを削除する。
fn cleanup_temp_installer_if_update_dropped(
    update_failed: bool,
    installer_path: Option<&std::path::Path>,
) {
    if update_failed {
        if let Some(path) = installer_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl ShellView {
    /// 起動時の自動更新確認（1 セッション 1 回）。
    ///
    /// 開発ビルド（`cfg!(debug_assertions)`）、`isolated_perf`、または `custom_data_dir` では
    /// 外部通信および自動モーダル表示を自動抑止する（`M5 == 0.0 回/分` を維持）。
    pub(super) fn updater_check_at_startup(&mut self, cx: &mut Context<Self>) {
        if !self.app_update.begin_startup_check(
            cfg!(debug_assertions),
            self.paths.isolated_perf,
            self.paths.custom_data_dir,
        ) {
            return;
        }
        self.spawn_update_check(UpdateCheckOrigin::Startup, cx);
    }

    /// `/settings` の「今すぐ確認」ボタンからの手動更新確認。
    pub(super) fn updater_check_manual(&mut self, cx: &mut Context<Self>) {
        if !self.app_update.begin_check() {
            return;
        }
        cx.notify();
        self.spawn_update_check(UpdateCheckOrigin::Manual, cx);
    }

    fn spawn_update_check(&mut self, origin: UpdateCheckOrigin, cx: &mut Context<Self>) {
        let http = self.http_clients.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { ytb_core::updater::check_update(&http, None).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                let (notice, modal_opened) = match res {
                    Ok(Ok(found)) => view.app_update.finish_check_ok(origin, found),
                    Ok(Err(err)) => (
                        view.app_update.finish_check_err(origin, err.to_string()),
                        false,
                    ),
                    Err(join_err) => (
                        view.app_update
                            .finish_check_err(origin, join_err.to_string()),
                        false,
                    ),
                };

                if modal_opened {
                    // 非 Window 経路からの更新モーダル起動:
                    // 競合オーバーレイ閉鎖前に即時 MS-IME 未確定解除を行い、
                    // 次フレーム ShellView::render の window.defer で背面 blur + モーダル focus を行う。
                    view.clear_all_text_input_marked_text(cx);
                    view.close_video_context_menu(cx);
                    view.close_feed_dropdown(cx);
                    view.close_play_dropdown(cx);
                    view.players.hover_prefetch_cancel_all();
                    view.update_modal_focus_index = 0;
                    view.update_modal_focus_state.request_deferred_focus();
                }

                view.emit_update_notification(notice, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 更新モーダルを「後で」・`Escape`・`DismissModal` で閉じる（適用中は抑止）。
    pub(super) fn updater_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.app_update.dismiss() {
            return;
        }
        self.update_modal_focus_state.clear();
        self.update_modal_focus_index = 0;
        if self.is_settings_modal_open() {
            self.settings_leave_modal_focus_state.clear();
            if self.settings_ops_confirm.is_some() {
                self.settings_ops_confirm_focus_index = 0;
            } else {
                self.settings_leave_modal_focus_index = 0;
            }
            window.focus(&self.settings_leave_modal_focus, cx);
        } else {
            window.blur(cx);
            self.restore_modal_prev_focus_after_blur(window, cx);
        }
        self.clear_all_text_input_marked_text(cx);
        cx.notify();
    }

    /// 更新モーダルの「更新する」押下: ダウンロード → minisign 署名検証 → NSIS 終了後起動予約 → `cx.quit()`。
    pub(super) fn updater_apply(&mut self, cx: &mut Context<Self>) {
        let ops_busy = self.settings.mgmt.ops_busy.is_active()
            || self.deps_install.is_any_running()
            || self.ytdlp_updating;
        let Some(update) = self.app_update.begin_apply(
            self.settings.saving,
            ops_busy,
            self.settings.mgmt.ops_dialog_open,
            self.is_settings_modal_open(),
        ) else {
            return;
        };
        self.update_modal_focus_state.clear();
        self.update_modal_focus_index = 0;
        cx.notify();

        let http = self.http_clients.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    ytb_core::updater::download_and_verify_installer(&http, &update).await
                })
                .await;
            let installer_to_cleanup = res
                .as_ref()
                .ok()
                .and_then(|inner| inner.as_ref().ok())
                .cloned();
            let update_res = this.update(cx, |view, cx| match res {
                Ok(Ok(installer_path)) => {
                    if let Err(err) =
                        platform::schedule_pending_installer_and_quit(installer_path.clone(), cx)
                    {
                        let _ = std::fs::remove_file(&installer_path);
                        let notice = view.app_update.fail_apply(err);
                        view.emit_update_notification(notice, cx);
                        cx.notify();
                    }
                }
                Ok(Err(err)) => {
                    let notice = view.app_update.fail_apply(err.to_string());
                    view.emit_update_notification(notice, cx);
                    cx.notify();
                }
                Err(join_err) => {
                    let notice = view.app_update.fail_apply(join_err.to_string());
                    view.emit_update_notification(notice, cx);
                    cx.notify();
                }
            });
            cleanup_temp_installer_if_update_dropped(
                update_res.is_err(),
                installer_to_cleanup.as_deref(),
            );
        })
        .detach();
    }

    fn emit_update_notification(&mut self, notice: UpdateNotification, cx: &mut Context<Self>) {
        match notice {
            UpdateNotification::None => {}
            UpdateNotification::Found { version } => {
                self.push_toast(
                    t_fmt(self.lang, "update.found", &[("version", &version)]),
                    ToastKind::Info,
                    cx,
                );
            }
            UpdateNotification::UpToDate => {
                self.push_toast(t(self.lang, "update.upToDate"), ToastKind::Info, cx);
            }
            UpdateNotification::CheckFailed { message } => {
                self.push_toast(
                    t_fmt(self.lang, "update.failed", &[("message", &message)]),
                    ToastKind::Danger,
                    cx,
                );
            }
            UpdateNotification::InstallFailed { message } => {
                self.push_toast(
                    t_fmt(self.lang, "update.installFailed", &[("message", &message)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
    }

    /// 全タブ共通のアプリ更新確認モーダルを描画する。
    pub(super) fn render_update_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(update) = self.app_update.pending.as_ref() else {
            return gpui::div().into_any_element();
        };
        let ops_busy = self.settings.mgmt.ops_busy.is_active()
            || self.deps_install.is_any_running()
            || self.ytdlp_updating;
        let apply_disabled = !self.app_update.can_apply_update(
            self.settings.saving,
            ops_busy,
            self.settings.mgmt.ops_dialog_open,
            self.is_settings_modal_open(),
        );
        let e_focus = cx.entity().clone();
        let e_dismiss = cx.entity().clone();
        let e_apply = cx.entity().clone();
        render_update_modal(
            &self.update_modal_focus,
            update,
            self.app_update.installing,
            apply_disabled,
            self.update_modal_focus_index,
            self.theme,
            self.lang,
            Rc::new(move |idx, _win, cx| {
                e_focus.update(cx, |this, cx| {
                    this.update_modal_focus_index = idx;
                    cx.notify();
                });
            }),
            Rc::new(move |win, cx| {
                e_dismiss.update(cx, |this, cx| this.updater_dismiss(win, cx));
            }),
            Rc::new(move |_win, cx| {
                e_apply.update(cx, |this, cx| this.updater_apply(cx));
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    /// GU-04: `this.update` が失敗した場合のみ一時インストーラーを削除し、成功時は保持する。
    #[test]
    fn cleanup_temp_installer_if_update_dropped() {
        let dir = std::env::temp_dir().join(format!(
            "ytb-gpui-updater-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("setup.exe");
        std::fs::write(&file, b"installer").unwrap();

        super::cleanup_temp_installer_if_update_dropped(false, Some(&file));
        assert!(file.exists());

        super::cleanup_temp_installer_if_update_dropped(true, None);
        assert!(file.exists());

        super::cleanup_temp_installer_if_update_dropped(true, Some(&file));
        assert!(!file.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
