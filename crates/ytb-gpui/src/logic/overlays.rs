//! 共有オーバーレイ（複数モーダル優先順位・`Escape` 閉鎖対象・更新適用中ロック）の純粋状態判定。
//!
//! GPUI や兄弟サブモジュールへ依存しない純粋関数群として切り出し、単体テストで境界条件を検証する。

/// 複数モーダルが同時成立し得る際の表示・操作優先順位（先頭ほど最前面）。
///
/// 優先順: `SetupWizard` > `AppUpdate` > `SettingsOpsConfirm` > `SettingsUnsavedLeave`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayModalKind {
    /// 初回セットアップウィザード（他の全モーダルを抑止）。
    SetupWizard,
    /// 全タブ共通のアプリ更新確認モーダル（`/settings` 固有モーダルより前面）。
    AppUpdate,
    /// `/settings` 運用操作確認モーダル（DB 保守・インポート等）。
    SettingsOpsConfirm,
    /// `/settings` 未保存変更の離脱確認モーダル。
    SettingsUnsavedLeave,
}

/// 各モーダル層の成立フラグ群（GPUI 非依存スナップショット）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayModalState {
    pub setup_open: bool,
    pub update_modal_visible: bool,
    pub on_settings_tab: bool,
    pub settings_ops_confirm_open: bool,
    pub settings_unsaved_leave_open: bool,
}

/// 複数モーダルの成立状態から、現在最前面として扱うべきモーダル種別を決定する。
///
/// - `setup_open` 中は `SetupWizard` が最優先となり、アプリ更新・`/settings` 固有モーダルを覆う。
/// - `/settings` 固有モーダル（運用確認・未保存離脱確認）は `on_settings_tab == true` のときのみ有効。
/// - `AppUpdate` は `/settings` 固有モーダルより常に前面。
pub const fn resolve_active_modal(state: OverlayModalState) -> Option<OverlayModalKind> {
    if state.setup_open {
        return Some(OverlayModalKind::SetupWizard);
    }
    if state.update_modal_visible {
        return Some(OverlayModalKind::AppUpdate);
    }
    if state.on_settings_tab {
        if state.settings_ops_confirm_open {
            return Some(OverlayModalKind::SettingsOpsConfirm);
        }
        if state.settings_unsaved_leave_open {
            return Some(OverlayModalKind::SettingsUnsavedLeave);
        }
    }
    None
}

/// `/settings` 固有モーダル（未保存離脱確認・運用確認）が有効表示中か返す。
pub const fn is_settings_dialog_modal_active(state: OverlayModalState) -> bool {
    state.on_settings_tab && (state.settings_ops_confirm_open || state.settings_unsaved_leave_open)
}

/// いずれかのダイアログモーダル（アプリ更新または `/settings` 固有）が表示中か返す。
///
/// `setup_open` 中のアプリ更新モーダルは抑止される（`is_update_modal_active` 準拠）。
pub const fn is_any_dialog_modal_open(state: OverlayModalState) -> bool {
    (!state.setup_open && state.update_modal_visible) || is_settings_dialog_modal_active(state)
}

/// `Escape` キーのグローバルフォールバック押下時に閉じる最前面レイヤ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeCloseTarget {
    /// アプリ更新確認モーダル。
    UpdateModal,
    /// `/settings` 運用操作確認モーダル。
    SettingsOpsConfirmModal,
    /// `/settings` 未保存離脱確認モーダル。
    SettingsUnsavedLeaveModal,
    /// 共有 `VideoContextMenu`。
    VideoContextMenu,
    /// `/feed` のドロップダウン（チャンネル・カテゴリ等）。
    FeedDropdown,
    /// `/` 再生タブのプルダウン（画質・字幕・音声出力先）。
    PlayDropdown,
}

/// グローバル `Escape` 押下時のオーバーレイ・IME 状態スナップショット。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EscapeOverlayState {
    /// モーダル自身の `DismissModal` アクションで既に消費済みか。
    pub consumed_by_dismiss_modal: bool,
    /// いずれかの `TextInput` が MS-IME 未確定変換中か。
    pub has_ime_marked_text: bool,
    /// 各モーダル層の成立状態。
    pub modals: OverlayModalState,
    /// 共有 `VideoContextMenu` が開いているか。
    pub context_menu_open: bool,
    /// `/feed` ドロップダウンが開いているか。
    pub feed_dropdown_open: bool,
    /// `/` 再生タブのプルダウンが開いているか。
    pub play_dropdown_open: bool,
}

/// `Escape` 押下時にグローバルフォールバックで閉じる最前面レイヤを選択する。
///
/// - `consumed_by_dismiss_modal`（モーダル自身の `DismissModal` で処理済み）、`setup_open`、
///   または IME 未確定変換中（`has_ime_marked_text`）の場合は連鎖閉鎖を避けて `None` を返す。
/// - モーダルが開いている場合は優先順位順（`AppUpdate` > `SettingsOpsConfirm` > `SettingsUnsavedLeave`）で
///   最前面モーダルのみを閉じる。
/// - モーダルが閉じている場合は `VideoContextMenu` > `FeedDropdown` > `PlayDropdown` の順で閉じる。
pub const fn select_escape_close_target(state: EscapeOverlayState) -> Option<EscapeCloseTarget> {
    if state.consumed_by_dismiss_modal || state.modals.setup_open || state.has_ime_marked_text {
        return None;
    }
    match resolve_active_modal(state.modals) {
        Some(OverlayModalKind::AppUpdate) => Some(EscapeCloseTarget::UpdateModal),
        Some(OverlayModalKind::SettingsOpsConfirm) => {
            Some(EscapeCloseTarget::SettingsOpsConfirmModal)
        }
        Some(OverlayModalKind::SettingsUnsavedLeave) => {
            Some(EscapeCloseTarget::SettingsUnsavedLeaveModal)
        }
        Some(OverlayModalKind::SetupWizard) => None,
        None => {
            if state.context_menu_open {
                Some(EscapeCloseTarget::VideoContextMenu)
            } else if state.feed_dropdown_open {
                Some(EscapeCloseTarget::FeedDropdown)
            } else if state.play_dropdown_open {
                Some(EscapeCloseTarget::PlayDropdown)
            } else {
                None
            }
        }
    }
}

/// アプリ更新の適用処理（ダウンロード・インストーラ起動）中または更新モーダル表示中により
/// タブ切替や破壊的運用操作をロックすべきか判定する。
pub const fn is_operation_locked_by_update_apply(
    update_installing: bool,
    update_modal_open: bool,
) -> bool {
    update_installing || update_modal_open
}

/// ルート左 `MouseDown` 時点で非モーダルフォーカスを一時退避してよいか判定する。
///
/// `SetupWizard` またはダイアログモーダル表示中は退避を行わず既存スナップショットを破棄する。
pub const fn should_capture_mouse_down_prev_focus(setup_open: bool, modal_open: bool) -> bool {
    !setup_open && !modal_open
}

/// 非 `Window` 経路でモーダルを開く際に、`MouseDown` 一時退避を `modal_prev_focus` へ昇格する。
///
/// 多重モーダル時は先着の `modal_prev_focus` を維持し、一時退避のみ破棄する。
pub fn promote_modal_prev_focus<T>(
    modal_prev_focus: &mut Option<T>,
    mouse_down_prev_focus: &mut Option<T>,
) {
    if modal_prev_focus.is_none() {
        *modal_prev_focus = mouse_down_prev_focus.take();
    } else {
        *mouse_down_prev_focus = None;
    }
}

/// モーダル表示直前のフォーカスを記録する（多重モーダル時は先着保持）。
///
/// ライブ走査結果（`live`）を優先し、`None` の場合のみ同一クリックの `mouse_down_prev_focus` へフォールバックする。
/// 既に記録済みの場合は上書きせず `mouse_down_prev_focus` のみ破棄する。
pub fn capture_modal_prev_focus_target<T>(
    modal_prev_focus: &mut Option<T>,
    mouse_down_prev_focus: &mut Option<T>,
    live: Option<T>,
) {
    if modal_prev_focus.is_some() {
        *mouse_down_prev_focus = None;
        return;
    }
    if let Some(target) = live {
        *modal_prev_focus = Some(target);
        *mouse_down_prev_focus = None;
    } else if let Some(from_mouse_down) = mouse_down_prev_focus.take() {
        *modal_prev_focus = Some(from_mouse_down);
    }
}

/// 全モーダルが閉じた場合のみ退避済みフォーカスを取り出す。
///
/// `SetupWizard` または背面モーダルが残っている間は `None` を返し、退避先を保持したまま復帰を先送りする。
pub fn take_modal_prev_focus_if_all_closed<T>(
    setup_open: bool,
    modal_open: bool,
    modal_prev_focus: &mut Option<T>,
) -> Option<T> {
    if setup_open || modal_open {
        return None;
    }
    modal_prev_focus.take()
}

/// 退避していた `TextInput` フォーカスへ復帰してよいか判定する（可視かつ有効のみ）。
pub const fn can_restore_text_input_focus(slot_visible: bool, is_disabled: bool) -> bool {
    slot_visible && !is_disabled
}

/// 退避していた `SeekBar` フォーカスへ復帰してよいか判定する（`/play` 表示中かつハンドル存続のみ）。
pub const fn can_restore_seek_bar_focus(on_play_tab: bool, handle_alive: bool) -> bool {
    on_play_tab && handle_alive
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OV-01: 複数モーダル同時成立時の優先順位（SetupWizard > AppUpdate > SettingsOpsConfirm > SettingsUnsavedLeave）と非 `/settings` タブ抑止。
    #[test]
    fn ov_01_resolve_active_modal_priority_and_settings_tab_guard() {
        let all_open = OverlayModalState {
            setup_open: true,
            update_modal_visible: true,
            on_settings_tab: true,
            settings_ops_confirm_open: true,
            settings_unsaved_leave_open: true,
        };
        assert_eq!(
            resolve_active_modal(all_open),
            Some(OverlayModalKind::SetupWizard)
        );

        let no_setup = OverlayModalState {
            setup_open: false,
            ..all_open
        };
        assert_eq!(
            resolve_active_modal(no_setup),
            Some(OverlayModalKind::AppUpdate)
        );
        assert!(is_any_dialog_modal_open(no_setup));

        let settings_both = OverlayModalState {
            update_modal_visible: false,
            ..no_setup
        };
        assert_eq!(
            resolve_active_modal(settings_both),
            Some(OverlayModalKind::SettingsOpsConfirm)
        );

        let leave_only = OverlayModalState {
            settings_ops_confirm_open: false,
            ..settings_both
        };
        assert_eq!(
            resolve_active_modal(leave_only),
            Some(OverlayModalKind::SettingsUnsavedLeave)
        );

        // 非 /settings タブでは /settings 固有モーダルは孤立表示させない
        let off_settings = OverlayModalState {
            on_settings_tab: false,
            ..settings_both
        };
        assert_eq!(resolve_active_modal(off_settings), None);
        assert!(!is_settings_dialog_modal_active(off_settings));
        assert!(!is_any_dialog_modal_open(off_settings));
    }

    /// OV-02: `Escape` 閉鎖対象選択のレイヤ優先順（UpdateModal > OpsConfirm > UnsavedLeave > VideoContextMenu > FeedDropdown > PlayDropdown）。
    #[test]
    fn ov_02_select_escape_close_target_layer_order() {
        let base = EscapeOverlayState {
            consumed_by_dismiss_modal: false,
            has_ime_marked_text: false,
            modals: OverlayModalState {
                setup_open: false,
                update_modal_visible: true,
                on_settings_tab: true,
                settings_ops_confirm_open: true,
                settings_unsaved_leave_open: true,
            },
            context_menu_open: true,
            feed_dropdown_open: true,
            play_dropdown_open: true,
        };
        assert_eq!(
            select_escape_close_target(base),
            Some(EscapeCloseTarget::UpdateModal)
        );

        let no_update = EscapeOverlayState {
            modals: OverlayModalState {
                update_modal_visible: false,
                ..base.modals
            },
            ..base
        };
        assert_eq!(
            select_escape_close_target(no_update),
            Some(EscapeCloseTarget::SettingsOpsConfirmModal)
        );

        let no_ops = EscapeOverlayState {
            modals: OverlayModalState {
                settings_ops_confirm_open: false,
                ..no_update.modals
            },
            ..no_update
        };
        assert_eq!(
            select_escape_close_target(no_ops),
            Some(EscapeCloseTarget::SettingsUnsavedLeaveModal)
        );

        let menu_and_dropdown = EscapeOverlayState {
            modals: OverlayModalState::default(),
            ..base
        };
        assert_eq!(
            select_escape_close_target(menu_and_dropdown),
            Some(EscapeCloseTarget::VideoContextMenu)
        );

        let dropdown_only = EscapeOverlayState {
            context_menu_open: false,
            ..menu_and_dropdown
        };
        assert_eq!(
            select_escape_close_target(dropdown_only),
            Some(EscapeCloseTarget::FeedDropdown)
        );

        let play_dropdown_only = EscapeOverlayState {
            feed_dropdown_open: false,
            ..dropdown_only
        };
        assert_eq!(
            select_escape_close_target(play_dropdown_only),
            Some(EscapeCloseTarget::PlayDropdown)
        );

        let none_open = EscapeOverlayState {
            play_dropdown_open: false,
            ..play_dropdown_only
        };
        assert_eq!(select_escape_close_target(none_open), None);
    }

    /// OV-03: `DismissModal` 消費済み・`setup_open`・IME 未確定変換中はグローバル `Escape` 閉鎖を抑止する。
    #[test]
    fn ov_03_select_escape_close_target_guards() {
        let active = EscapeOverlayState {
            consumed_by_dismiss_modal: false,
            has_ime_marked_text: false,
            modals: OverlayModalState {
                setup_open: false,
                update_modal_visible: false,
                on_settings_tab: true,
                settings_ops_confirm_open: false,
                settings_unsaved_leave_open: true,
            },
            context_menu_open: true,
            feed_dropdown_open: true,
            play_dropdown_open: true,
        };
        assert_eq!(
            select_escape_close_target(active),
            Some(EscapeCloseTarget::SettingsUnsavedLeaveModal)
        );

        // DismissModal で既に消費済みなら背面モーダル・メニューを連鎖閉鎖しない
        assert_eq!(
            select_escape_close_target(EscapeOverlayState {
                consumed_by_dismiss_modal: true,
                ..active
            }),
            None
        );

        // IME 未確定変換中は Escape を IME 変換キャンセルへ譲る
        assert_eq!(
            select_escape_close_target(EscapeOverlayState {
                has_ime_marked_text: true,
                ..active
            }),
            None
        );

        // SetupWizard 表示中は他レイヤを閉じない
        assert_eq!(
            select_escape_close_target(EscapeOverlayState {
                modals: OverlayModalState {
                    setup_open: true,
                    ..active.modals
                },
                ..active
            }),
            None
        );
    }

    /// OV-04: アプリ更新適用中・更新モーダル表示中の操作ロック判定。
    #[test]
    fn ov_04_update_apply_operation_lock() {
        assert!(!is_operation_locked_by_update_apply(false, false));
        assert!(is_operation_locked_by_update_apply(true, false));
        assert!(is_operation_locked_by_update_apply(false, true));
        assert!(is_operation_locked_by_update_apply(true, true));
    }

    /// OV-05: `SetupWizard`・モーダル表示中は `MouseDown` 直前フォーカス退避を抑止する。
    #[test]
    fn ov_05_should_capture_mouse_down_prev_focus_guards() {
        assert!(should_capture_mouse_down_prev_focus(false, false));
        assert!(!should_capture_mouse_down_prev_focus(true, false));
        assert!(!should_capture_mouse_down_prev_focus(false, true));
        assert!(!should_capture_mouse_down_prev_focus(true, true));
    }

    /// OV-06: `promote_modal_prev_focus` は未設定時のみ昇格し、先着記録を保持しつつ一時退避を破棄する。
    #[test]
    fn ov_06_promote_modal_prev_focus_preserves_first_captured() {
        let mut saved: Option<&str> = None;
        let mut mouse_down = Some("search_input");
        promote_modal_prev_focus(&mut saved, &mut mouse_down);
        assert_eq!(saved, Some("search_input"));
        assert_eq!(mouse_down, None);

        let mut second_mouse_down = Some("settings_input");
        promote_modal_prev_focus(&mut saved, &mut second_mouse_down);
        assert_eq!(saved, Some("search_input"));
        assert_eq!(second_mouse_down, None);

        let mut empty_saved: Option<&str> = None;
        let mut empty_mouse_down: Option<&str> = None;
        promote_modal_prev_focus(&mut empty_saved, &mut empty_mouse_down);
        assert_eq!(empty_saved, None);
        assert_eq!(empty_mouse_down, None);
    }

    /// OV-07: `capture_modal_prev_focus_target` のライブ優先・スナップショットフォールバック・先着保持。
    #[test]
    fn ov_07_capture_modal_prev_focus_priority_and_fallback() {
        // ライブ優先でスナップショットは破棄
        let mut saved = None;
        let mut mouse_down = Some("snapshot");
        capture_modal_prev_focus_target(&mut saved, &mut mouse_down, Some("live"));
        assert_eq!(saved, Some("live"));
        assert_eq!(mouse_down, None);

        // ライブ None 時はスナップショットへフォールバック
        let mut saved2 = None;
        let mut mouse_down2 = Some("snapshot");
        capture_modal_prev_focus_target(&mut saved2, &mut mouse_down2, None);
        assert_eq!(saved2, Some("snapshot"));
        assert_eq!(mouse_down2, None);

        // 既に記録済みなら上書きせずスナップショットだけ破棄
        let mut mouse_down3 = Some("new_snapshot");
        capture_modal_prev_focus_target(&mut saved2, &mut mouse_down3, Some("new_live"));
        assert_eq!(saved2, Some("snapshot"));
        assert_eq!(mouse_down3, None);
    }

    /// OV-08: 退避フォーカス取り出しと `TextInput` / `SeekBar` 復帰可否ガード。
    #[test]
    fn ov_08_restore_focus_defer_and_validity_guards() {
        let mut saved = Some("input");
        assert_eq!(
            take_modal_prev_focus_if_all_closed(true, false, &mut saved),
            None
        );
        assert_eq!(saved, Some("input"));
        assert_eq!(
            take_modal_prev_focus_if_all_closed(false, true, &mut saved),
            None
        );
        assert_eq!(saved, Some("input"));
        assert_eq!(
            take_modal_prev_focus_if_all_closed(true, true, &mut saved),
            None
        );
        assert_eq!(
            take_modal_prev_focus_if_all_closed(false, false, &mut saved),
            Some("input")
        );
        assert_eq!(saved, None);

        assert!(can_restore_text_input_focus(true, false));
        assert!(!can_restore_text_input_focus(false, false));
        assert!(!can_restore_text_input_focus(true, true));
        assert!(!can_restore_text_input_focus(false, true));

        assert!(can_restore_seek_bar_focus(true, true));
        assert!(!can_restore_seek_bar_focus(false, true));
        assert!(!can_restore_seek_bar_focus(true, false));
        assert!(!can_restore_seek_bar_focus(false, false));
    }

    /// OV-09: 重畳モーダル（未保存離脱確認 → 更新モーダル）で先着フォーカスを保持し、最終閉鎖時のみ復帰する。
    #[test]
    fn ov_09_nested_modal_focus_lifecycle() {
        let mut saved: Option<&str> = None;

        // 1) 通常クリック直前に TextInput を退避
        assert!(should_capture_mouse_down_prev_focus(false, false));
        let mut mouse_down = Some("settings_filter");

        // 2) 非 Window 経路で未保存離脱確認モーダルを開く -> 退避先を昇格
        promote_modal_prev_focus(&mut saved, &mut mouse_down);
        assert_eq!(saved, Some("settings_filter"));
        assert_eq!(mouse_down, None);

        // 3) 上に更新モーダルを重ねる -> 退避先を上書きしない
        assert!(!should_capture_mouse_down_prev_focus(false, true));
        capture_modal_prev_focus_target(&mut saved, &mut mouse_down, Some("modal_button"));
        assert_eq!(saved, Some("settings_filter"));

        // 4) 更新モーダルのみ閉鎖（未保存離脱確認は開いたまま）-> 復帰を先送りし保持
        assert_eq!(
            take_modal_prev_focus_if_all_closed(false, true, &mut saved),
            None
        );
        assert_eq!(saved, Some("settings_filter"));

        // 5) 未保存離脱確認も閉鎖 -> 退避先を取り出して消費（以降空）
        assert_eq!(
            take_modal_prev_focus_if_all_closed(false, false, &mut saved),
            Some("settings_filter")
        );
        assert_eq!(saved, None);
        assert_eq!(
            take_modal_prev_focus_if_all_closed(false, false, &mut saved),
            None
        );
    }
}
