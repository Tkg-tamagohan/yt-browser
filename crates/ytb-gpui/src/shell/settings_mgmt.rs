//! `/settings` 管理・運用 6 節（カテゴリ・ブロック・NG フィルタ・NG ユーザー・運用・通知履歴）と
//! 運用確認モーダル・インポート後全再同期の非同期オーケストレーション（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、`shell/mod.rs` の共通型および `self.*` 経由で連携する。

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{Context, IntoElement, Window};
use ytb_core::diag::DiagContext;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::i18n::{t, t_fmt};
use crate::logic::async_guard::InFlightPermit;
use crate::logic::settings_mgmt::{
    apply_blocked_list_excluding_unblocking, apply_filter_list_excluding_removing,
    can_cancel_settings_ops_confirm, can_start_settings_ops, diag_file_name, filter_add_ui_actions,
    fmt_bytes, move_category_adjacent, now_epoch_ms, resolve_settings_inputs_disabled,
    upsert_filter_sorted, CategoryReorderNext, OpsConfirmAction, SettingsInputLockState,
    DEFAULT_BACKUP_FILE_NAME,
};
use crate::pages::settings_mgmt::{render_ops_confirm_modal, SettingsMgmtCallbacks};
use crate::platform;

use super::{NavTab, ShellView};

impl ShellView {
    /// `/settings` タブ表示時に管理・運用節の最新一覧（カテゴリ・ブロック・フィルタ・DB サイズ）を取得する。
    pub(super) fn settings_mgmt_on_enter(&mut self, cx: &mut Context<Self>) {
        if !self.settings.mgmt.category_reorder.is_busy() {
            self.settings_load_categories(cx);
        }
        self.settings_load_blocked(cx);
        self.settings_load_filters(cx);
        self.settings_load_db_size(cx);
        self.settings_load_thumb_cache_size(cx);
    }

    /// カテゴリ一覧を DB から再取得する。
    pub(super) fn settings_load_categories(&mut self, cx: &mut Context<Self>) {
        let req = self.settings.mgmt.categories_req.issue();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::list_categories(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.settings.mgmt.categories_req.is_current(req) {
                    return;
                }
                match res {
                    Ok(Ok(cats)) => {
                        view.settings.mgmt.categories = cats;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.categories.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.categories.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// カテゴリを上下ボタンで隣接入れ替えし、`category_reorder` で即時保存する（飛行中直列化＋追い送り）。
    pub(super) fn settings_move_category(
        &mut self,
        index: usize,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        if !move_category_adjacent(&mut self.settings.mgmt.categories, index, delta) {
            return;
        }
        // 進行中の古い `list_categories` 応答で並びを上書きさせない
        self.settings.mgmt.categories_req.invalidate();
        if let Some(seq) = self.settings.mgmt.category_reorder.request_persist() {
            self.settings_spawn_category_reorder(seq, cx);
        }
        cx.notify();
    }

    fn settings_spawn_category_reorder(&mut self, seq: u64, cx: &mut Context<Self>) {
        let ids: Vec<i64> = self.settings.mgmt.categories.iter().map(|c| c.id).collect();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::category_reorder(&ids, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => match view.settings.mgmt.category_reorder.on_persist_ok(seq) {
                    CategoryReorderNext::ResendLatest => {
                        view.settings_spawn_category_reorder(seq, cx);
                    }
                    CategoryReorderNext::Idle | CategoryReorderNext::ReloadFromDb => {
                        cx.notify();
                    }
                },
                Ok(Err(e)) => {
                    if view.settings.mgmt.category_reorder.on_persist_err(seq)
                        == CategoryReorderNext::ReloadFromDb
                    {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.categories.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                        view.settings_load_categories(cx);
                    }
                }
                Err(join_err) => {
                    if view.settings.mgmt.category_reorder.on_persist_err(seq)
                        == CategoryReorderNext::ReloadFromDb
                    {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.categories.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                        view.settings_load_categories(cx);
                    }
                }
            });
        })
        .detach();
    }

    /// ブロック中チャンネル一覧を取得する。
    pub(super) fn settings_load_blocked(&mut self, cx: &mut Context<Self>) {
        let req = self.settings.mgmt.blocked_req.issue();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::filter::blocked_channels(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.settings.mgmt.blocked_req.is_current(req) {
                    return;
                }
                if let Ok(Ok(list)) = res {
                    view.settings.mgmt.blocked = apply_blocked_list_excluding_unblocking(
                        list,
                        &view.settings.mgmt.unblocking_ids,
                    );
                } else {
                    view.settings.mgmt.blocked.clear();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// ブロック中チャンネルを解除し、ローカル一覧へ即時反映する。
    pub(super) fn settings_unblock_channel(
        &mut self,
        channel_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self
            .settings
            .mgmt
            .unblocking_ids
            .try_acquire(channel_id.clone())
        else {
            return;
        };
        cx.notify();

        let cid_for_req = channel_id.clone();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::filter::unblock_channel(&cid_for_req, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                match res {
                    Ok(Ok(())) => {
                        view.settings
                            .mgmt
                            .blocked
                            .retain(|b| b.channel_id != channel_id);
                        view.search.session.blocked_channels.remove(&channel_id);
                        view.feed.invalidate_snapshot_cache();
                        // 世代更新＋最新一覧を再取得し、先行 WAL 読取失効による新規ブロック行欠落を防ぐ
                        view.settings_load_blocked(cx);
                        let display_title = if title.trim().is_empty() {
                            channel_id.as_str()
                        } else {
                            title.as_str()
                        };
                        view.push_toast(
                            t_fmt(view.lang, "blocked.unblocked", &[("title", display_title)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.unblockFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.unblockFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 登録済み NG フィルタ一覧を取得する（`filters` / `ngusers` 双方で共用）。
    pub(super) fn settings_load_filters(&mut self, cx: &mut Context<Self>) {
        let req = self.settings.mgmt.filters_req.issue();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::filter::filter_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.settings.mgmt.filters_req.is_current(req) {
                    return;
                }
                if let Ok(Ok(list)) = res {
                    view.settings.mgmt.filters = apply_filter_list_excluding_removing(
                        list,
                        &view.settings.mgmt.filter_removing_ids,
                    );
                } else {
                    view.settings.mgmt.filters.clear();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `filters` 節から NG フィルタを追加する（登録後 `filters` / `ngusers` を同期再取得）。
    pub(super) fn settings_add_filter(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let pattern = self.settings.mgmt.filter_pattern.trim().to_string();
        if pattern.is_empty() {
            return;
        }
        let Some(permit) = self.settings.mgmt.filter_adding.try_acquire(()) else {
            return;
        };
        let target = self.settings.mgmt.filter_target.clone();
        let affects_feed = target != "chat_author";
        let kind = self.settings.mgmt.filter_kind.clone();
        let captured_import_gen = self.settings.mgmt.import_gen.current();
        cx.notify();

        let db = self.db.clone();
        let ng = self.ng.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::filter::filter_add(&target, &kind, &pattern, &db, &ng).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                let actions = filter_add_ui_actions(
                    matches!(&res, Ok(Ok(_))),
                    captured_import_gen,
                    view.settings.mgmt.import_gen,
                );
                match res {
                    Ok(Ok(added)) => {
                        if affects_feed {
                            view.feed.invalidate_snapshot_cache();
                        }
                        if actions.clear_input {
                            view.settings.mgmt.filter_pattern.clear();
                            view.settings
                                .mgmt
                                .filter_pattern_input
                                .update(cx, |i, cx| i.set_text("", cx));
                        }
                        if actions.upsert_and_reload {
                            upsert_filter_sorted(
                                &mut view.settings.mgmt.filters,
                                added,
                                &view.settings.mgmt.filter_removing_ids,
                            );
                            view.settings_load_filters(cx);
                        }
                        if actions.show_toast {
                            view.push_toast(
                                t(view.lang, "settings.filters.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if actions.show_toast {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.filters.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(join_err) => {
                        if actions.show_toast {
                            let msg = join_err.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.filters.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `ngusers` 節から `chat_author` / `literal` 固定で NG ユーザーを追加する。
    pub(super) fn settings_add_nguser(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let pattern = self.settings.mgmt.nguser_pattern.trim().to_string();
        if pattern.is_empty() {
            return;
        }
        let Some(permit) = self.settings.mgmt.nguser_adding.try_acquire(()) else {
            return;
        };
        let captured_import_gen = self.settings.mgmt.import_gen.current();
        cx.notify();

        let db = self.db.clone();
        let ng = self.ng.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::filter::filter_add("chat_author", "literal", &pattern, &db, &ng).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                let actions = filter_add_ui_actions(
                    matches!(&res, Ok(Ok(_))),
                    captured_import_gen,
                    view.settings.mgmt.import_gen,
                );
                match res {
                    Ok(Ok(added)) => {
                        if actions.clear_input {
                            view.settings.mgmt.nguser_pattern.clear();
                            view.settings
                                .mgmt
                                .nguser_pattern_input
                                .update(cx, |i, cx| i.set_text("", cx));
                        }
                        if actions.upsert_and_reload {
                            upsert_filter_sorted(
                                &mut view.settings.mgmt.filters,
                                added,
                                &view.settings.mgmt.filter_removing_ids,
                            );
                            view.settings_load_filters(cx);
                        }
                        if actions.show_toast {
                            view.push_toast(
                                t(view.lang, "settings.ngusers.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if actions.show_toast {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.ngusers.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(join_err) => {
                        if actions.show_toast {
                            let msg = join_err.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.ngusers.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// NG フィルタ／NG ユーザーを削除し、共有一覧から即時除外する。
    pub(super) fn settings_remove_filter(
        &mut self,
        id: i64,
        from_ngusers: bool,
        cx: &mut Context<Self>,
    ) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self.settings.mgmt.filter_removing_ids.try_acquire(id) else {
            return;
        };
        cx.notify();

        let db = self.db.clone();
        let ng = self.ng.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::filter::filter_remove(id, &db, &ng).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                match res {
                    Ok(Ok(())) => {
                        if !from_ngusers {
                            view.feed.invalidate_snapshot_cache();
                        }
                        view.settings.mgmt.filters.retain(|f| f.id != id);
                        // 世代更新＋最新一覧を再取得し、並走した追加行や先行読取の欠落を防ぐ
                        view.settings_load_filters(cx);
                        let key = if from_ngusers {
                            "settings.ngusers.removed"
                        } else {
                            "settings.filters.removed"
                        };
                        view.push_toast(t(view.lang, key).to_string(), ToastKind::Info, cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        let key = if from_ngusers {
                            "settings.ngusers.removeFailed"
                        } else {
                            "settings.filters.removeFailed"
                        };
                        view.push_toast(
                            t_fmt(view.lang, key, &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        let key = if from_ngusers {
                            "settings.ngusers.removeFailed"
                        } else {
                            "settings.filters.removeFailed"
                        };
                        view.push_toast(
                            t_fmt(view.lang, key, &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// DB サイズを取得する。
    pub(super) fn settings_load_db_size(&mut self, cx: &mut Context<Self>) {
        let req = self.settings.mgmt.db_size_req.issue();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::system::db_size(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.settings.mgmt.db_size_req.is_current(req) {
                    return;
                }
                match res {
                    Ok(Ok(size)) => {
                        view.settings.mgmt.db_bytes = Some(size.bytes);
                    }
                    Ok(Err(e)) => {
                        view.settings.mgmt.db_bytes = None;
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.dbSize.failed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        view.settings.mgmt.db_bytes = None;
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.dbSize.failed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn default_dialog_dir(&self) -> PathBuf {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.data_dir.clone())
    }

    /// 読込・一括保存・秘匿値破棄・運用操作／ダイアログの実行中状態に応じて
    /// フォーム入力およびフィルタ／NG ユーザー入力の有効/無効を同期する。
    pub(super) fn sync_form_inputs_for_ops(&self, cx: &mut Context<Self>) {
        let disabled = resolve_settings_inputs_disabled(SettingsInputLockState {
            initialized: self.settings.initialized,
            loading: self.settings.loading,
            saving: self.settings.saving,
            discarding_secret_keys_empty: self.settings.discarding_secret_keys.is_empty(),
            ops_busy: self.settings.mgmt.ops_busy.is_active(),
            ops_dialog_open: self.settings.mgmt.ops_dialog_open,
        });
        self.settings
            .set_form_inputs_disabled(disabled.form_inputs_disabled, cx);
        self.settings.mgmt.filter_pattern_input.update(cx, |i, cx| {
            i.set_disabled(disabled.mgmt_inputs_disabled, cx)
        });
        self.settings.mgmt.nguser_pattern_input.update(cx, |i, cx| {
            i.set_disabled(disabled.mgmt_inputs_disabled, cx)
        });
    }

    fn try_enter_ops_busy(&mut self, cx: &mut Context<Self>) -> Option<InFlightPermit<()>> {
        let permit = self.settings.mgmt.ops_busy.try_acquire(())?;
        self.sync_form_inputs_for_ops(cx);
        Some(permit)
    }

    fn leave_ops_busy(&mut self, permit: InFlightPermit<()>, cx: &mut Context<Self>) {
        permit.release();
        self.sync_form_inputs_for_ops(cx);
    }

    fn set_ops_dialog_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.settings.mgmt.ops_dialog_open = open;
        self.sync_form_inputs_for_ops(cx);
    }

    /// データエクスポート（保存ダイアログ → `data_export`）。
    pub(super) fn settings_ops_export(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        self.set_ops_dialog_open(true, cx);
        cx.notify();

        let dir = self.default_dialog_dir();
        let dialog_fut = platform::save_file_dialog(cx, &dir, Some(DEFAULT_BACKUP_FILE_NAME));
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let picked = dialog_fut.await;
            let Some(path) = picked else {
                let _ = this.update(cx, |view, cx| {
                    view.set_ops_dialog_open(false, cx);
                    cx.notify();
                });
                return;
            };
            let path_str = path.to_string_lossy().to_string();
            let mut permit: Option<InFlightPermit<()>> = None;
            let _ = this.update(cx, |view, cx| {
                view.set_ops_dialog_open(false, cx);
                if can_start_settings_ops(
                    view.settings.mgmt.ops_busy.is_active(),
                    view.settings.mgmt.ops_dialog_open,
                    view.settings.saving || view.settings.twitch_importing_follows,
                ) {
                    permit = view.try_enter_ops_busy(cx);
                }
                cx.notify();
            });
            let Some(permit) = permit else {
                return;
            };
            let path_for_run = path_str.clone();
            let res = rt
                .spawn(async move { workflow::system::data_export(&path_for_run, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok(())) => {
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.exported", &[("path", &path_str)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.exportFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.exportFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// データインポート用のファイル選択ダイアログを開き、選択後に GPUI 確認モーダルを起動する。
    pub(super) fn settings_ops_import_pick(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) || self.is_modal_open()
        {
            return;
        }
        self.set_ops_dialog_open(true, cx);
        cx.notify();

        let dialog_fut = platform::open_file_dialog(cx, false);
        cx.spawn(async move |this, cx| {
            let picked = dialog_fut.await.and_then(|mut v| v.drain(..).next());
            let _ = this.update(cx, |view, cx| {
                view.set_ops_dialog_open(false, cx);
                let Some(path) = picked else {
                    cx.notify();
                    return;
                };
                if view.active_tab != NavTab::Settings
                    || !can_start_settings_ops(
                        view.settings.mgmt.ops_busy.is_active(),
                        view.settings.mgmt.ops_dialog_open,
                        view.settings.saving || view.settings.twitch_importing_follows,
                    )
                    || view.settings_leave_target.is_some()
                    || view.settings_ops_confirm.is_some()
                    || view.is_update_modal_open()
                {
                    cx.notify();
                    return;
                }
                // 非 Window 経路からのモーダル起動: 即時 IME 解除＋競合オーバーレイ閉鎖＋次フレーム遅延フォーカス要求
                view.clear_all_text_input_marked_text(cx);
                view.close_video_context_menu(cx);
                view.close_feed_dropdown(cx);
                view.close_play_dropdown(cx);
                view.settings_ops_confirm = Some(OpsConfirmAction::DataImport { path });
                view.settings_ops_confirm_focus_index = 0;
                view.settings_leave_modal_focus_state
                    .request_deferred_focus();
                cx.notify();
            });
        })
        .detach();
    }

    /// 承認済みデータインポートを実行する（`begin_import_queue_guard` 待機・`end_import_queue_guard` 確実解除・全再同期）。
    fn settings_ops_import_execute(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self.try_enter_ops_busy(cx) else {
            return;
        };
        self.settings.mgmt.import_gen.invalidate();
        self.settings_leave_target = None;
        self.settings_leave_modal_focus_state.clear();
        let guard_rx = self.begin_import_queue_guard();
        cx.notify();

        let path_str = path.to_string_lossy().to_string();
        let path_for_run = path_str.clone();
        let db = self.db.clone();
        let players = self.players.clone();
        let feed_poller = self.feed_poller.clone();
        let meta_resolver = self.meta_resolver.clone();
        let ytapi = self.ytapi.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let _ = guard_rx.await;
            let res = rt
                .spawn(async move {
                    workflow::system::data_import(
                        &path_for_run,
                        &db,
                        &players,
                        &feed_poller,
                        &meta_resolver,
                        &ytapi,
                        sink.as_ref(),
                    )
                    .await
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                let imported = matches!(&res, Ok(Ok(())));
                // 成功・失敗いずれでもキューインポートガードと相互排他フラグを必ず解放する
                view.end_import_queue_guard(imported, cx);
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok(())) => {
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.imported", &[("path", &path_str)]),
                            ToastKind::Info,
                            cx,
                        );
                        view.settings_handle_imported(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.importFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.importFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// データインポート成功後の全再同期（`src/routes/settings/+page.svelte` の `handleImported` 相当＋各管理節・他タブ同期）。
    fn settings_handle_imported(&mut self, cx: &mut Context<Self>) {
        self.settings.mgmt.import_gen.invalidate();
        self.settings_leave_target = None;
        self.settings_leave_modal_focus_state.clear();
        self.settings.invalidate_ytapi_test();
        self.settings.pending_quality_apply = None;
        self.settings.mgmt.category_reorder.invalidate();

        self.settings_load_db_size(cx);
        self.settings_load_all(cx);
        self.refresh_deps_status(cx);
        let should_refresh_audio = self.audio_devices_loaded
            || self
                .cards
                .values()
                .any(|entry| entry.state.backend == ytb_core::model::PlayerBackend::Mpv);
        self.audio_devices.clear();
        self.audio_devices_loaded = false;
        if should_refresh_audio {
            self.refresh_audio_devices(cx);
        } else {
            self.audio_devices_req = self.audio_devices_req.wrapping_add(1);
            self.audio_devices_loading = false;
        }
        self.refresh_display_settings_after_lag(cx);
        self.refresh_shortcuts(cx);
        self.refresh_navigate_on_play(cx);
        self.refresh_custom_quality_format(cx);
        self.refresh_queues(cx);
        self.refresh_bookmarks(cx);
        self.refresh_live_waits(cx);
        self.settings_load_categories(cx);
        self.settings_load_blocked(cx);
        self.settings_load_filters(cx);

        // 常駐 `/feed` の旧カテゴリ／チャンネルフィルタと末尾一覧キャッシュを初期化してから再読込する
        self.close_feed_dropdown(cx);
        self.close_play_dropdown(cx);
        self.feed.reset_for_import();
        self.cancel_autoscroll(cx);
        if self.feed.initialized {
            self.feed_refresh_all(cx);
        }

        // 常駐 `/library` の旧プレイリスト選択・項目キャッシュ・リネーム入力を世代付きで初期化してから再読込する
        self.library.session.playlist.reset_for_import();
        self.library
            .playlist_rename_input
            .update(cx, |i, cx| i.set_text("", cx));
        if self.library.session.initialized {
            self.library_refresh_all(cx);
        } else {
            self.library_refresh_playlists(cx);
        }

        // `/` 稼働中プレイヤーカードのチャンネル購読状態と関連動画行アクションを再同期する
        // （常駐 `/search` を含む全開画面の行アクション再同期は `refresh_all_open_related_video_actions` へ集約）
        // （`data_import` は `blocked_channels` テーブルを変更しないためセッション内ブロック集合は維持する）
        let live_cards: Vec<(u32, String)> = self
            .cards
            .iter()
            .filter(|(_, entry)| !entry.state.video_id.is_empty())
            .map(|(&inst_id, entry)| (inst_id, entry.state.video_id.clone()))
            .collect();
        for (inst_id, video_id) in live_cards {
            self.fetch_playing_channel(inst_id, video_id, cx);
        }
        self.refresh_all_open_related_video_actions(cx);
    }

    /// 診断 zip エクスポート（保存ダイアログ → `workflow::diag::diag_export`）。
    pub(super) fn settings_ops_diag_export(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        self.set_ops_dialog_open(true, cx);
        cx.notify();

        let dir = self.default_dialog_dir();
        let suggested = diag_file_name(now_epoch_ms(), self.tz_offset_minutes);
        let dialog_fut = platform::save_file_dialog(cx, &dir, Some(&suggested));
        let db = self.db.clone();
        let ytdlp = self.ytdlp_resolver.clone();
        let paths = self.paths.clone();
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let picked = dialog_fut.await;
            let Some(path) = picked else {
                let _ = this.update(cx, |view, cx| {
                    view.set_ops_dialog_open(false, cx);
                    cx.notify();
                });
                return;
            };
            let path_str = path.to_string_lossy().to_string();
            let mut permit: Option<InFlightPermit<()>> = None;
            let _ = this.update(cx, |view, cx| {
                view.set_ops_dialog_open(false, cx);
                if can_start_settings_ops(
                    view.settings.mgmt.ops_busy.is_active(),
                    view.settings.mgmt.ops_dialog_open,
                    view.settings.saving || view.settings.twitch_importing_follows,
                ) {
                    permit = view.try_enter_ops_busy(cx);
                }
                cx.notify();
            });
            let Some(permit) = permit else {
                return;
            };
            let path_for_run = path_str.clone();
            let res = rt
                .spawn(async move {
                    let home_dir = std::env::var_os("USERPROFILE")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from);
                    let ctx = DiagContext {
                        db: &db,
                        ytdlp: &ytdlp,
                        log_dir: Some(paths.log_dir),
                        data_dir: Some(paths.data_dir),
                        config_dir: paths.config_dir,
                        home_dir,
                        windowing: ytb_core::mpv::windowing_system(),
                        runtime_version: concat!("gpui/", env!("CARGO_PKG_VERSION")),
                    };
                    workflow::diag::diag_export(&path_for_run, &ctx).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok(())) => {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.diagExported",
                                &[("path", &path_str)],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.diagFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.diagFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// DB `VACUUM` を確認なしで即時実行し、実行前後サイズを通知する。
    pub(super) fn settings_ops_vacuum(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self.try_enter_ops_busy(cx) else {
            return;
        };
        let before = self.settings.mgmt.db_bytes;
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::system::db_vacuum(&db).await?;
                    let after_size = workflow::system::db_size(&db).await.ok().map(|s| s.bytes);
                    Ok::<Option<u64>, workflow::WorkflowError>(after_size)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok(after)) => {
                        view.settings.mgmt.db_size_req.invalidate();
                        if let Some(bytes) = after {
                            view.settings.mgmt.db_bytes = Some(bytes);
                        }
                        let before_str = before.map(fmt_bytes).unwrap_or_else(|| "?".to_string());
                        let after_str = after
                            .or(view.settings.mgmt.db_bytes)
                            .map(fmt_bytes)
                            .unwrap_or_else(|| "?".to_string());
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.vacuumDone",
                                &[("before", &before_str), ("after", &after_str)],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.vacuumFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.vacuumFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// サムネイル L2 ディスクキャッシュの使用バイト数を取得する。
    pub(super) fn settings_load_thumb_cache_size(&mut self, cx: &mut Context<Self>) {
        let req = self.settings.mgmt.thumb_cache_size_req.issue();
        let cache = self.image_cache.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn_blocking(move || cache.disk_cache_bytes()).await;
            let _ = this.update(cx, |view, cx| {
                if !view.settings.mgmt.thumb_cache_size_req.is_current(req) {
                    return;
                }
                match res {
                    Ok(Ok(bytes)) => {
                        view.settings.mgmt.thumb_cache_bytes = Some(bytes);
                    }
                    Ok(Err(msg)) => {
                        view.settings.mgmt.thumb_cache_bytes = None;
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.thumbCache.sizeFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        view.settings.mgmt.thumb_cache_bytes = None;
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.thumbCache.sizeFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// サムネイル L1/L2 キャッシュと失敗履歴を全消去し、削除サイズを通知する。
    pub(super) fn settings_ops_clear_thumb_cache(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self.try_enter_ops_busy(cx) else {
            return;
        };
        cx.notify();

        let cache = self.image_cache.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let removed = cache.clear_disk_and_memory()?;
                    let after = cache.disk_cache_bytes().ok();
                    Ok::<(u64, Option<u64>), String>((removed, after))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok((removed, after))) => {
                        view.thumbs.reset_all();
                        view.settings.mgmt.thumb_cache_size_req.invalidate();
                        view.settings.mgmt.thumb_cache_bytes = after;
                        let size_str = fmt_bytes(removed);
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.thumbCache.cleared",
                                &[("size", &size_str)],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(msg)) => {
                        view.settings_load_thumb_cache_size(cx);
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.thumbCache.clearFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        view.settings_load_thumb_cache_size(cx);
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.thumbCache.clearFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 孤児行削除の確認モーダルを開く（`Window` 経路）。
    pub(super) fn settings_ops_cleanup_confirm(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) || self.is_modal_open()
        {
            return;
        }
        self.capture_modal_prev_focus(window, cx);
        self.blur_any_focused_text_input(window, cx);
        self.close_video_context_menu(cx);
        self.close_feed_dropdown(cx);
        self.close_play_dropdown(cx);
        self.settings_ops_confirm = Some(OpsConfirmAction::DbCleanupOrphans);
        self.settings_ops_confirm_focus_index = 0;
        self.settings_leave_modal_focus_state.clear();
        window.focus(&self.settings_leave_modal_focus, cx);
        cx.notify();
    }

    /// 承認済み孤児行削除を実行し、削除件数通知＋DB サイズ再取得を行う。
    fn settings_ops_cleanup_execute(&mut self, cx: &mut Context<Self>) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(permit) = self.try_enter_ops_busy(cx) else {
            return;
        };
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::system::db_cleanup_orphans(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.leave_ops_busy(permit, cx);
                match res {
                    Ok(Ok(count)) => {
                        let cnt = count.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.ops.cleanupDone", &[("count", &cnt)]),
                            ToastKind::Info,
                            cx,
                        );
                        view.settings_load_db_size(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.cleanupFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.ops.cleanupFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 運用確認モーダルをキャンセルして閉じる。
    pub(super) fn settings_cancel_ops_confirm(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !can_cancel_settings_ops_confirm(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.saving,
        ) {
            return;
        }
        if self.settings_ops_confirm.is_some() {
            self.settings_ops_confirm = None;
            self.settings_ops_confirm_focus_index = 0;
            self.settings_leave_modal_focus_state.clear();
            if self.settings_leave_target.is_some() && self.active_tab == NavTab::Settings {
                self.settings_leave_modal_focus_index = 0;
                window.focus(&self.settings_leave_modal_focus, cx);
            } else {
                window.blur(cx);
                self.restore_modal_prev_focus_after_blur(window, cx);
            }
            self.clear_all_text_input_marked_text(cx);
            cx.notify();
        }
    }

    /// 運用確認モーダルの承認を確定し、対象操作を実行する。
    pub(super) fn settings_confirm_ops_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !can_start_settings_ops(
            self.settings.mgmt.ops_busy.is_active(),
            self.settings.mgmt.ops_dialog_open,
            self.settings.saving || self.settings.twitch_importing_follows,
        ) {
            return;
        }
        let Some(action) = self.settings_ops_confirm.take() else {
            return;
        };
        self.settings_ops_confirm_focus_index = 0;
        self.settings_leave_modal_focus_state.clear();
        if self.settings_leave_target.is_some() && self.active_tab == NavTab::Settings {
            self.settings_leave_modal_focus_index = 0;
            window.focus(&self.settings_leave_modal_focus, cx);
        } else {
            self.modal_prev_focus = None;
            window.blur(cx);
        }
        self.clear_all_text_input_marked_text(cx);
        match action {
            OpsConfirmAction::DataImport { path } => self.settings_ops_import_execute(path, cx),
            OpsConfirmAction::DbCleanupOrphans => self.settings_ops_cleanup_execute(cx),
        }
    }

    /// 運用確認モーダルを描画する。
    pub(super) fn render_settings_ops_confirm_modal(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(action) = self.settings_ops_confirm.as_ref() else {
            return gpui::div().into_any_element();
        };
        let e_focus = cx.entity().clone();
        let e_cancel = cx.entity().clone();
        let e_confirm = cx.entity().clone();
        render_ops_confirm_modal(
            &self.settings_leave_modal_focus,
            action,
            self.settings.mgmt.ops_busy.is_active() || self.settings.saving,
            self.settings_ops_confirm_focus_index,
            self.theme,
            self.lang,
            Rc::new(move |idx, _win, cx| {
                e_focus.update(cx, |this, cx| {
                    this.settings_ops_confirm_focus_index = idx;
                    cx.notify();
                });
            }),
            Rc::new(move |win, cx| {
                e_cancel.update(cx, |this, cx| this.settings_cancel_ops_confirm(win, cx));
            }),
            Rc::new(move |win, cx| {
                e_confirm.update(cx, |this, cx| this.settings_confirm_ops_action(win, cx));
            }),
        )
    }

    /// 管理・運用 6 節用のコールバック束を構築する。
    pub(super) fn build_settings_mgmt_callbacks(
        &self,
        cx: &mut Context<Self>,
    ) -> SettingsMgmtCallbacks {
        let e = cx.entity().clone();
        let mk_unit = |f: fn(&mut ShellView, &mut Window, &mut Context<ShellView>)| {
            let e = e.clone();
            Rc::new(move |win: &mut Window, cx: &mut gpui::App| {
                e.update(cx, |this, cx| f(this, win, cx));
            })
        };
        let mk_str = |f: fn(&mut ShellView, String, &mut Context<ShellView>)| {
            let e = e.clone();
            Rc::new(move |val: String, _: &mut Window, cx: &mut gpui::App| {
                e.update(cx, |this, cx| f(this, val, cx));
            })
        };
        let e_move = e.clone();
        let e_unblock = e.clone();
        let e_remove = e.clone();

        SettingsMgmtCallbacks {
            on_move_category: Rc::new(move |idx, delta, _, cx| {
                e_move.update(cx, |this, cx| {
                    this.settings_move_category(idx, delta, cx);
                });
            }),
            on_unblock_channel: Rc::new(move |cid, title, _, cx| {
                e_unblock.update(cx, |this, cx| {
                    this.settings_unblock_channel(cid, title, cx);
                });
            }),
            on_select_filter_target: mk_str(|this, v, cx| {
                this.settings.mgmt.filter_target = v;
                cx.notify();
            }),
            on_select_filter_kind: mk_str(|this, v, cx| {
                this.settings.mgmt.filter_kind = v;
                cx.notify();
            }),
            on_add_filter: mk_unit(|this, _, cx| this.settings_add_filter(cx)),
            on_add_nguser: mk_unit(|this, _, cx| this.settings_add_nguser(cx)),
            on_remove_filter: Rc::new(move |id, from_ng, _, cx| {
                e_remove.update(cx, |this, cx| {
                    this.settings_remove_filter(id, from_ng, cx);
                });
            }),
            on_ops_export: mk_unit(|this, _, cx| this.settings_ops_export(cx)),
            on_ops_import: mk_unit(|this, _, cx| this.settings_ops_import_pick(cx)),
            on_ops_diag: mk_unit(|this, _, cx| this.settings_ops_diag_export(cx)),
            on_ops_vacuum: mk_unit(|this, _, cx| this.settings_ops_vacuum(cx)),
            on_ops_cleanup: mk_unit(|this, win, cx| this.settings_ops_cleanup_confirm(win, cx)),
            on_ops_clear_thumb_cache: mk_unit(|this, _, cx| {
                this.settings_ops_clear_thumb_cache(cx)
            }),
            on_clear_notices: mk_unit(|this, _, cx| {
                this.notice_history.clear();
                cx.notify();
            }),
        }
    }
}
