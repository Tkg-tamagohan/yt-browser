//! `/settings` 設定画面の非同期読込・保存（`onCommitted` 不変条件）・離脱確認・描画ハンドラ（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、`shell/mod.rs` の共通型および `self.*` 経由で連携する。

use std::rc::Rc;

use gpui::{Context, Focusable, IntoElement, Window};
use ytb_core::mpv::MpvError;
use ytb_core::workflow;

use crate::components::scrollbar::ScrollTargetKey;
use crate::components::toast::ToastKind;
use crate::i18n::{t, t_fmt};
use crate::logic::settings::{
    apply_committed_field, build_save_plan, can_discard_unreadable_secret,
    can_edit_or_save_settings, decide_tab_switch, effective_quality_format,
    parse_settings_form_state, partition_loaded_secret_states, reconcile_settings_diff_expanded,
    resolve_quality_to_apply, select_quality_apply_targets, CommittedField, DiscardSecretGuard,
    TabSwitchDecision, TabSwitchGuardInput, TabSwitchOrigin, SETTING_KEYS,
};
use crate::logic::settings_mgmt::should_continue_settings_save;
use crate::pages::settings::{
    render_settings_page, render_unsaved_leave_modal, SettingsCallbacks, TwitchLoginPhase,
};
use crate::platform;

use super::{NavTab, ShellView};

impl ShellView {
    /// `/settings` タブ表示時に未初期化なら全設定をロードし、モニター一覧・API 状態・Twitch 状態・依存診断を更新する。
    pub(super) fn settings_on_enter(&mut self, cx: &mut Context<Self>) {
        self.settings.monitors = self.monitor_provider.list_monitors();
        self.settings.ytapi_status = Some(workflow::system::ytapi_status(&self.ytapi));
        if let Ok(status) = workflow::twitch::twitch_auth_status_sync(&self.db) {
            self.settings.twitch_auth_status = Some(status);
        }
        if self.deps_list.is_empty() && !self.deps_loading {
            self.refresh_deps_status(cx);
        }
        self.settings_mgmt_on_enter(cx);
        if !self.settings.initialized {
            self.settings_load_all(cx);
        } else {
            self.settings_twitch_validate_if_connected(cx);
            cx.notify();
        }
    }

    /// DB から `/settings` 対象の全 42 設定を非同期読込する。
    pub(super) fn settings_load_all(&mut self, cx: &mut Context<Self>) {
        if self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || !self.settings.discarding_secret_keys.is_empty()
        {
            return;
        }
        let req = self.settings.load_req.issue();
        self.settings.loading = true;
        self.settings.load_error = None;
        self.settings.invalidate_ytapi_test();
        self.sync_form_inputs_for_ops(cx);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let monitor_provider = self.monitor_provider.clone();
        let ytapi = self.ytapi.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = rt
                .spawn_blocking(move || -> Result<_, String> {
                    let mut raw_states = Vec::with_capacity(SETTING_KEYS.len());
                    for &key in SETTING_KEYS {
                        let state = db.setting_state(key).map_err(|e| format!("{key}: {e}"))?;
                        raw_states.push((key, state));
                    }
                    let (values, unreadable_secrets) = partition_loaded_secret_states(raw_states);
                    let monitors = monitor_provider.list_monitors();
                    let ytapi_status = workflow::system::ytapi_status(&ytapi);
                    Ok((values, unreadable_secrets, monitors, ytapi_status))
                })
                .await;

            match result {
                Ok(Ok((values, unreadable_secrets, monitors, ytapi_status))) => {
                    let parsed = parse_settings_form_state(&values);
                    let _ = this.update(cx, |view, cx| {
                        if !view.settings.load_req.is_current(req) {
                            return;
                        }
                        view.settings.initialized = true;
                        view.settings.loading = false;
                        view.settings.load_error = None;
                        view.settings.monitors = monitors;
                        view.settings.ytapi_status = Some(ytapi_status);
                        if !view.settings.twitch_signing_out {
                            view.settings.twitch_auth_status =
                                workflow::twitch::twitch_auth_status_sync(&view.db).ok();
                        }
                        view.settings.unreadable_secrets = unreadable_secrets;
                        view.settings.form = parsed.clone();
                        view.settings.saved_snapshot = parsed;
                        view.settings.diff_expanded = false;
                        view.settings.sync_inputs_from_form(cx);
                        view.sync_form_inputs_for_ops(cx);
                        view.settings_twitch_validate_if_connected(cx);
                        cx.notify();
                    });
                }
                Ok(Err(err_msg)) => {
                    let _ = this.update(cx, |view, cx| {
                        if view.settings.load_req.is_current(req) {
                            view.settings.loading = false;
                            view.settings.load_error = Some(err_msg.clone());
                            // 未初期化のままなら既定値フォームの誤編集・誤保存を防ぐため無効状態を維持する
                            view.sync_form_inputs_for_ops(cx);
                            view.push_toast(
                                t_fmt(view.lang, "settings.loadFailed", &[("message", &err_msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                            cx.notify();
                        }
                    });
                }
                Err(join_err) => {
                    let err_msg = join_err.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if view.settings.load_req.is_current(req) {
                            view.settings.loading = false;
                            view.settings.load_error = Some(err_msg.clone());
                            view.sync_form_inputs_for_ops(cx);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// `/settings` に未保存変更があるか判定する（未初期化時は常に false）。
    pub(super) fn settings_has_unsaved_changes(&self) -> bool {
        self.settings.initialized && !self.settings.changes(self.lang).is_empty()
    }

    /// 未保存変更が 0 件へ戻った際に差分展開フラグを閉鎖へ正規化する。
    pub(super) fn sync_settings_diff_expanded(&mut self) {
        if self.settings.diff_expanded {
            self.settings.diff_expanded = reconcile_settings_diff_expanded(
                self.settings.diff_expanded,
                self.settings_has_unsaved_changes(),
            );
        }
    }

    /// ナビゲーションバーからのタブ切替要求（未保存離脱確認モーダル対応）。
    pub(super) fn request_switch_tab(
        &mut self,
        tab: NavTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let decision = decide_tab_switch(TabSwitchGuardInput {
            origin: TabSwitchOrigin::UserNavBar,
            update_locked: crate::logic::overlays::is_operation_locked_by_update_apply(
                self.app_update.installing,
                self.is_update_modal_open(),
            ),
            settings_saving: self.settings.saving,
            settings_ops_busy: self.settings.mgmt.ops_busy.is_active(),
            loading_or_uninitialized: !self.settings.initialized || self.settings.loading,
            confirm_unsaved: self.confirm_unsaved,
            has_changes: self.settings_has_unsaved_changes(),
            from_settings: self.active_tab == NavTab::Settings,
            to_settings: tab == NavTab::Settings,
        });
        match decision {
            TabSwitchDecision::Blocked => {}
            TabSwitchDecision::ConfirmUnsavedLeave => {
                self.capture_modal_prev_focus(window, cx);
                self.blur_any_focused_text_input(window, cx);
                self.close_video_context_menu(cx);
                self.close_feed_dropdown(cx);
                self.close_play_dropdown(cx);
                self.settings_ops_confirm = None;
                self.settings_leave_target = Some(tab);
                self.settings_leave_modal_focus_index = 0;
                self.settings_leave_modal_focus_state.clear();
                window.focus(&self.settings_leave_modal_focus, cx);
                cx.notify();
            }
            TabSwitchDecision::Switch => {
                self.blur_any_focused_text_input(window, cx);
                if self.switch_tab(tab, cx) {
                    cx.notify();
                }
            }
        }
    }

    /// 非 `Window` 経路（キュー開始・ブックマーク再生・deep link・トースト再生・各画面の非同期再生完了）からの自動タブ遷移。
    /// `/settings` で保存中または未保存離脱確認対象の場合は強制遷移せずモーダル確認へ委譲する。
    pub(super) fn switch_tab_respecting_unsaved(&mut self, tab: NavTab, cx: &mut Context<Self>) {
        let decision = decide_tab_switch(TabSwitchGuardInput {
            origin: TabSwitchOrigin::Programmatic,
            update_locked: crate::logic::overlays::is_operation_locked_by_update_apply(
                self.app_update.installing,
                self.is_update_modal_open(),
            ),
            settings_saving: self.settings.saving,
            settings_ops_busy: self.settings.mgmt.ops_busy.is_active(),
            loading_or_uninitialized: !self.settings.initialized || self.settings.loading,
            confirm_unsaved: self.confirm_unsaved,
            has_changes: self.settings_has_unsaved_changes(),
            from_settings: self.active_tab == NavTab::Settings,
            to_settings: tab == NavTab::Settings,
        });
        match decision {
            TabSwitchDecision::Blocked => {}
            TabSwitchDecision::ConfirmUnsavedLeave => {
                // 非 Window 経路のため即時 MS-IME 未確定解除を行い、次フレーム render で背面 blur とモーダル focus を実行する
                self.promote_mouse_down_prev_focus();
                self.clear_all_text_input_marked_text(cx);
                self.close_video_context_menu(cx);
                self.close_feed_dropdown(cx);
                self.close_play_dropdown(cx);
                self.settings_ops_confirm = None;
                self.settings_leave_target = Some(tab);
                self.settings_leave_modal_focus_index = 0;
                self.settings_leave_modal_focus_state
                    .request_deferred_focus();
                cx.notify();
            }
            TabSwitchDecision::Switch => {
                self.switch_tab(tab, cx);
            }
        }
    }

    /// 未保存変更を保存済みスナップショットへ戻す。
    pub(super) fn settings_reset_changes(&mut self, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_importing_follows
        {
            return;
        }
        self.settings.form = self.settings.saved_snapshot.clone();
        self.settings.diff_expanded = false;
        self.settings.invalidate_ytapi_test();
        self.settings.sync_inputs_from_form(cx);
        cx.notify();
    }

    /// 未保存離脱確認モーダルをキャンセルして `/settings` に留まる。
    pub(super) fn settings_cancel_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.saving {
            return;
        }
        if self.settings_leave_target.is_some() {
            self.settings_leave_target = None;
            self.settings_leave_modal_focus_index = 0;
            self.settings_leave_modal_focus_state.clear();
            window.blur(cx);
            self.clear_all_text_input_marked_text(cx);
            self.restore_modal_prev_focus_after_blur(window, cx);
            cx.notify();
        }
    }

    /// 未保存変更を破棄して保留先タブへ移動する。
    pub(super) fn settings_discard_and_leave(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.saving {
            return;
        }
        let Some(target) = self.settings_leave_target.take() else {
            return;
        };
        self.settings_leave_modal_focus_index = 0;
        self.modal_prev_focus = None;
        self.settings_leave_modal_focus_state.clear();
        window.blur(cx);
        self.clear_all_text_input_marked_text(cx);
        self.settings.form = self.settings.saved_snapshot.clone();
        self.settings.diff_expanded = false;
        self.settings.invalidate_ytapi_test();
        self.settings.sync_inputs_from_form(cx);
        if self.switch_tab(target, cx) {
            cx.notify();
        }
    }

    /// 未保存変更をすべて保存し、全件成功時のみ保留先タブへ移動する。
    pub(super) fn settings_save_and_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.saving {
            return;
        }
        let Some(target) = self.settings_leave_target else {
            return;
        };
        self.modal_prev_focus = None;
        self.settings_leave_modal_focus_state.clear();
        self.clear_all_text_input_marked_text(cx);
        window.focus(&self.settings_leave_modal_focus, cx);
        self.settings_save(Some(target), cx);
        if !self.is_settings_modal_open() {
            // 検証エラーや差分なし等で同期完了してモーダルが閉じた場合は即座にフォーカスを解放する
            self.settings_leave_modal_focus_index = 0;
            window.blur(cx);
        }
    }

    /// 変更された設定項目を検証し、`workflow::system::settings_set` で逐次保存する。
    ///
    /// DB 書込成功直後にのみ `saved_snapshot` の当該項目を更新する（`onCommitted` 不変条件）。
    /// 途中で失敗した場合は失敗項目を未保存のまま残し、成功済み項目だけスナップショットへ反映する。
    pub(super) fn settings_save(&mut self, after_leave: Option<NavTab>, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_importing_follows
        {
            return;
        }

        let plan = build_save_plan(&self.settings.saved_snapshot, &self.settings.form);
        let mut had_error = !plan.validation_errors.is_empty();

        // 空のカスタム画質式・空のホイール刻みはスキップ規則に従い表示を直近保存値へ揃える
        if plan.quality_skipped {
            self.settings.form.selected = self.settings.saved_snapshot.selected.clone();
            self.settings.form.custom_format = self.settings.saved_snapshot.custom_format.clone();
        }
        if plan.wheel_skipped {
            self.settings.form.wheel_delta = self.settings.saved_snapshot.wheel_delta.clone();
        }
        if plan.quality_skipped || plan.wheel_skipped {
            self.settings.sync_inputs_from_form(cx);
        }

        for err_msg in &plan.validation_errors {
            self.push_toast(
                t_fmt(self.lang, "settings.failed", &[("message", err_msg)]),
                ToastKind::Danger,
                cx,
            );
        }

        let current_effective_q = effective_quality_format(
            &self.settings.form.selected,
            &self.settings.form.custom_format,
        );
        let pending_retry_q = resolve_quality_to_apply(
            None,
            self.settings.pending_quality_apply.as_deref(),
            &current_effective_q,
        );

        // 書き込むべき有効キーも未適用画質の再試行も無い場合
        if plan.ops.is_empty() && pending_retry_q.is_none() {
            self.sync_settings_diff_expanded();
            if !had_error {
                let msg = if plan.quality_skipped {
                    t(self.lang, "settings.savedQualitySkipped").to_string()
                } else {
                    t(self.lang, "settings.saved").to_string()
                };
                // push_toast は active_tab == Settings 中に即時 cx.notify() するため、先に遷移を確定させる
                let should_notify = if let Some(target) = after_leave {
                    self.settings_leave_target = None;
                    self.settings_leave_modal_focus_index = 0;
                    self.modal_prev_focus = None;
                    self.settings_leave_modal_focus_state.clear();
                    self.switch_tab(target, cx)
                } else {
                    true
                };
                self.push_toast(msg, ToastKind::Info, cx);
                if should_notify {
                    cx.notify();
                }
                return;
            } else if after_leave.is_some() {
                self.settings_leave_target = None;
                self.settings_leave_modal_focus_index = 0;
                self.modal_prev_focus = None;
                self.settings_leave_modal_focus_state.clear();
            }
            cx.notify();
            return;
        }

        if plan
            .ops
            .iter()
            .any(|op| matches!(op.committed, CommittedField::TwitchClientId(_)))
        {
            self.settings.twitch_login_req.invalidate();
            if !matches!(self.settings.twitch_login_phase, TwitchLoginPhase::Idle) {
                if let Some(tx) = self.settings.twitch_login_cancel.take() {
                    let _ = tx.send(true);
                }
                self.settings.twitch_login_phase = TwitchLoginPhase::Idle;
                self.settings.twitch_code_copied = false;
            }
        }
        self.settings.saving = true;
        self.settings.invalidate_ytapi_test();
        self.sync_form_inputs_for_ops(cx);
        cx.notify();

        let db = self.db.clone();
        let players = self.players.clone();
        let ytapi = self.ytapi.clone();
        let twitch_auth = self.twitch_auth.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();
        let ops = plan.ops;
        let quality_skipped = plan.quality_skipped;
        let quality_to_apply = plan.quality_to_apply;
        let initial_pending_q = self.settings.pending_quality_apply.clone();
        let overrides_snapshot = self.format_overrides.clone();
        let save_import_gen = self.settings.mgmt.import_gen.current();

        cx.spawn(async move |this, cx| {
            let mut committed_quality: Option<String> = None;
            let mut ytapi_committed = false;
            let mut twitch_cid_committed = false;
            let mut backend_committed = false;
            let mut aborted_by_import = false;
            let mut any_committed = false;

            for op in ops {
                let mut still_valid = false;
                let _ = this.update(cx, |view, _| {
                    still_valid = should_continue_settings_save(
                        save_import_gen,
                        view.settings.mgmt.import_gen,
                    );
                });
                if !still_valid {
                    aborted_by_import = true;
                    break;
                }
                let db_c = db.clone();
                let players_c = players.clone();
                let ytapi_c = ytapi.clone();
                let twitch_auth_c = twitch_auth.clone();
                let sink_c = sink.clone();
                let key = op.db_key;
                let value = op.write_value.clone();
                let write_res = rt
                    .spawn(async move {
                        if key == ytb_core::twitch::auth::SETTING_TWITCH_CLIENT_ID {
                            // 実効 Client ID が変化する保存では旧 Client ID のままセッションを切断・失効させる
                            let prev_eff =
                                workflow::twitch::resolve_effective_client_id_sync(&db_c)
                                    .ok()
                                    .flatten();
                            let next_eff = ytb_core::twitch::auth::resolve_client_id(Some(&value));
                            if prev_eff != next_eff {
                                let status_now = workflow::twitch::twitch_auth_status_sync(&db_c)?;
                                if status_now.state
                                    == ytb_core::model::TwitchConnectionState::Connected
                                {
                                    let _ = workflow::twitch::twitch_sign_out(
                                        &db_c,
                                        &twitch_auth_c,
                                        sink_c.as_ref(),
                                    )
                                    .await?;
                                }
                            }
                        }
                        workflow::system::settings_set(
                            &db_c,
                            &players_c,
                            &ytapi_c,
                            sink_c.as_ref(),
                            key,
                            &value,
                        )
                        .await
                    })
                    .await;

                match write_res {
                    Ok(Ok(())) => {
                        let is_quality = matches!(op.committed, CommittedField::Quality { .. });
                        if is_quality {
                            committed_quality = quality_to_apply.clone();
                        }
                        if matches!(op.committed, CommittedField::YoutubeApiKey(_)) {
                            ytapi_committed = true;
                        }
                        if matches!(op.committed, CommittedField::TwitchClientId(_)) {
                            twitch_cid_committed = true;
                        }
                        if matches!(op.committed, CommittedField::PlayerBackend(_)) {
                            backend_committed = true;
                        }
                        let committed = op.committed;
                        let pending_q_on_commit =
                            is_quality.then(|| quality_to_apply.clone()).flatten();
                        let _ = this.update(cx, |view, _cx| {
                            if !should_continue_settings_save(
                                save_import_gen,
                                view.settings.mgmt.import_gen,
                            ) {
                                aborted_by_import = true;
                                return;
                            }
                            // DB 書込成功直後にのみ saved_snapshot の該当項目を確定させる（onCommitted 不変条件）
                            apply_committed_field(&mut view.settings.saved_snapshot, &committed);
                            // 正規化が発生し得る項目は表示フォームも保存済み正規化値へ揃える
                            apply_committed_field(&mut view.settings.form, &committed);
                            // 復号不能キーへ新値または空文字を保存完了したら警告対象から外す
                            match &committed {
                                CommittedField::PoToken(_) => {
                                    view.settings
                                        .unreadable_secrets
                                        .remove(ytb_core::yt::SETTING_PO_TOKEN);
                                }
                                CommittedField::YoutubeApiKey(_) => {
                                    view.settings
                                        .unreadable_secrets
                                        .remove(ytb_core::ytapi::SETTING_YOUTUBE_API_KEY);
                                }
                                CommittedField::FeedShowShorts(enabled) => {
                                    view.feed.on_feed_show_shorts_changed(*enabled);
                                }
                                _ => {}
                            }
                            if let Some(pq) = pending_q_on_commit {
                                view.settings.pending_quality_apply = Some(pq);
                            }
                            any_committed = true;
                        });
                        if aborted_by_import {
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        had_error = true;
                        let err_text = format!("{key}: {e}");
                        let _ = this.update(cx, |view, cx| {
                            view.push_toast(
                                t_fmt(view.lang, "settings.failed", &[("message", &err_text)]),
                                ToastKind::Danger,
                                cx,
                            );
                        });
                        break;
                    }
                    Err(join_err) => {
                        had_error = true;
                        let err_text = format!("{key}: {join_err}");
                        let _ = this.update(cx, |view, cx| {
                            view.push_toast(
                                t_fmt(view.lang, "settings.failed", &[("message", &err_text)]),
                                ToastKind::Danger,
                                cx,
                            );
                        });
                        break;
                    }
                }
            }

            if any_committed && !aborted_by_import {
                let _ = this.update(cx, |view, cx| {
                    if !should_continue_settings_save(
                        save_import_gen,
                        view.settings.mgmt.import_gen,
                    ) {
                        aborted_by_import = true;
                        return;
                    }
                    if view.settings.form.selected != crate::logic::settings::CUSTOM_QUALITY {
                        view.settings.form.custom_format =
                            view.settings.saved_snapshot.custom_format.clone();
                    }
                    view.settings.sync_inputs_from_form(cx);
                    cx.notify();
                });
            }

            // 画質式を保存または前回部分失敗分が残っている場合は、個別画質指定済みを除いた稼働中インスタンスへ即時適用する
            let target_quality = if aborted_by_import {
                None
            } else {
                resolve_quality_to_apply(
                    committed_quality.as_deref(),
                    initial_pending_q.as_deref(),
                    &current_effective_q,
                )
            };
            let mut applied_count: usize = 0;
            let mut apply_failed_count: usize = 0;
            if let Some(format) = target_quality {
                let players_c = players.clone();
                let apply_res = rt
                    .spawn(async move {
                        let live_ids: Vec<u32> = players_c
                            .list()
                            .into_iter()
                            .map(|s| s.instance_id)
                            .collect();
                        let targets = select_quality_apply_targets(&live_ids, &overrides_snapshot);
                        let mut ok_cnt = 0usize;
                        let mut ng_cnt = 0usize;
                        for id in targets {
                            match players_c.apply_global_quality(id, &format).await {
                                Ok(()) => ok_cnt += 1,
                                Err(MpvError::NoSuchInstance(_)) => {}
                                Err(_) => {
                                    // 適用中に終了済みのインスタンスは失敗に数えない
                                    let still_live =
                                        players_c.list().iter().any(|s| s.instance_id == id);
                                    if still_live {
                                        ng_cnt += 1;
                                    }
                                }
                            }
                        }
                        (ok_cnt, ng_cnt)
                    })
                    .await;
                if let Ok((ok_cnt, ng_cnt)) = apply_res {
                    applied_count = ok_cnt;
                    apply_failed_count = ng_cnt;
                }
            }

            let next_ytapi_status = if ytapi_committed {
                Some(workflow::system::ytapi_status(&ytapi))
            } else {
                None
            };

            let _ = this.update(cx, |view, cx| {
                view.settings.saving = false;
                view.sync_settings_diff_expanded();
                view.sync_form_inputs_for_ops(cx);
                if aborted_by_import
                    || !should_continue_settings_save(
                        save_import_gen,
                        view.settings.mgmt.import_gen,
                    )
                {
                    view.settings_leave_target = None;
                    view.settings_leave_modal_focus_index = 0;
                    view.modal_prev_focus = None;
                    view.settings_leave_modal_focus_state.clear();
                    cx.notify();
                    return;
                }
                if apply_failed_count == 0 {
                    view.settings.pending_quality_apply = None;
                }
                if let Some(status) = next_ytapi_status {
                    view.settings.ytapi_status = Some(status);
                    view.settings.invalidate_ytapi_test();
                }
                if twitch_cid_committed && !view.settings.twitch_signing_out {
                    view.settings.twitch_auth_status =
                        workflow::twitch::twitch_auth_status_sync(&view.db).ok();
                }
                if backend_committed {
                    view.refresh_deps_status(cx);
                    view.audio_devices.clear();
                    view.audio_devices_loaded = false;
                    view.refresh_audio_devices(cx);
                }

                // push_toast は active_tab == Settings 中に即時 cx.notify() するため、先に遷移を確定させる
                let mut should_notify = true;
                if let Some(target) = after_leave {
                    view.settings_leave_target = None;
                    view.settings_leave_modal_focus_index = 0;
                    view.modal_prev_focus = None;
                    view.settings_leave_modal_focus_state.clear();
                    if !had_error && apply_failed_count == 0 && !view.settings_has_unsaved_changes()
                    {
                        should_notify = view.switch_tab(target, cx);
                    }
                }

                // 部分適用失敗の警告は同一バッチ内の別項目エラー（had_error）があっても必ず通知する
                if apply_failed_count > 0 {
                    let cnt = apply_failed_count.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "settings.applyPartial", &[("count", &cnt)]),
                        ToastKind::Warn,
                        cx,
                    );
                } else if !had_error {
                    if applied_count > 0 {
                        let cnt = applied_count.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "settings.applied", &[("count", &cnt)]),
                            ToastKind::Info,
                            cx,
                        );
                    } else {
                        let msg = if quality_skipped {
                            t(view.lang, "settings.savedQualitySkipped").to_string()
                        } else {
                            t(view.lang, "settings.saved").to_string()
                        };
                        view.push_toast(msg, ToastKind::Info, cx);
                    }
                }

                if should_notify {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 復号不能（`Unreadable`）な機微設定キーの保存済み暗号文を空文字で上書き破棄する（Issue #534）。
    ///
    /// 値や暗号文断片は保持・表示せず、不変条件 #13 の排他・`import_gen` 世代検証を適用する。
    pub(super) fn settings_discard_unreadable_secret(
        &mut self,
        key: String,
        cx: &mut Context<Self>,
    ) {
        if self.settings.saving
            || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_importing_follows
        {
            return;
        }
        if !can_discard_unreadable_secret(
            &key,
            DiscardSecretGuard {
                initialized: self.settings.initialized,
                loading: self.settings.loading,
                saving: self.settings.saving,
                ops_busy: self.settings.mgmt.ops_busy.is_active(),
                ops_dialog_open: self.settings.mgmt.ops_dialog_open,
            },
            &self.settings.unreadable_secrets,
            &self.settings.discarding_secret_keys,
        ) {
            return;
        }
        let Some(static_key) = ytb_core::db::export::ENCRYPTED_LOCAL_SETTINGS
            .iter()
            .copied()
            .find(|&k| k == key)
        else {
            return;
        };

        self.settings.saving = true;
        self.settings
            .discarding_secret_keys
            .insert(static_key.to_string());
        if static_key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY {
            self.settings.invalidate_ytapi_test();
        }
        let is_twitch_secret = matches!(
            static_key,
            ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN
                | ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN
        );
        if is_twitch_secret {
            self.settings.twitch_login_req.invalidate();
        }
        self.sync_form_inputs_for_ops(cx);
        cx.notify();

        let db = self.db.clone();
        let players = self.players.clone();
        let ytapi = self.ytapi.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();
        let saved_import_gen = self.settings.mgmt.import_gen.current();

        cx.spawn(async move |this, cx| {
            let write_res = rt
                .spawn(async move {
                    let next_twitch_status = if is_twitch_secret {
                        Some(
                            workflow::twitch::twitch_discard_unreadable_key(
                                &db,
                                sink.as_ref(),
                                static_key,
                            )
                            .await?,
                        )
                    } else {
                        workflow::system::settings_set(
                            &db,
                            &players,
                            &ytapi,
                            sink.as_ref(),
                            static_key,
                            "",
                        )
                        .await?;
                        None
                    };
                    let next_ytapi_status =
                        if static_key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY {
                            Some(workflow::system::ytapi_status(&ytapi))
                        } else {
                            None
                        };
                    Ok::<_, workflow::WorkflowError>((next_ytapi_status, next_twitch_status))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.settings.discarding_secret_keys.remove(static_key);
                view.settings.saving = false;
                view.sync_form_inputs_for_ops(cx);
                if !should_continue_settings_save(saved_import_gen, view.settings.mgmt.import_gen) {
                    cx.notify();
                    return;
                }
                match write_res {
                    Ok(Ok((next_ytapi_status, next_twitch_status))) => {
                        view.settings.unreadable_secrets.remove(static_key);
                        if let Some(status) = next_ytapi_status {
                            view.settings.ytapi_status = Some(status);
                            view.settings.invalidate_ytapi_test();
                        }
                        if let Some(status) = next_twitch_status {
                            view.settings.twitch_auth_status = Some(status);
                        }
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.deps.secretDiscarded",
                                &[("key", static_key)],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.deps.secretDiscardFailed",
                                &[("key", static_key), ("message", &msg)],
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
                                "settings.deps.secretDiscardFailed",
                                &[("key", static_key), ("message", &msg)],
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

    /// YouTube Data API v3 の接続テストを実行する。
    pub(super) fn settings_test_ytapi(&mut self, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.ytapi_testing
        {
            return;
        }
        let key_trimmed = self.settings.form.youtube_api_key.trim().to_string();
        if key_trimmed.is_empty() {
            return;
        }
        let req = self.settings.ytapi_test_req.issue();
        self.settings.ytapi_testing = true;
        self.settings.ytapi_test_result = None;
        cx.notify();

        let ytapi = self.ytapi.clone();
        let rt = self.rt_handle.clone();
        let tested_key = key_trimmed.clone();
        cx.spawn(async move |this, cx| {
            let outcome = rt
                .spawn(async move {
                    let res =
                        workflow::system::ytapi_test_connection(&ytapi, Some(&key_trimmed)).await;
                    let status = workflow::system::ytapi_status(&ytapi);
                    (res, status)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                if !view.settings.ytapi_test_req.is_current(req) {
                    return;
                }
                view.settings.ytapi_testing = false;
                if let Ok((res, status)) = outcome {
                    view.settings.ytapi_test_result = Some((tested_key, res));
                    view.settings.ytapi_status = Some(status);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 接続済み時のみバックグラウンドで Twitch トークンを検証・期限前リフレッシュする。
    pub(super) fn settings_twitch_validate_if_connected(&mut self, cx: &mut Context<Self>) {
        if self.settings.twitch_validating
            || self.settings.twitch_signing_out
            || self.settings.twitch_importing_follows
            || !matches!(self.settings.twitch_login_phase, TwitchLoginPhase::Idle)
            || !self.settings.discarding_secret_keys.is_empty()
        {
            return;
        }
        let is_connected = self
            .settings
            .twitch_auth_status
            .as_ref()
            .is_some_and(|s| s.state == ytb_core::model::TwitchConnectionState::Connected);
        if !is_connected {
            return;
        }
        self.settings.twitch_validating = true;
        let db = self.db.clone();
        let auth = self.twitch_auth.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();
        let login_gen = self.settings.twitch_login_req.current();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::twitch::twitch_validate_and_refresh(&db, &auth, sink.as_ref()).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.settings.twitch_validating = false;
                if !view.settings.twitch_login_req.is_current(login_gen)
                    || view.settings.twitch_signing_out
                    || view.settings.twitch_importing_follows
                    || !matches!(view.settings.twitch_login_phase, TwitchLoginPhase::Idle)
                {
                    return;
                }
                match res {
                    Ok(Ok(status)) => {
                        view.settings.twitch_auth_status = Some(status);
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, "Twitch セッション検証・更新に失敗しました（ローカル状態は保持）");
                    }
                    Err(join_err) => {
                        tracing::warn!(error = %join_err, "Twitch セッション検証タスクが中断しました");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Twitch OAuth 2.0 Device Code Grant ログインを開始する。
    pub(super) fn settings_twitch_start_login(&mut self, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_signing_out
            || self.settings.twitch_importing_follows
            || !self.settings.discarding_secret_keys.is_empty()
            || !matches!(self.settings.twitch_login_phase, TwitchLoginPhase::Idle)
        {
            return;
        }
        let has_unreadable = self
            .settings
            .unreadable_secrets
            .contains(ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN)
            || self
                .settings
                .unreadable_secrets
                .contains(ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN)
            || self
                .settings
                .twitch_auth_status
                .as_ref()
                .is_some_and(|s| s.state == ytb_core::model::TwitchConnectionState::Unreadable);
        if has_unreadable {
            return;
        }
        if self.settings.form.twitch_client_id.trim()
            != self.settings.saved_snapshot.twitch_client_id.trim()
        {
            self.push_toast(
                t(self.lang, "settings.twitch.clientId.unsaved").to_string(),
                ToastKind::Warn,
                cx,
            );
            return;
        }

        let req = self.settings.twitch_login_req.issue();
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        self.settings.twitch_login_cancel = Some(cancel_tx);
        self.settings.twitch_login_phase = TwitchLoginPhase::Starting;
        self.settings.twitch_login_error = None;
        self.settings.twitch_code_copied = false;
        cx.notify();

        let db = self.db.clone();
        let auth = self.twitch_auth.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let start_res = {
                let db = db.clone();
                let auth = auth.clone();
                rt.spawn(async move { workflow::twitch::twitch_device_start(&db, &auth).await })
                    .await
            };

            let (client_id, device) = match start_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if !view.settings.twitch_login_req.is_current(req) {
                            return;
                        }
                        view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
                        view.settings.twitch_login_cancel = None;
                        view.settings.twitch_login_error = Some(msg.clone());
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.twitch.loginFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    });
                    return;
                }
                Err(join_err) => {
                    let msg = join_err.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if !view.settings.twitch_login_req.is_current(req) {
                            return;
                        }
                        view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
                        view.settings.twitch_login_cancel = None;
                        view.settings.twitch_login_error = Some(msg.clone());
                        cx.notify();
                    });
                    return;
                }
            };

            if *cancel_rx.borrow() {
                let _ = this.update(cx, |view, cx| {
                    if view.settings.twitch_login_req.is_current(req) {
                        view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
                        view.settings.twitch_login_cancel = None;
                        cx.notify();
                    }
                });
                return;
            }

            let user_code = device.user_code.clone();
            let verification_uri = device.verification_uri.clone();
            let expires_in = device.expires_in;
            let device_code = device.device_code;
            let interval = device.interval;
            let still_current = this
                .update(cx, |view, cx| {
                    if !view.settings.twitch_login_req.is_current(req) {
                        return false;
                    }
                    view.settings.twitch_login_phase = TwitchLoginPhase::Polling {
                        user_code,
                        verification_uri,
                        expires_in,
                    };
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }

            let complete_res = rt
                .spawn(async move {
                    workflow::twitch::twitch_device_complete(
                        &db,
                        &auth,
                        sink.as_ref(),
                        &client_id,
                        &device_code,
                        interval,
                        expires_in,
                        &mut cancel_rx,
                    )
                    .await
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                if !view.settings.twitch_login_req.is_current(req) {
                    return;
                }
                view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
                view.settings.twitch_login_cancel = None;
                view.settings.twitch_code_copied = false;
                match complete_res {
                    Ok(Ok(status)) => {
                        let login = status.user_login.clone().unwrap_or_default();
                        view.settings.twitch_auth_status = Some(status);
                        view.settings.twitch_login_error = None;
                        view.feed_poller.wake_twitch_now();
                        view.live_wait.wake_now();
                        view.push_toast(
                            t_fmt(view.lang, "settings.twitch.loginOk", &[("login", &login)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(workflow::WorkflowError::TwitchAuth(
                        ytb_core::twitch::auth::TwitchAuthError::Cancelled,
                    ))) => {}
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.settings.twitch_login_error = Some(msg.clone());
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.twitch.loginFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        view.settings.twitch_login_error = Some(msg.clone());
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.twitch.loginFailed",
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

    /// 進行中の Twitch Device Code ログインをキャンセルする。
    pub(super) fn settings_twitch_cancel_login(&mut self, cx: &mut Context<Self>) {
        self.settings.twitch_login_req.invalidate();
        if let Some(tx) = self.settings.twitch_login_cancel.take() {
            let _ = tx.send(true);
        }
        self.settings.twitch_login_phase = TwitchLoginPhase::Idle;
        self.settings.twitch_code_copied = false;
        self.push_toast(
            t(self.lang, "settings.twitch.loginCancelled").to_string(),
            ToastKind::Info,
            cx,
        );
        cx.notify();
    }

    /// 表示中の Twitch ユーザーコードをクリップボードへコピーする。
    pub(super) fn settings_twitch_copy_code(&mut self, cx: &mut Context<Self>) {
        if let TwitchLoginPhase::Polling { user_code, .. } = &self.settings.twitch_login_phase {
            platform::write_clipboard_text(cx, user_code.clone());
            self.settings.twitch_code_copied = true;
            self.push_toast(
                t(self.lang, "settings.twitch.codeCopied").to_string(),
                ToastKind::Info,
                cx,
            );
            cx.notify();
        }
    }

    /// 表示中の Twitch 認証ページを既定ブラウザで開く。
    pub(super) fn settings_twitch_open_verification(&mut self, cx: &mut Context<Self>) {
        if let TwitchLoginPhase::Polling {
            verification_uri, ..
        } = &self.settings.twitch_login_phase
        {
            let fut = platform::open_url_async(verification_uri);
            cx.spawn(async move |this, cx| {
                if let Err(err) = fut.await {
                    tracing::warn!(error = %err, "Twitch 認証ページを開けませんでした");
                    let _ = this.update(cx, |this, cx| {
                        this.push_toast(
                            t_fmt(
                                this.lang,
                                "settings.twitch.openFailed",
                                &[("message", &err)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                }
            })
            .detach();
        }
    }

    /// Twitch からサインアウトする（ベストエフォート `revoke` + ローカルセッション削除）。
    pub(super) fn settings_twitch_sign_out(&mut self, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_signing_out
            || self.settings.twitch_importing_follows
            || !self.settings.discarding_secret_keys.is_empty()
            || !matches!(self.settings.twitch_login_phase, TwitchLoginPhase::Idle)
        {
            return;
        }
        let has_unreadable = self
            .settings
            .unreadable_secrets
            .contains(ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN)
            || self
                .settings
                .unreadable_secrets
                .contains(ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN)
            || self
                .settings
                .twitch_auth_status
                .as_ref()
                .is_some_and(|s| s.state == ytb_core::model::TwitchConnectionState::Unreadable);
        if has_unreadable {
            return;
        }
        // 進行中のバックグラウンド検証の復帰結果を無効化する
        self.settings.twitch_login_req.invalidate();
        self.settings.twitch_signing_out = true;
        self.settings.twitch_login_error = None;
        cx.notify();

        let db = self.db.clone();
        let auth = self.twitch_auth.clone();
        let sink = self.event_sink.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res =
                rt.spawn(async move {
                    workflow::twitch::twitch_sign_out(&db, &auth, sink.as_ref()).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.settings.twitch_signing_out = false;
                match res {
                    Ok(Ok((status, revoke_warn))) => {
                        view.settings.twitch_auth_status =
                            workflow::twitch::twitch_auth_status_sync(&view.db)
                                .ok()
                                .or(Some(status));
                        if let Some(reason) = revoke_warn {
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.twitch.signOutRevokeWarn",
                                    &[("reason", &reason)],
                                ),
                                ToastKind::Warn,
                                cx,
                            );
                        } else {
                            view.push_toast(
                                t(view.lang, "settings.twitch.signedOut").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.twitch.signOutFailed",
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
                                "settings.twitch.signOutFailed",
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

    pub(super) fn settings_twitch_import_follows(&mut self, cx: &mut Context<Self>) {
        if !can_edit_or_save_settings(
            self.settings.initialized,
            self.settings.loading,
            self.settings.saving,
        ) || self.settings.mgmt.ops_busy.is_active()
            || self.settings.mgmt.ops_dialog_open
            || self.settings.twitch_importing_follows
            || self.settings.twitch_signing_out
            || !self.settings.discarding_secret_keys.is_empty()
            || !matches!(self.settings.twitch_login_phase, TwitchLoginPhase::Idle)
        {
            return;
        }
        let has_unreadable = self
            .settings
            .unreadable_secrets
            .contains(ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN)
            || self
                .settings
                .unreadable_secrets
                .contains(ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN)
            || self
                .settings
                .twitch_auth_status
                .as_ref()
                .is_some_and(|s| s.state == ytb_core::model::TwitchConnectionState::Unreadable);
        let is_connected = self
            .settings
            .twitch_auth_status
            .as_ref()
            .is_some_and(|s| s.state == ytb_core::model::TwitchConnectionState::Connected);
        if has_unreadable || !is_connected {
            return;
        }
        let import_gen = self.settings.mgmt.import_gen.current();
        self.settings.twitch_importing_follows = true;
        cx.notify();

        let db = self.db.clone();
        let session = std::sync::Arc::clone(&self.twitch_session);
        let poller = std::sync::Arc::clone(&self.feed_poller);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::twitch::twitch_import_followed_channels(
                        &db,
                        session.as_ref(),
                        None,
                        &poller,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.settings.twitch_importing_follows = false;
                if !view.settings.mgmt.import_gen.is_current(import_gen) {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(out)) => {
                        if out.imported > 0 {
                            view.feed_refresh_meta(cx);
                            view.feed_load_items(cx);
                        }
                        let total = out.total_followed.to_string();
                        let imported = out.imported.to_string();
                        let skipped = out.skipped_existing.to_string();
                        if out.imported == 0 && !out.truncated {
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.twitch.importFollowsEmpty",
                                    &[("skipped", &skipped)],
                                ),
                                ToastKind::Info,
                                cx,
                            );
                        } else if out.truncated {
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.twitch.importFollowsTruncated",
                                    &[
                                        ("total", &total),
                                        ("imported", &imported),
                                        ("skipped", &skipped),
                                    ],
                                ),
                                ToastKind::Warn,
                                cx,
                            );
                        } else {
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "settings.twitch.importFollowsDone",
                                    &[
                                        ("total", &total),
                                        ("imported", &imported),
                                        ("skipped", &skipped),
                                    ],
                                ),
                                ToastKind::Success,
                                cx,
                            );
                        }
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "settings.twitch.importFollowsFailed",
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
                                "settings.twitch.importFollowsFailed",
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

    /// `/settings` タブ本体を描画する。
    /// 設定画面のセクション一覧スクロールハンドルを再生成し、自動スクロールを解除する。
    pub(in crate::shell) fn reset_settings_scroll(&mut self, cx: &mut Context<Self>) {
        self.settings.sections_scroll_handle = gpui::ScrollHandle::new();
        self.cancel_autoscroll(cx);
    }

    pub(super) fn render_settings_tab(
        &self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let e = cx.entity().clone();
        let mk_unit = |f: fn(&mut ShellView, &mut Window, &mut Context<ShellView>)| {
            let e = e.clone();
            Rc::new(move |win: &mut Window, cx: &mut gpui::App| {
                e.update(cx, |this, cx| {
                    f(this, win, cx);
                    this.sync_settings_diff_expanded();
                });
            })
        };
        let mk_str = |f: fn(&mut ShellView, String, &mut Context<ShellView>)| {
            let e = e.clone();
            Rc::new(move |val: String, _: &mut Window, cx: &mut gpui::App| {
                e.update(cx, |this, cx| {
                    f(this, val, cx);
                    this.sync_settings_diff_expanded();
                });
            })
        };
        let e_cat = e.clone();
        let e_sponsor = e.clone();
        let e_install_tool = e.clone();
        let e_cancel_tool = e.clone();

        let cb = SettingsCallbacks {
            on_clear_filter: mk_unit(|this, _, cx| {
                this.settings.filter_query.clear();
                this.settings
                    .filter_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_select_category: Rc::new(move |category, win, cx| {
                e_cat.update(cx, |this, cx| {
                    if this.settings.active_category == category {
                        return;
                    }
                    this.settings.active_category = category;
                    this.reset_settings_scroll(cx);
                    let filter_focused = this
                        .settings
                        .filter_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(win);
                    if !filter_focused {
                        this.blur_any_focused_text_input(win, cx);
                    }
                    cx.notify();
                });
            }),
            on_toggle_diff_expanded: mk_unit(|this, _, cx| {
                if this.settings_has_unsaved_changes() {
                    this.settings.diff_expanded = !this.settings.diff_expanded;
                } else {
                    this.settings.diff_expanded = false;
                }
                cx.notify();
            }),
            on_reload: mk_unit(|this, _, cx| this.settings_load_all(cx)),
            on_save: mk_unit(|this, _, cx| this.settings_save(None, cx)),
            on_reset: mk_unit(|this, _, cx| this.settings_reset_changes(cx)),
            on_select_quality: mk_str(|this, v, cx| {
                this.settings.form.selected = v;
                cx.notify();
            }),
            on_select_player_backend: mk_str(|this, v, cx| {
                this.settings.form.player_backend = v;
                cx.notify();
            }),
            on_toggle_navigate_on_play: mk_unit(|this, _, cx| {
                this.settings.form.navigate_on_play = !this.settings.form.navigate_on_play;
                cx.notify();
            }),
            on_toggle_player_smtc: mk_unit(|this, _, cx| {
                this.settings.form.player_smtc = !this.settings.form.player_smtc;
                cx.notify();
            }),
            on_select_window_screen: mk_str(|this, v, cx| {
                this.settings.form.window_screen = v;
                cx.notify();
            }),
            on_toggle_close_on_eof: mk_unit(|this, _, cx| {
                this.settings.form.close_on_eof = !this.settings.form.close_on_eof;
                cx.notify();
            }),
            on_select_tone_mapping: mk_str(|this, v, cx| {
                this.settings.form.tone_mapping = v;
                cx.notify();
            }),
            on_select_compute_peak: mk_str(|this, v, cx| {
                this.settings.form.compute_peak = v;
                cx.notify();
            }),
            on_select_hwdec: mk_str(|this, v, cx| {
                this.settings.form.mpv_hwdec = v;
                cx.notify();
            }),
            on_select_demuxer_max_bytes: mk_str(|this, v, cx| {
                this.settings.form.mpv_demuxer_max_bytes = v;
                cx.notify();
            }),
            on_select_demuxer_max_back_bytes: mk_str(|this, v, cx| {
                this.settings.form.mpv_demuxer_max_back_bytes = v;
                cx.notify();
            }),
            on_toggle_sponsor_show_segments: mk_unit(|this, _, cx| {
                this.settings.form.sponsor_show_segments =
                    !this.settings.form.sponsor_show_segments;
                cx.notify();
            }),
            on_select_sponsor_action: Rc::new(move |cat, act, _, cx| {
                e_sponsor.update(cx, |this, cx| {
                    this.settings.form.sponsor_actions.insert(cat, act);
                    this.sync_settings_diff_expanded();
                    cx.notify();
                });
            }),
            on_toggle_feed_show_shorts: mk_unit(|this, _, cx| {
                this.settings.form.feed_show_shorts = !this.settings.form.feed_show_shorts;
                cx.notify();
            }),
            on_toggle_feed_notify_new: mk_unit(|this, _, cx| {
                this.settings.form.feed_notify_new = !this.settings.form.feed_notify_new;
                cx.notify();
            }),
            on_toggle_feed_auto_read_played: mk_unit(|this, _, cx| {
                this.settings.form.feed_auto_read_played =
                    !this.settings.form.feed_auto_read_played;
                cx.notify();
            }),
            on_select_live_wait_action: mk_str(|this, v, cx| {
                this.settings.form.live_wait_action = v;
                cx.notify();
            }),
            on_toggle_shortcuts: mk_unit(|this, _, cx| {
                this.settings.form.shortcuts_on = !this.settings.form.shortcuts_on;
                cx.notify();
            }),
            on_toggle_chat_show_author: mk_unit(|this, _, cx| {
                this.settings.form.chat_show_author = !this.settings.form.chat_show_author;
                cx.notify();
            }),
            on_toggle_chat_close_on_end: mk_unit(|this, _, cx| {
                this.settings.form.chat_close_on_end = !this.settings.form.chat_close_on_end;
                cx.notify();
            }),
            on_select_ui_theme: mk_str(|this, v, cx| {
                this.settings.form.ui_theme = v;
                cx.notify();
            }),
            on_select_ui_density: mk_str(|this, v, cx| {
                this.settings.form.ui_density = v;
                cx.notify();
            }),
            on_select_ui_font_family: mk_str(|this, v, cx| {
                this.settings.form.ui_font_family = v;
                cx.notify();
            }),
            on_select_ui_language: mk_str(|this, v, cx| {
                this.settings.form.ui_language = v;
                cx.notify();
            }),
            on_toggle_confirm_unsaved: mk_unit(|this, _, cx| {
                this.settings.form.confirm_unsaved = !this.settings.form.confirm_unsaved;
                cx.notify();
            }),
            on_clear_ytdlp_path: mk_unit(|this, _, cx| {
                this.settings.form.ytdlp_path.clear();
                this.settings
                    .ytdlp_path_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_clear_deno_path: mk_unit(|this, _, cx| {
                this.settings.form.deno_path.clear();
                this.settings
                    .deno_path_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_toggle_show_po_token: mk_unit(|this, _, cx| {
                this.settings.show_po_token = !this.settings.show_po_token;
                let masked = !this.settings.show_po_token;
                this.settings
                    .po_token_input
                    .update(cx, |i, cx| i.set_masked(masked, cx));
                cx.notify();
            }),
            on_clear_po_token: mk_unit(|this, _, cx| {
                this.settings.form.po_token.clear();
                this.settings
                    .po_token_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_toggle_show_api_key: mk_unit(|this, _, cx| {
                this.settings.show_api_key = !this.settings.show_api_key;
                let masked = !this.settings.show_api_key;
                this.settings
                    .youtube_api_key_input
                    .update(cx, |i, cx| i.set_masked(masked, cx));
                cx.notify();
            }),
            on_clear_api_key: mk_unit(|this, _, cx| {
                this.settings.form.youtube_api_key.clear();
                this.settings.invalidate_ytapi_test();
                this.settings
                    .youtube_api_key_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_discard_unreadable_secret: mk_str(|this, key, cx| {
                this.settings_discard_unreadable_secret(key, cx);
            }),
            on_test_ytapi: mk_unit(|this, _, cx| this.settings_test_ytapi(cx)),
            on_toggle_show_twitch_client_id: mk_unit(|this, _, cx| {
                this.settings.show_twitch_client_id = !this.settings.show_twitch_client_id;
                let masked = !this.settings.show_twitch_client_id;
                this.settings
                    .twitch_client_id_input
                    .update(cx, |i, cx| i.set_masked(masked, cx));
                cx.notify();
            }),
            on_clear_twitch_client_id: mk_unit(|this, _, cx| {
                this.settings.form.twitch_client_id.clear();
                this.settings
                    .twitch_client_id_input
                    .update(cx, |i, cx| i.set_text("", cx));
                cx.notify();
            }),
            on_twitch_start_login: mk_unit(|this, _, cx| this.settings_twitch_start_login(cx)),
            on_twitch_cancel_login: mk_unit(|this, _, cx| this.settings_twitch_cancel_login(cx)),
            on_twitch_copy_code: mk_unit(|this, _, cx| this.settings_twitch_copy_code(cx)),
            on_twitch_open_verification: mk_unit(|this, _, cx| {
                this.settings_twitch_open_verification(cx)
            }),
            on_twitch_sign_out: mk_unit(|this, _, cx| this.settings_twitch_sign_out(cx)),
            on_twitch_import_follows: mk_unit(|this, _, cx| {
                this.settings_twitch_import_follows(cx)
            }),
            on_refresh_deps: mk_unit(|this, _, cx| this.refresh_deps_status(cx)),
            on_install_managed_tool: Rc::new(move |tool, _, cx| {
                e_install_tool.update(cx, |this, cx| this.start_managed_tool_install(tool, cx));
            }),
            on_cancel_managed_tool: Rc::new(move |tool, _, cx| {
                e_cancel_tool.update(cx, |this, cx| this.cancel_managed_tool_install(tool, cx));
            }),
            on_check_update: mk_unit(|this, _, cx| this.updater_check_manual(cx)),
            sections_autoscroll: Some(self.autoscroll_bind(ScrollTargetKey::SettingsBody, cx)),
        };

        let mgmt_cb = self.build_settings_mgmt_callbacks(cx);
        render_settings_page(
            &self.settings,
            &self.deps_list,
            self.deps_loading,
            &self.deps_install,
            self.deps_overrides,
            &self.paths.managed_bin_dir,
            self.ytdlp_updating,
            &self.notice_history,
            self.tz_offset_minutes,
            self.app_update.checking,
            self.app_update.installing,
            viewport_width,
            self.queue_store.panel_open,
            self.theme,
            self.density,
            self.lang,
            cb,
            mgmt_cb,
            cx,
        )
    }

    /// 未保存離脱確認モーダルを描画する。
    pub(super) fn render_settings_leave_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let changes = self.settings.changes(self.lang);
        let e_focus = cx.entity().clone();
        let e_cancel = cx.entity().clone();
        let e_discard = cx.entity().clone();
        let e_save = cx.entity().clone();
        render_unsaved_leave_modal(
            &self.settings_leave_modal_focus,
            &changes,
            self.settings.saving,
            self.settings_leave_modal_focus_index,
            self.theme,
            self.lang,
            Rc::new(move |idx, _win, cx| {
                e_focus.update(cx, |this, cx| {
                    this.settings_leave_modal_focus_index = idx;
                    cx.notify();
                });
            }),
            Rc::new(move |win, cx| {
                e_cancel.update(cx, |this, cx| this.settings_cancel_leave(win, cx));
            }),
            Rc::new(move |win, cx| {
                e_discard.update(cx, |this, cx| this.settings_discard_and_leave(win, cx));
            }),
            Rc::new(move |win, cx| {
                e_save.update(cx, |this, cx| this.settings_save_and_leave(win, cx));
            }),
        )
    }
}
