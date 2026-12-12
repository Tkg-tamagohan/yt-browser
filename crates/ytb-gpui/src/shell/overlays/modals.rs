//! 共有モーダル（設定未保存離脱・運用確認・アプリ更新）の開閉状態判定と優先順位調停。

use crate::logic::overlays::{is_any_dialog_modal_open, OverlayModalState};

use super::super::{NavTab, ShellView};

impl ShellView {
    /// 現在のモーダル層成立状態を GPUI 非依存の `OverlayModalState` へ射影する。
    pub(super) fn overlay_modal_state(&self) -> OverlayModalState {
        let on_settings = self.active_tab == NavTab::Settings;
        OverlayModalState {
            setup_open: self.setup_open,
            update_modal_visible: self.app_update.is_modal_visible(),
            on_settings_tab: on_settings,
            settings_ops_confirm_open: crate::logic::settings_mgmt::is_ops_confirm_modal_active(
                on_settings,
                self.settings_ops_confirm.is_some(),
            ),
            settings_unsaved_leave_open: crate::logic::settings::is_unsaved_leave_modal_active(
                on_settings,
                self.settings_leave_target.is_some(),
            ),
        }
    }

    /// `/settings` 固有モーダル（未保存離脱確認・運用確認）が表示中か返す。
    /// `/settings` 以外のタブへ遷移した後に孤立残留しないよう `active_tab == NavTab::Settings` を必須条件とする。
    pub(in crate::shell) fn is_settings_modal_open(&self) -> bool {
        let on_settings = self.active_tab == NavTab::Settings;
        crate::logic::settings::is_unsaved_leave_modal_active(
            on_settings,
            self.settings_leave_target.is_some(),
        ) || crate::logic::settings_mgmt::is_ops_confirm_modal_active(
            on_settings,
            self.settings_ops_confirm.is_some(),
        )
    }

    /// 全タブ共通のアプリ更新確認モーダルが表示中か返す（`setup_open` 中は抑止）。
    pub(in crate::shell) fn is_update_modal_open(&self) -> bool {
        crate::logic::updater::is_update_modal_active(
            self.setup_open,
            self.app_update.is_modal_visible(),
        )
    }

    /// 現在いずれかのモーダルダイアログ（`/settings` 固有または全タブ共通アプリ更新）が表示中か返す。
    pub(in crate::shell) fn is_modal_open(&self) -> bool {
        is_any_dialog_modal_open(self.overlay_modal_state())
    }
}
