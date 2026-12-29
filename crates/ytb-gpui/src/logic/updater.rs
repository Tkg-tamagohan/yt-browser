//! GPUI アプリ自動更新の純粋状態機械（Phase 4-8c / Issue #318）。
//!
//! `src/lib/updater.svelte.ts` 準拠の遷移・通知ポリシー・起動時自動確認抑止条件・
//! 非 `Window` 起動モーダル遅延フォーカス状態を UI 非依存の純粋ロジックとして提供する。

use ytb_core::updater::AvailableUpdate;

/// 更新確認の起動経路。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateCheckOrigin {
    /// 起動時自動確認（検出時のみモーダル表示、最新・失敗はサイレント）。
    Startup,
    /// 設定画面からの手動確認（検出・最新・失敗のすべてをトースト通知）。
    Manual,
}

/// 更新確認・適用結果に伴うトースト通知内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateNotification {
    None,
    Found { version: String },
    UpToDate,
    CheckFailed { message: String },
    InstallFailed { message: String },
}

/// 更新モーダルが現在アクティブ（描画・操作・フォーカス対象）か判定する。
///
/// 初回起動ウィザード（`setup_open`）表示中は二重モーダル描画と背面フォーカス奪取を防ぐため非アクティブとする。
pub fn is_update_modal_active(setup_open: bool, modal_visible: bool) -> bool {
    !setup_open && modal_visible
}

/// 起動時自動更新確認を実行すべきか判定する。
///
/// 1 セッション 1 回のみとし、開発ビルド（`debug_assertions`）、
/// 分離ベンチマーク（`isolated_perf`）、またはカスタムデータディレクトリ指定（`custom_data_dir`）
/// の場合は外部通信および自動モーダル表示を抑止する。
pub fn should_run_startup_check(
    is_debug: bool,
    isolated_perf: bool,
    custom_data_dir: bool,
    startup_checked: bool,
) -> bool {
    !is_debug && !isolated_perf && !custom_data_dir && !startup_checked
}

/// アプリ自動更新の状態機械。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateState {
    pub checking: bool,
    pub pending: Option<AvailableUpdate>,
    pub dismissed: bool,
    pub installing: bool,
    pub startup_checked: bool,
}

impl UpdateState {
    /// 起動時自動確認の開始を試みる。抑止条件または実行中なら `false` を返す。
    pub fn begin_startup_check(
        &mut self,
        is_debug: bool,
        isolated_perf: bool,
        custom_data_dir: bool,
    ) -> bool {
        if !should_run_startup_check(
            is_debug,
            isolated_perf,
            custom_data_dir,
            self.startup_checked,
        ) {
            return false;
        }
        self.startup_checked = true;
        self.begin_check()
    }

    /// 手動または起動時確認の開始を試みる（確認中・適用中は多重起動を抑止）。
    pub fn begin_check(&mut self) -> bool {
        if self.checking || self.installing {
            return false;
        }
        self.checking = true;
        true
    }

    /// 手動確認ボタンが押下可能か返す。
    #[cfg(test)]
    pub fn can_trigger_manual_check(&self) -> bool {
        !self.checking && !self.installing
    }

    /// 更新確認成功時の遷移を行い、必要なトースト通知とモーダル新規表示有無を返す。
    ///
    /// 戻り値: `(通知, 今回新たにモーダルが開いたか)`
    pub fn finish_check_ok(
        &mut self,
        origin: UpdateCheckOrigin,
        update: Option<AvailableUpdate>,
    ) -> (UpdateNotification, bool) {
        self.checking = false;
        match update {
            Some(found) => {
                let version = found.version.clone();
                self.pending = Some(found);
                self.dismissed = false;
                let notice = match origin {
                    UpdateCheckOrigin::Manual => UpdateNotification::Found { version },
                    UpdateCheckOrigin::Startup => UpdateNotification::None,
                };
                (notice, true)
            }
            None => {
                let notice = match origin {
                    UpdateCheckOrigin::Manual => UpdateNotification::UpToDate,
                    UpdateCheckOrigin::Startup => UpdateNotification::None,
                };
                (notice, false)
            }
        }
    }

    /// 更新確認失敗時の遷移を行う。手動確認時のみエラー通知を返す。
    pub fn finish_check_err(
        &mut self,
        origin: UpdateCheckOrigin,
        message: String,
    ) -> UpdateNotification {
        self.checking = false;
        match origin {
            UpdateCheckOrigin::Manual => UpdateNotification::CheckFailed { message },
            UpdateCheckOrigin::Startup => UpdateNotification::None,
        }
    }

    /// 全タブ共通のアプリ更新モーダルが表示中か返す。
    pub fn is_modal_visible(&self) -> bool {
        self.pending.is_some() && !self.dismissed
    }

    /// 更新モーダルを閉じられるか返す（適用中は閉鎖抑止）。
    pub fn can_dismiss_modal(&self) -> bool {
        self.is_modal_visible() && !self.installing
    }

    /// 「後で」押下または `Escape` で更新モーダルを畳む（セッション内抑制）。
    pub fn dismiss(&mut self) -> bool {
        if !self.can_dismiss_modal() {
            return false;
        }
        self.dismissed = true;
        self.pending = None;
        true
    }

    /// 更新適用を開始できるか判定する（`/settings` 保存・運用操作・設定モーダルとの相互排他を含む）。
    pub fn can_apply_update(
        &self,
        settings_saving: bool,
        ops_busy: bool,
        ops_dialog_open: bool,
        settings_modal_open: bool,
    ) -> bool {
        self.is_modal_visible()
            && !self.installing
            && !self.checking
            && !settings_saving
            && !ops_busy
            && !ops_dialog_open
            && !settings_modal_open
    }

    /// 更新適用を開始する。許可されない状態なら `None` を返す。
    pub fn begin_apply(
        &mut self,
        settings_saving: bool,
        ops_busy: bool,
        ops_dialog_open: bool,
        settings_modal_open: bool,
    ) -> Option<AvailableUpdate> {
        if !self.can_apply_update(
            settings_saving,
            ops_busy,
            ops_dialog_open,
            settings_modal_open,
        ) {
            return None;
        }
        self.installing = true;
        self.pending.clone()
    }

    /// 更新適用失敗時に `installing = false` へ復帰してエラー通知を返す。
    pub fn fail_apply(&mut self, message: String) -> UpdateNotification {
        self.installing = false;
        UpdateNotification::InstallFailed { message }
    }
}

/// 非 `Window` 経路（起動時自動確認・手動確認の非同期完了）からの更新モーダル起動に伴う
/// 遅延フォーカス遷移要求の状態。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateModalFocusState {
    pub needs_focus: bool,
}

impl UpdateModalFocusState {
    /// 非 `Window` 経路から更新モーダルを開いたときに遅延フォーカス移動を要求する。
    pub fn request_deferred_focus(&mut self) {
        self.needs_focus = true;
    }

    /// 描画時にフォーカス移動要求を 1 回消費する。モーダルが非アクティブなら要求を破棄して `false` を返す。
    pub fn take_deferred_focus(&mut self, modal_active: bool) -> bool {
        if !modal_active {
            self.needs_focus = false;
            return false;
        }
        std::mem::take(&mut self.needs_focus)
    }

    /// モーダル閉鎖・適用開始時に未消費のフォーカス移動要求を解除する。
    pub fn clear(&mut self) {
        self.needs_focus = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_update(version: &str) -> AvailableUpdate {
        AvailableUpdate {
            version: version.to_string(),
            url: format!(
                "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v{version}/yt-browser_{version}_x64-setup.exe"
            ),
            signature: "c2ln".to_string(),
            notes: String::new(),
        }
    }

    /// UPL-01: 起動時自動確認は debug / isolated_perf / custom_data_dir / 2 回目を抑止する。
    #[test]
    fn upl_01_startup_check_policy_suppresses_non_prod_and_runs_once() {
        assert!(!should_run_startup_check(true, false, false, false));
        assert!(!should_run_startup_check(false, true, false, false));
        assert!(!should_run_startup_check(false, false, true, false));
        assert!(!should_run_startup_check(false, false, false, true));
        assert!(should_run_startup_check(false, false, false, false));

        let mut st = UpdateState::default();
        assert!(!st.begin_startup_check(true, false, false));
        assert!(!st.startup_checked);
        assert!(!st.checking);

        assert!(st.begin_startup_check(false, false, false));
        assert!(st.startup_checked);
        assert!(st.checking);
        // 2 回目は常に抑止
        st.checking = false;
        assert!(!st.begin_startup_check(false, false, false));
    }

    /// UPL-02: 手動確認と起動時自動確認の通知ポリシー差および多重確認抑止。
    #[test]
    fn upl_02_check_notification_policy_and_reentry_guard() {
        let mut st = UpdateState::default();
        assert!(st.begin_check());
        assert!(!st.begin_check()); // 多重確認抑止
        assert!(!st.can_trigger_manual_check());

        // 起動時自動確認: 最新・失敗はサイレント、検出は通知なし＋モーダル表示
        assert_eq!(
            st.finish_check_ok(UpdateCheckOrigin::Startup, None),
            (UpdateNotification::None, false)
        );
        assert!(!st.is_modal_visible());

        assert!(st.begin_check());
        assert_eq!(
            st.finish_check_err(UpdateCheckOrigin::Startup, "offline".to_string()),
            UpdateNotification::None
        );

        assert!(st.begin_check());
        let (notice, opened) =
            st.finish_check_ok(UpdateCheckOrigin::Startup, Some(sample_update("0.15.0")));
        assert_eq!(notice, UpdateNotification::None);
        assert!(opened);
        assert!(st.is_modal_visible());

        // 手動確認: 最新・失敗・検出すべて通知
        assert!(st.dismiss());
        assert!(st.begin_check());
        assert_eq!(
            st.finish_check_ok(UpdateCheckOrigin::Manual, None),
            (UpdateNotification::UpToDate, false)
        );

        assert!(st.begin_check());
        assert_eq!(
            st.finish_check_err(UpdateCheckOrigin::Manual, "timeout".to_string()),
            UpdateNotification::CheckFailed {
                message: "timeout".to_string()
            }
        );

        assert!(st.begin_check());
        let (notice, opened) =
            st.finish_check_ok(UpdateCheckOrigin::Manual, Some(sample_update("0.15.1")));
        assert_eq!(
            notice,
            UpdateNotification::Found {
                version: "0.15.1".to_string()
            }
        );
        assert!(opened);
        assert!(st.is_modal_visible());
    }

    /// UPL-03: 更新適用の相互排他（`/settings` 保存・運用操作・確認中・適用中）と失敗時復帰。
    #[test]
    fn upl_03_apply_mutual_exclusion_dismiss_guard_and_failure_recovery() {
        let mut st = UpdateState::default();
        assert!(st.begin_check());
        let _ = st.finish_check_ok(UpdateCheckOrigin::Manual, Some(sample_update("0.15.0")));

        // /settings 保存・運用操作・設定モーダル進行中は適用不可
        assert!(!st.can_apply_update(true, false, false, false));
        assert!(!st.can_apply_update(false, true, false, false));
        assert!(!st.can_apply_update(false, false, true, false));
        assert!(!st.can_apply_update(false, false, false, true));
        assert!(st.begin_apply(true, false, false, false).is_none());
        assert!(st.begin_apply(false, false, false, true).is_none());
        assert!(!st.installing);

        // 競合なしなら適用開始し、適用中は閉鎖・多重適用・手動確認をすべて抑止
        let target = st
            .begin_apply(false, false, false, false)
            .expect("begin apply");
        assert_eq!(target.version, "0.15.0");
        assert!(st.installing);
        assert!(!st.can_dismiss_modal());
        assert!(!st.dismiss());
        assert!(!st.can_trigger_manual_check());
        assert!(!st.begin_check());
        assert!(st.begin_apply(false, false, false, false).is_none());

        // 適用失敗時は installing = false へ復帰し、モーダルを閉じられるようになる
        let err_notice = st.fail_apply("verify failed".to_string());
        assert_eq!(
            err_notice,
            UpdateNotification::InstallFailed {
                message: "verify failed".to_string()
            }
        );
        assert!(!st.installing);
        assert!(st.can_dismiss_modal());
        assert!(st.dismiss());
        assert!(!st.is_modal_visible());
    }

    /// UPL-04: 遅延フォーカス要求の 1 回消費・非アクティブ時破棄・明示クリア。
    #[test]
    fn upl_04_update_modal_focus_state_single_shot() {
        let mut focus = UpdateModalFocusState::default();
        assert!(!focus.take_deferred_focus(true));

        focus.request_deferred_focus();
        assert!(focus.take_deferred_focus(true));
        assert!(!focus.take_deferred_focus(true));

        focus.request_deferred_focus();
        assert!(!focus.take_deferred_focus(false));
        assert!(!focus.take_deferred_focus(true));

        focus.request_deferred_focus();
        focus.clear();
        assert!(!focus.take_deferred_focus(true));
    }

    /// UPL-05: `setup_open` 表示中の更新検出では更新モーダルを非アクティブに保ち、
    /// ウィザード閉鎖後にアクティブ化および保留フォーカス要求の消費が可能になること。
    #[test]
    fn upl_05_setup_open_defers_update_modal_activation_and_preserves_focus_request() {
        let mut st = UpdateState::default();
        let mut focus = UpdateModalFocusState::default();

        assert!(st.begin_check());
        let (_, opened) =
            st.finish_check_ok(UpdateCheckOrigin::Startup, Some(sample_update("0.15.0")));
        assert!(opened);
        focus.request_deferred_focus();

        // SetupWizard 表示中は非アクティブであり、描画ガードにより needs_focus を破棄しない
        let setup_open = true;
        assert!(!is_update_modal_active(setup_open, st.is_modal_visible()));
        assert!(focus.needs_focus);

        // SetupWizard 閉鎖後に更新モーダルがアクティブになり、保留フォーカス要求を 1 回だけ消費できる
        let setup_open = false;
        let active = is_update_modal_active(setup_open, st.is_modal_visible());
        assert!(active);
        assert!(focus.take_deferred_focus(active));
        assert!(!focus.take_deferred_focus(active));
    }
}
