//! アプリ側キーボードショートカット（FR-79）の純粋ロジック。
//!
//! `src/lib/shortcuts-logic.ts` と同一のキーマップ・設定解釈・ガード判定・選択行遷移を提供する。

/// DB 設定キー（Svelte 版 `shortcuts.svelte.ts` と完全互換）。
pub const SETTING_UI_SHORTCUTS: &str = "ui.shortcuts";

/// ショートカットが引き起こす操作の識別子。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutAction {
    ListNext,
    ListPrev,
    ListPlay,
    ListQueueAdd,
    QueueToggle,
}

/// ショートカット実行可否を判定する画面状態ガード。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShortcutGuard {
    /// モーダル（確認・更新等）表示中。
    pub modal_open: bool,
    /// `SetupWizard` 表示中。
    pub setup_open: bool,
    /// `VideoContextMenu` 表示中。
    pub context_menu_open: bool,
    /// テキスト入力要素へフォーカス中。
    pub text_input_focused: bool,
    /// ボタン・リンク等の既定起動対象へフォーカス中（`Enter` のみ要素側を優先）。
    pub activate_target_focused: bool,
}

/// 各 `TextInput`（または画面単位の入力群）の表示状態と `FocusHandle` 状態。
///
/// GPUI では `TextInput` が非表示・アンマウントされても `FocusHandle` 側のフォーカスが
/// 自動解除されないことがあるため、ショートカット抑止判定（現在可視かつフォーカス中）と
/// 共有オーバーレイ開始前の残存フォーカス掃除判定（非表示の残存ハンドルも含む）を分離して扱う。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextInputFocusState {
    /// 現在の画面・パネル・オーバーレイ開閉状態のもとで入力欄が可視か。
    pub visible: bool,
    /// 対応する `TextInput` の `FocusHandle` が現在ウィンドウ上でフォーカスされているか。
    pub handle_focused: bool,
}

/// 可視状態の `TextInput` のいずれかがフォーカス中か判定する（ショートカット抑止専用）。
///
/// 非表示となった入力欄の残存 `FocusHandle` では `false` を返し、ショートカットの恒久抑止を防ぐ。
pub fn has_visible_focused_text_input(states: &[TextInputFocusState]) -> bool {
    states.iter().any(|s| s.visible && s.handle_focused)
}

/// 可視・非表示を問わずいずれかの `TextInput` の `FocusHandle` がフォーカス中か判定する
/// （共有オーバーレイ開始前の先行 `window.blur()` 用）。
///
/// 非 `Window` 経路で閉鎖された `VideoContextMenu` 内部入力等の残存フォーカスを検出し、
/// 再マウント時のフォーカス自動復帰を防ぐ。
pub fn has_any_focused_text_input_handle(states: &[TextInputFocusState]) -> bool {
    states.iter().any(|s| s.handle_focused)
}

/// キューパネルの「プレイリストとして保存」入力欄が現在画面上へマウントされているか判定する。
///
/// 実描画条件（パネル表示中・キュー明細タブ表示中・保存入力展開中・選択中キューが非空）と一致させ、
/// 非 `Window` 経路でキューが空になって非表示化した残存フォーカスでショートカットを恒久抑止しない。
pub fn is_save_playlist_input_visible(
    panel_open: bool,
    on_queue_items_tab: bool,
    save_playlist_open: bool,
    selected_queue_non_empty: bool,
) -> bool {
    panel_open && on_queue_items_tab && save_playlist_open && selected_queue_non_empty
}

/// キューパネルのブックマーク編集入力欄が現在画面上へマウントされているか判定する。
///
/// 実描画条件（パネル表示中・ブックマークタブ表示中・編集対象 ID が現在の一覧に存在）と一致させる。
pub fn is_bookmark_label_input_visible(
    panel_open: bool,
    on_bookmarks_tab: bool,
    editing_target_exists: bool,
) -> bool {
    panel_open && on_bookmarks_tab && editing_target_exists
}

/// `/library` 画面のサブタブ内検索入力欄（履歴検索・横断検索）が現在画面上へマウントされているか判定する。
///
/// 実描画条件（`/library` タブ表示中かつ対象サブタブがアクティブ）と一致させ、
/// 非表示サブタブや他画面へ切り替わった後の残存フォーカスでショートカットを恒久抑止しない。
pub fn is_library_tab_input_visible(on_library_tab: bool, on_target_sub_tab: bool) -> bool {
    on_library_tab && on_target_sub_tab
}

/// `/library` プレイリストタブのインラインリネーム入力欄が現在画面上へマウントされているか判定する。
///
/// 実描画条件（`/library` タブ表示中・プレイリストサブタブ表示中・リネーム対象 ID が
/// 現在の一覧に存在）と一致させる。
pub fn is_playlist_rename_input_visible(
    on_library_tab: bool,
    on_playlists_sub_tab: bool,
    renaming_target_exists: bool,
) -> bool {
    on_library_tab && on_playlists_sub_tab && renaming_target_exists
}

/// 有効化設定 `ui.shortcuts` を解釈する（既定 `off`、`"on"` / `"true"` / `"1"` / `"yes"` のみ有効）。
/// 前後空白と大小文字を許容する。
pub fn shortcuts_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        )
    })
    .unwrap_or(false)
}

/// キー入力を既定キーマップへ解決する。
///
/// - `Ctrl` / `Alt` / `Meta` 付きは OS・ブラウザ側ショートカット優先のため対象外（`None`）。
/// - 1 文字キー（`j` / `k` / `a` / `q`）は大小文字を区別し、`Shift` 押下や大文字は対象外。
/// - 方向キー・`Enter` は GPUI 名（`"down"` / `"up"` / `"enter"`）と DOM 名
///   （`"ArrowDown"` / `"ArrowUp"` / `"Enter"`）の双方を受理する。
pub fn resolve_shortcut(
    key: &str,
    ctrl: bool,
    alt: bool,
    meta: bool,
    shift: bool,
) -> Option<ShortcutAction> {
    if ctrl || alt || meta {
        return None;
    }
    match key {
        "j" if !shift => Some(ShortcutAction::ListNext),
        "ArrowDown" | "down" => Some(ShortcutAction::ListNext),
        "k" if !shift => Some(ShortcutAction::ListPrev),
        "ArrowUp" | "up" => Some(ShortcutAction::ListPrev),
        "Enter" | "enter" => Some(ShortcutAction::ListPlay),
        "a" if !shift => Some(ShortcutAction::ListQueueAdd),
        "q" if !shift => Some(ShortcutAction::QueueToggle),
        _ => None,
    }
}

/// 現在の画面状態ガードと有効化設定のもとで、ショートカットを実行してよいか判定する。
pub fn can_dispatch_shortcut(enabled: bool, action: ShortcutAction, guard: ShortcutGuard) -> bool {
    if !enabled
        || guard.modal_open
        || guard.setup_open
        || guard.context_menu_open
        || guard.text_input_focused
    {
        return false;
    }
    if action == ShortcutAction::ListPlay && guard.activate_target_focused {
        return false;
    }
    true
}

/// 一覧選択カーソルの移動先インデックスを返す。
///
/// - `len == 0` なら常に `-1`（未選択）。
/// - 未選択（`cur < 0`）から下移動（`delta >= 0`）は先頭 `0`、上移動（`delta < 0`）は末尾 `len - 1`。
/// - 選択中は `0..len-1` にクランプし、端で折り返さない。
pub fn move_index(cur: isize, delta: isize, len: usize) -> isize {
    if len == 0 {
        return -1;
    }
    let last = (len - 1) as isize;
    if cur < 0 {
        return if delta >= 0 { 0 } else { last };
    }
    cur.saturating_add(delta).clamp(0, last)
}

/// `/library` 内のショートカット対象一覧タブ種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryShortcutTab {
    History,
    Favorites,
    Playlists,
    WatchLater,
    Search,
}

/// 一覧キーボードショートカットの選択行識別子。
/// 生インデックスではなくタブ別の不変識別子で追従し、行消滅時は未選択へ戻す。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutRowKey {
    /// `/` 再生画面内の展開中関連動画パネル `(instance_id, video_id)`。
    Related(u32, String),
    /// `/feed` 購読フィード一覧内の動画行 `video_id`。
    Feed(String),
    /// `/search` 検索結果一覧内の動画行 `video_id`。
    Search(String),
    /// `/library` 各一覧タブ（履歴・お気に入り・プレイリスト・あとで見る・横断検索）内の動画行 `(tab, video_id)`。
    Library(LibraryShortcutTab, String),
}

/// 選択中の行識別子（例: `ShortcutRowKey`）から現在の可視一覧内インデックスを解決する。
/// 一覧更新（先行カード閉鎖・パネル再展開・チャンネルブロック等）で該当行が消滅した場合は `-1` を返す。
#[cfg(test)]
pub fn resolve_selected_index<K: PartialEq>(selected: Option<&K>, visible_keys: &[K]) -> isize {
    selected
        .and_then(|sel| visible_keys.iter().position(|k| k == sel))
        .map(|idx| idx as isize)
        .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SC-01: 既定キーマップ（`j`/`ArrowDown`/`down`, `k`/`ArrowUp`/`up`, `Enter`/`enter`, `a`, `q`）。
    #[test]
    fn sc_01_default_keymap() {
        assert_eq!(
            resolve_shortcut("j", false, false, false, false),
            Some(ShortcutAction::ListNext)
        );
        assert_eq!(
            resolve_shortcut("ArrowDown", false, false, false, false),
            Some(ShortcutAction::ListNext)
        );
        assert_eq!(
            resolve_shortcut("down", false, false, false, false),
            Some(ShortcutAction::ListNext)
        );
        assert_eq!(
            resolve_shortcut("k", false, false, false, false),
            Some(ShortcutAction::ListPrev)
        );
        assert_eq!(
            resolve_shortcut("ArrowUp", false, false, false, false),
            Some(ShortcutAction::ListPrev)
        );
        assert_eq!(
            resolve_shortcut("up", false, false, false, false),
            Some(ShortcutAction::ListPrev)
        );
        assert_eq!(
            resolve_shortcut("Enter", false, false, false, false),
            Some(ShortcutAction::ListPlay)
        );
        assert_eq!(
            resolve_shortcut("enter", false, false, false, false),
            Some(ShortcutAction::ListPlay)
        );
        assert_eq!(
            resolve_shortcut("a", false, false, false, false),
            Some(ShortcutAction::ListQueueAdd)
        );
        assert_eq!(
            resolve_shortcut("q", false, false, false, false),
            Some(ShortcutAction::QueueToggle)
        );
    }

    /// SC-02: `ui.shortcuts` の解釈（`"on"` 系のみ有効、未設定・その他は既定 `off`）。
    #[test]
    fn sc_02_shortcuts_enabled_parsing() {
        for v in ["on", "ON", " on ", "true", "TRUE", "1", "yes", " Yes "] {
            assert!(shortcuts_enabled(Some(v)), "expected enabled for {v:?}");
        }
        assert!(!shortcuts_enabled(None));
        for v in ["", "off", "0", "no", "false", "enabled"] {
            assert!(!shortcuts_enabled(Some(v)), "expected disabled for {v:?}");
        }
    }

    /// SC-03: 未割当キー・大文字・`Shift` 付き 1 文字キー・`Ctrl`/`Alt`/`Meta` 付きは除外。
    #[test]
    fn sc_03_unmapped_and_modifiers_excluded() {
        assert_eq!(resolve_shortcut("x", false, false, false, false), None);
        assert_eq!(resolve_shortcut("Escape", false, false, false, false), None);
        // 1 文字キーは大小区別（大文字および Shift 押下を除外）
        assert_eq!(resolve_shortcut("J", false, false, false, false), None);
        assert_eq!(resolve_shortcut("K", false, false, false, false), None);
        assert_eq!(resolve_shortcut("A", false, false, false, false), None);
        assert_eq!(resolve_shortcut("Q", false, false, false, false), None);
        assert_eq!(resolve_shortcut("j", false, false, false, true), None);
        assert_eq!(resolve_shortcut("k", false, false, false, true), None);
        assert_eq!(resolve_shortcut("a", false, false, false, true), None);
        assert_eq!(resolve_shortcut("q", false, false, false, true), None);
        // Ctrl / Alt / Meta 付きは全キー対象外
        assert_eq!(resolve_shortcut("j", true, false, false, false), None);
        assert_eq!(resolve_shortcut("j", false, true, false, false), None);
        assert_eq!(resolve_shortcut("q", false, false, true, false), None);
        assert_eq!(resolve_shortcut("Enter", true, false, false, false), None);
        assert_eq!(resolve_shortcut("down", false, true, false, false), None);
    }

    /// SC-04: `move_index` の未選択出入り・端クランプ・空一覧。
    #[test]
    fn sc_04_move_index_transitions() {
        // 未選択 (-1) から下は 0、上は len - 1
        assert_eq!(move_index(-1, 1, 5), 0);
        assert_eq!(move_index(-1, -1, 5), 4);

        // 選択中は前後移動し、端でクランプ（折り返さない）
        assert_eq!(move_index(2, 1, 5), 3);
        assert_eq!(move_index(2, -1, 5), 1);
        assert_eq!(move_index(4, 1, 5), 4);
        assert_eq!(move_index(0, -1, 5), 0);

        // 空一覧は常に -1
        assert_eq!(move_index(-1, 1, 0), -1);
        assert_eq!(move_index(3, 1, 0), -1);
        assert_eq!(move_index(0, -1, 0), -1);
    }

    /// SC-05: モーダル・SetupWizard・コンテキストメニュー・入力フォーカス・Enter 既定起動ガード。
    #[test]
    fn sc_05_dispatch_guards() {
        let clean = ShortcutGuard::default();
        assert!(!can_dispatch_shortcut(
            false,
            ShortcutAction::ListNext,
            clean
        ));
        assert!(can_dispatch_shortcut(true, ShortcutAction::ListNext, clean));
        assert!(can_dispatch_shortcut(true, ShortcutAction::ListPlay, clean));

        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::QueueToggle,
            ShortcutGuard {
                modal_open: true,
                ..clean
            }
        ));
        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::ListNext,
            ShortcutGuard {
                setup_open: true,
                ..clean
            }
        ));
        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::ListNext,
            ShortcutGuard {
                context_menu_open: true,
                ..clean
            }
        ));
        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::ListQueueAdd,
            ShortcutGuard {
                text_input_focused: true,
                ..clean
            }
        ));

        // ボタン・リンク上の Enter は要素既定起動を優先するが、他の操作は妨げない
        let on_button = ShortcutGuard {
            activate_target_focused: true,
            ..clean
        };
        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::ListPlay,
            on_button
        ));
        assert!(can_dispatch_shortcut(
            true,
            ShortcutAction::ListNext,
            on_button
        ));
    }

    /// SC-06: 識別子ベースの選択カーソル解決で先行カード閉鎖・行消滅時の誤発火を防ぐ。
    #[test]
    fn sc_06_resolve_selected_index_tracks_identity_across_mutations() {
        let initial = vec![(1u32, "vidA"), (1, "vidB"), (2, "vidC"), (2, "vidD")];
        let sel = Some((2u32, "vidC"));
        assert_eq!(resolve_selected_index(sel.as_ref(), &initial), 2);

        // 先行カード 1 が閉じてもカード 2 の vidC に正しく追従する
        let after_card1_closed = vec![(2u32, "vidC"), (2, "vidD")];
        assert_eq!(resolve_selected_index(sel.as_ref(), &after_card1_closed), 0);

        // 選択中の行がブロック等で消滅した場合は未選択 (-1) へ戻り、別動画へずれない
        let after_blocked = vec![(2u32, "vidD")];
        assert_eq!(resolve_selected_index(sel.as_ref(), &after_blocked), -1);
        assert_eq!(move_index(-1, 1, after_blocked.len()), 0);

        // パネル再展開で別動画集合になった場合も未選択扱い
        let reopened = vec![(2u32, "vidX"), (2, "vidY")];
        assert_eq!(resolve_selected_index(sel.as_ref(), &reopened), -1);
    }

    /// SC-07: `ShortcutRowKey` で `/` 関連動画と `/feed` フィード行の識別子を分離して追従する。
    #[test]
    fn sc_07_shortcut_row_key_tracks_related_and_feed_separately() {
        let feed_rows = vec![
            ShortcutRowKey::Feed("vid1".into()),
            ShortcutRowKey::Feed("vid2".into()),
            ShortcutRowKey::Feed("vid3".into()),
        ];
        let sel_feed = Some(ShortcutRowKey::Feed("vid2".into()));
        assert_eq!(resolve_selected_index(sel_feed.as_ref(), &feed_rows), 1);

        // 先頭行が既読除去されても vid2 に追従する
        let after_read = vec![
            ShortcutRowKey::Feed("vid2".into()),
            ShortcutRowKey::Feed("vid3".into()),
        ];
        assert_eq!(resolve_selected_index(sel_feed.as_ref(), &after_read), 0);

        // 選択中の行がブロック・既読で消滅したら未選択へ戻る
        let after_removed = vec![ShortcutRowKey::Feed("vid3".into())];
        assert_eq!(
            resolve_selected_index(sel_feed.as_ref(), &after_removed),
            -1
        );

        // 同動画 ID でも Related と Feed は一致しない
        let related_rows = vec![ShortcutRowKey::Related(1, "vid2".into())];
        assert_eq!(resolve_selected_index(sel_feed.as_ref(), &related_rows), -1);
    }

    /// SC-08: `ShortcutRowKey::Search` が追加読込・ブロック・新規検索による行変化と他タブ識別子分離を保つ。
    #[test]
    fn sc_08_shortcut_row_key_search_tracking_and_isolation() {
        let search_rows = vec![
            ShortcutRowKey::Search("vid1".into()),
            ShortcutRowKey::Search("vid2".into()),
        ];
        let sel_search = Some(ShortcutRowKey::Search("vid2".into()));
        assert_eq!(resolve_selected_index(sel_search.as_ref(), &search_rows), 1);

        // さらに読み込む追記後も選択行 vid2 に追従する
        let after_load_more = vec![
            ShortcutRowKey::Search("vid1".into()),
            ShortcutRowKey::Search("vid2".into()),
            ShortcutRowKey::Search("vid3".into()),
        ];
        assert_eq!(
            resolve_selected_index(sel_search.as_ref(), &after_load_more),
            1
        );

        // 先行行がブロック除外されても vid2 に追従し、選択行自身が消滅したら -1 に戻る
        let after_preceding_blocked = vec![
            ShortcutRowKey::Search("vid2".into()),
            ShortcutRowKey::Search("vid3".into()),
        ];
        assert_eq!(
            resolve_selected_index(sel_search.as_ref(), &after_preceding_blocked),
            0
        );
        let after_selected_blocked = vec![ShortcutRowKey::Search("vid3".into())];
        assert_eq!(
            resolve_selected_index(sel_search.as_ref(), &after_selected_blocked),
            -1
        );

        // 同動画 ID でも Feed / Related とは一致しない
        assert_eq!(
            resolve_selected_index(
                sel_search.as_ref(),
                &[
                    ShortcutRowKey::Feed("vid2".into()),
                    ShortcutRowKey::Related(1, "vid2".into()),
                ],
            ),
            -1
        );
    }

    /// SC-09: 非表示入力の残存フォーカス（`visible: false, handle_focused: true`）では
    /// ショートカットを恒久抑止せず、オーバーレイ開始前の先行 blur 対象としてのみ検出する。
    #[test]
    fn sc_09_hidden_residual_text_input_focus_triggers_blur_without_blocking_shortcuts() {
        let states = [
            TextInputFocusState {
                visible: true,
                handle_focused: false,
            },
            // 非 Window 経路で閉じた VideoContextMenu の内部入力に残存フォーカスがある状態
            TextInputFocusState {
                visible: false,
                handle_focused: true,
            },
        ];

        assert!(!has_visible_focused_text_input(&states));
        assert!(has_any_focused_text_input_handle(&states));

        // ショートカット抑止判定には残存フォーカスが波及せず、j/k/Enter が実行できる
        let guard = ShortcutGuard {
            text_input_focused: has_visible_focused_text_input(&states),
            ..Default::default()
        };
        assert!(can_dispatch_shortcut(true, ShortcutAction::ListNext, guard));
        assert!(can_dispatch_shortcut(true, ShortcutAction::ListPlay, guard));
    }

    /// SC-10: 可視フォーカス・非フォーカス・空スライスに対する 2 判定関数の基本境界。
    #[test]
    fn sc_10_visible_focused_unfocused_and_empty_text_input_states() {
        // 空スライスおよび全非フォーカスでは双方 false
        assert!(!has_visible_focused_text_input(&[]));
        assert!(!has_any_focused_text_input_handle(&[]));

        let all_unfocused = [
            TextInputFocusState {
                visible: true,
                handle_focused: false,
            },
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            },
        ];
        assert!(!has_visible_focused_text_input(&all_unfocused));
        assert!(!has_any_focused_text_input_handle(&all_unfocused));

        // 可視かつフォーカス中が 1 つでもあれば双方 true となりショートカットを抑止する
        let visible_focused = [
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            },
            TextInputFocusState {
                visible: true,
                handle_focused: true,
            },
        ];
        assert!(has_visible_focused_text_input(&visible_focused));
        assert!(has_any_focused_text_input_handle(&visible_focused));

        let guard = ShortcutGuard {
            text_input_focused: has_visible_focused_text_input(&visible_focused),
            ..Default::default()
        };
        assert!(!can_dispatch_shortcut(
            true,
            ShortcutAction::ListNext,
            guard
        ));
    }

    /// SC-11: 他画面タブの残存フォーカスと現在画面の可視非フォーカス入力が混在する境界。
    #[test]
    fn sc_11_cross_tab_residual_focus_and_mixed_visible_states() {
        // Play タブ表示中に非表示の Feed タブ入力へフォーカスが残存しているケース
        let cross_tab_residual = [
            TextInputFocusState {
                visible: true,
                handle_focused: false,
            }, // play_input
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            }, // save_playlist_input
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            }, // bookmark_label_input
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            }, // context_menu.input
            TextInputFocusState {
                visible: false,
                handle_focused: true,
            }, // feed inputs (非表示タブの残存)
            TextInputFocusState {
                visible: false,
                handle_focused: false,
            }, // search input
        ];
        assert!(!has_visible_focused_text_input(&cross_tab_residual));
        assert!(has_any_focused_text_input_handle(&cross_tab_residual));

        // 非表示残存と別スロットの可視フォーカスが並存する場合は双方 true
        let mixed_with_visible_focus = [
            TextInputFocusState {
                visible: false,
                handle_focused: true,
            },
            TextInputFocusState {
                visible: true,
                handle_focused: false,
            },
            TextInputFocusState {
                visible: true,
                handle_focused: true,
            },
        ];
        assert!(has_visible_focused_text_input(&mixed_with_visible_focus));
        assert!(has_any_focused_text_input_handle(&mixed_with_visible_focus));
    }

    /// SC-12: キューパネル内入力欄（`save_playlist_input` / `bookmark_label_input`）の可視判定が
    /// 実マウント条件と一致し、キュー空化やタブ切替・編集対象消滅後の残存フォーカスでショートカットを抑止しない。
    #[test]
    fn sc_12_queue_panel_text_input_visibility_matches_mount_conditions() {
        // 全条件が揃うときのみ可視
        assert!(is_save_playlist_input_visible(true, true, true, true));
        assert!(!is_save_playlist_input_visible(false, true, true, true));
        assert!(!is_save_playlist_input_visible(true, false, true, true));
        assert!(!is_save_playlist_input_visible(true, true, false, true));
        assert!(!is_save_playlist_input_visible(true, true, true, false));

        assert!(is_bookmark_label_input_visible(true, true, true));
        assert!(!is_bookmark_label_input_visible(false, true, true));
        assert!(!is_bookmark_label_input_visible(true, false, true));
        assert!(!is_bookmark_label_input_visible(true, true, false));

        // 選択中キューが空化・編集対象ブックマークが消滅した状態で残存フォーカスがあっても
        // ショートカット抑止判定は false、先行 blur 判定は true となる
        let stale_queue_panel_inputs = [
            TextInputFocusState {
                visible: is_save_playlist_input_visible(true, true, true, false),
                handle_focused: true,
            },
            TextInputFocusState {
                visible: is_bookmark_label_input_visible(true, true, false),
                handle_focused: false,
            },
        ];
        assert!(!has_visible_focused_text_input(&stale_queue_panel_inputs));
        assert!(has_any_focused_text_input_handle(&stale_queue_panel_inputs));
        assert!(can_dispatch_shortcut(
            true,
            ShortcutAction::QueueToggle,
            ShortcutGuard {
                text_input_focused: has_visible_focused_text_input(&stale_queue_panel_inputs),
                ..Default::default()
            },
        ));
    }

    /// SC-13: `/library` 各一覧タブの行識別子追従（サブタブ別分離・先頭削除追従・対象削除時は未選択化）。
    #[test]
    fn sc_13_library_row_key_tracking_and_pruning() {
        let sel_hist = Some(ShortcutRowKey::Library(
            LibraryShortcutTab::History,
            "vid2".into(),
        ));
        let initial_hist = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vid1".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vid2".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vid3".into()),
        ];
        assert_eq!(resolve_selected_index(sel_hist.as_ref(), &initial_hist), 1);

        // 先頭行削除でインデックスが詰まっても `vid2` を追従する
        let after_head_removed = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vid2".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vid3".into()),
        ];
        assert_eq!(
            resolve_selected_index(sel_hist.as_ref(), &after_head_removed),
            0
        );

        // 選択中行が削除された場合は -1（未選択）へ戻る
        let after_selected_removed = vec![ShortcutRowKey::Library(
            LibraryShortcutTab::History,
            "vid3".into(),
        )];
        assert_eq!(
            resolve_selected_index(sel_hist.as_ref(), &after_selected_removed),
            -1
        );

        // 別サブタブ（Favorites / WatchLater / Search）や他画面の同一 video_id には一致しない
        let other_tabs = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::Favorites, "vid2".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::WatchLater, "vid2".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Search, "vid2".into()),
            ShortcutRowKey::Feed("vid2".into()),
            ShortcutRowKey::Search("vid2".into()),
        ];
        assert_eq!(resolve_selected_index(sel_hist.as_ref(), &other_tabs), -1);
    }

    /// SC-14: `/library` 履歴検索・横断検索入力欄の可視判定が実マウント条件と一致し、
    /// 非表示サブタブの残存フォーカスでショートカットを恒久抑止しない。
    #[test]
    fn sc_14_library_search_input_visibility_matches_sub_tab() {
        assert!(is_library_tab_input_visible(true, true));
        assert!(!is_library_tab_input_visible(false, true));
        assert!(!is_library_tab_input_visible(true, false));
        assert!(!is_library_tab_input_visible(false, false));

        // `/library` のお気に入りタブ表示中に非表示の履歴検索入力へフォーカスが残存しても
        // ショートカット抑止判定は false、先行 blur 判定は true となる
        let states = [
            TextInputFocusState {
                visible: is_library_tab_input_visible(true, false),
                handle_focused: true,
            }, // history_search_input (非表示サブタブ残存)
            TextInputFocusState {
                visible: is_library_tab_input_visible(true, false),
                handle_focused: false,
            }, // cross_search_input
        ];
        assert!(!has_visible_focused_text_input(&states));
        assert!(has_any_focused_text_input_handle(&states));
    }

    /// SC-15: `LibraryShortcutTab::Playlists` の選択行識別子追従・並べ替え追従・他サブタブ隔離・削除時未選択化。
    #[test]
    fn sc_15_library_playlist_row_key_tracking_and_isolation() {
        let sel_pl = Some(ShortcutRowKey::Library(
            LibraryShortcutTab::Playlists,
            "vidB".into(),
        ));
        let initial = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidA".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidB".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidC".into()),
        ];
        assert_eq!(resolve_selected_index(sel_pl.as_ref(), &initial), 1);

        // 並べ替えで `vidB` が末尾へ移っても識別子で追従する
        let reordered = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidA".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidC".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidB".into()),
        ];
        assert_eq!(resolve_selected_index(sel_pl.as_ref(), &reordered), 2);

        // 削除または別プレイリスト切替で消滅したら -1 へ戻る
        let after_removed = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidA".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Playlists, "vidC".into()),
        ];
        assert_eq!(resolve_selected_index(sel_pl.as_ref(), &after_removed), -1);

        // 他サブタブの同一 video_id には一致しない
        let other = vec![
            ShortcutRowKey::Library(LibraryShortcutTab::History, "vidB".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Favorites, "vidB".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::WatchLater, "vidB".into()),
            ShortcutRowKey::Library(LibraryShortcutTab::Search, "vidB".into()),
        ];
        assert_eq!(resolve_selected_index(sel_pl.as_ref(), &other), -1);
    }

    /// SC-16: プレイリストタブ 4 入力欄（新規名・取込 URL・取込名・インラインリネーム）の可視判定と残存フォーカス分離。
    #[test]
    fn sc_16_playlist_tab_text_inputs_visibility_and_residual_focus() {
        assert!(is_playlist_rename_input_visible(true, true, true));
        assert!(!is_playlist_rename_input_visible(true, true, false));
        assert!(!is_playlist_rename_input_visible(true, false, true));
        assert!(!is_playlist_rename_input_visible(false, true, true));

        // プレイリストタブ表示中でもリネーム対象が消滅していればリネーム入力の残存フォーカスはショートカットを抑止しない
        let states_stale_rename = [
            TextInputFocusState {
                visible: is_library_tab_input_visible(true, true),
                handle_focused: false,
            }, // new_name
            TextInputFocusState {
                visible: is_library_tab_input_visible(true, true),
                handle_focused: false,
            }, // import_url
            TextInputFocusState {
                visible: is_library_tab_input_visible(true, true),
                handle_focused: false,
            }, // import_name
            TextInputFocusState {
                visible: is_playlist_rename_input_visible(true, true, false),
                handle_focused: true,
            }, // inline rename (対象消滅残存)
        ];
        assert!(!has_visible_focused_text_input(&states_stale_rename));
        assert!(has_any_focused_text_input_handle(&states_stale_rename));

        // リネーム対象が存在かつフォーカス中ならショートカットを抑止する
        let states_active_rename = [TextInputFocusState {
            visible: is_playlist_rename_input_visible(true, true, true),
            handle_focused: true,
        }];
        assert!(has_visible_focused_text_input(&states_active_rename));
    }
}
