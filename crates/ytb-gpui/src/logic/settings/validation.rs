//! `/settings` の入力パース・数値範囲検証・画質適用/離脱確認ガード（純粋ロジック）。

use std::collections::HashSet;

use super::CUSTOM_QUALITY;

/// `on` / `true` / `1` / `yes`（大小文字・前後空白許容）のみ `true`、その他・未設定は `false`。
pub fn parse_on_off_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        )
    })
    .unwrap_or(false)
}

/// `off` / `false` / `0` / `no`（大小文字・前後空白許容）のみ `false`、その他・未設定は `true`。
pub fn parse_off_disabled_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "0" | "no"
        )
    })
    .unwrap_or(true)
}

/// `ui.confirm_unsaved` の設定解釈（既定 `true`）。
pub fn ui_confirm_unsaved_enabled(raw: Option<&str>) -> bool {
    parse_off_disabled_enabled(raw)
}

/// `feed.auto_read_days` の保存値を 0 以上の日数へ解釈する（1 以上の整数のみ受理、その他は 0）。
pub fn parse_feed_auto_read_days(raw: Option<&str>) -> u64 {
    let Some(s) = raw.map(str::trim) else {
        return 0;
    };
    if s.is_empty() {
        return 0;
    }
    match s.parse::<i64>() {
        Ok(n) if n > 0 => n as u64,
        _ => 0,
    }
}

/// `pip.geometry` の形式検証（`WxH` + 任意の `±x±y`、2〜5 桁の数値部）。
pub fn is_valid_pip_geometry(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let pos_at = trimmed.find(['+', '-']).unwrap_or(trimmed.len());
    let (wh, pos) = trimmed.split_at(pos_at);
    let Some((w, h)) = wh.split_once('x') else {
        return false;
    };
    let is_digits_2_5 =
        |p: &str| (2..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    if !is_digits_2_5(w) || !is_digits_2_5(h) {
        return false;
    }
    if pos.is_empty() {
        return true;
    }
    // `±x±y` 形式（符号 + 1〜5 桁が 2 回）
    let mut rest = pos;
    for _ in 0..2 {
        let Some(first) = rest.as_bytes().first() else {
            return false;
        };
        if *first != b'+' && *first != b'-' {
            return false;
        }
        rest = &rest[1..];
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if !(1..=5).contains(&digits_len) {
            return false;
        }
        rest = &rest[digits_len..];
    }
    rest.is_empty()
}

pub(super) fn parse_optional_finite_text(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim) else {
        return String::new();
    };
    if s.is_empty() {
        return String::new();
    }
    match s.parse::<f64>() {
        Ok(n) if n.is_finite() => format_clean_number(n, s),
        _ => String::new(),
    }
}

pub(super) fn format_clean_number(n: f64, fallback: &str) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else if fallback.parse::<f64>().ok() == Some(n) {
        fallback.to_string()
    } else {
        n.to_string()
    }
}

/// 画質設定の実効式（プリセット時はその式、カスタム時はトリム済み入力式）。
pub fn effective_quality_format(selected: &str, custom_format: &str) -> String {
    if selected == CUSTOM_QUALITY {
        custom_format.trim().to_string()
    } else {
        selected.to_string()
    }
}

// =============================================================================
// 入力バリデーション
// =============================================================================

/// 任意数値・整数範囲検証の結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeResult {
    Ok(String),
    Invalid(String),
}

/// `wheel.volume_delta` の検証結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WheelDeltaResult {
    Skip,
    Ok(String),
    Invalid(String),
}

/// 前後の空白を除去した比較・検証用文字列を返す。
pub fn normalize_optional_raw(raw: &str) -> String {
    raw.trim().to_string()
}

/// 空欄は既定値リセット（`""`）として受理し、非空は有限数値 `[min, max]` を検証する。
pub fn validate_optional_range(raw: &str, min: f64, max: f64) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok(String::new());
    }
    match trimmed.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= min && n <= max => RangeResult::Ok(trimmed.to_string()),
        _ => RangeResult::Invalid(trimmed.to_string()),
    }
}

/// `feed.auto_read_days` の検証（空欄は `"0"`、非空は 0 以上の整数文字列のみ受理）。
pub fn validate_auto_read_days(raw: &str) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok("0".to_string());
    }
    match trimmed.parse::<u64>() {
        Ok(n) => RangeResult::Ok(n.to_string()),
        Err(_) => RangeResult::Invalid(trimmed.to_string()),
    }
}

/// `wheel.volume_delta` の検証（空欄はスキップ、有限数値かつ `|delta| <= 100` を受理）。
pub fn validate_wheel_delta(raw: &str) -> WheelDeltaResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return WheelDeltaResult::Skip;
    }
    match trimmed.parse::<f64>() {
        Ok(n) if n.is_finite() && n.abs() <= 100.0 => WheelDeltaResult::Ok(trimmed.to_string()),
        _ => WheelDeltaResult::Invalid(trimmed.to_string()),
    }
}

/// `mpv.network_timeout_ms` の検証（空欄は `""`、非空は 0 以上の整数のみ受理）。
pub fn validate_non_negative_int_optional(raw: &str) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok(String::new());
    }
    match trimmed.parse::<u64>() {
        Ok(n) => RangeResult::Ok(n.to_string()),
        Err(_) => RangeResult::Invalid(trimmed.to_string()),
    }
}

// =============================================================================
// 離脱確認・TextInput 可視条件ヘルパ
// =============================================================================

/// `/settings` のフォームが編集・保存・接続テストを実行可能な状態か判定する。
pub fn can_edit_or_save_settings(initialized: bool, loading: bool, saving: bool) -> bool {
    initialized && !loading && !saving
}

/// 全体画質（`quality.format`）保存時の即時適用対象インスタンス ID を抽出する。
/// セッション内で個別画質指定（`format_overrides`）済みのインスタンスは除外する（仕様決定 X）。
pub fn select_quality_apply_targets(live_ids: &[u32], format_overrides: &HashSet<u32>) -> Vec<u32> {
    live_ids
        .iter()
        .copied()
        .filter(|id| !format_overrides.contains(id))
        .collect()
}

/// 全体画質の即時適用対象式を解決する（今回新規保存した式、または前回部分失敗して
/// `pending_quality_apply` に残存し現在実効式と一致する式）。
pub fn resolve_quality_to_apply(
    committed_quality: Option<&str>,
    pending_quality_apply: Option<&str>,
    current_effective_format: &str,
) -> Option<String> {
    if let Some(fmt) = committed_quality.filter(|s| !s.is_empty()) {
        return Some(fmt.to_string());
    }
    if current_effective_format.is_empty() {
        return None;
    }
    pending_quality_apply
        .filter(|&p| p == current_effective_format)
        .map(str::to_string)
}

/// YouTube Data API 接続テスト結果を表示してよいか判定する（テスト実行時のキーと現在入力が一致かつ非空）。
pub fn should_show_ytapi_test_result(tested_key: &str, current_key: &str) -> bool {
    let t = tested_key.trim();
    !t.is_empty() && t == current_key.trim()
}

/// 未保存離脱確認モーダルが現在アクティブ（描画・ショートカット抑止対象）か判定する。
/// `/settings` 以外のタブへ遷移した後に孤立残留しないよう `on_settings_tab` を必須条件とする。
pub fn is_unsaved_leave_modal_active(on_settings_tab: bool, has_pending_leave: bool) -> bool {
    on_settings_tab && has_pending_leave
}

/// 非 `Window` 経路からの未保存離脱確認モーダル起動に伴う遅延フォーカス遷移要求の状態。
///
/// `switch_tab_respecting_unsaved` 等は `&mut Window` を持たないため、起動時に
/// `request_deferred_focus` を立て、`ShellView::render(&mut Window)` で `take_deferred_focus`
/// を 1 回消費して背面 `TextInput` の `blur` とモーダルへの `focus` を実行する。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnsavedLeaveModalFocusState {
    pub needs_focus: bool,
}

impl UnsavedLeaveModalFocusState {
    /// 非 `Window` 経路からモーダルを開いたときに遅延フォーカス移動を要求する。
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

    /// モーダル閉鎖・キャンセル・タブ遷移時に未消費のフォーカス移動要求を解除する。
    pub fn clear(&mut self) {
        self.needs_focus = false;
    }
}

/// `/settings` から別タブへ切り替える際に未保存離脱確認モーダルを表示すべきか判定する。
pub fn should_confirm_unsaved_leave(
    loading_or_uninitialized: bool,
    confirm_unsaved: bool,
    has_changes: bool,
    from_settings: bool,
    to_settings: bool,
) -> bool {
    from_settings && !to_settings && !loading_or_uninitialized && confirm_unsaved && has_changes
}

/// タブ切替要求の発火経路（ナビゲーションバー操作か非 `Window` 自動遷移か）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabSwitchOrigin {
    /// ナビゲーションバーからのユーザー操作（`request_switch_tab`）。
    /// `/settings` 以外にいる場合でも設定保存中・運用処理中は切替をブロックする。
    UserNavBar,
    /// キュー開始・deep link・トースト再生等の自動遷移（`switch_tab_respecting_unsaved`）。
    /// `/settings` から離脱する場合のみ設定保存中・運用処理中でブロックする。
    Programmatic,
}

/// 未保存離脱ガード状態機械への入力スナップショット。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabSwitchGuardInput {
    pub origin: TabSwitchOrigin,
    pub update_locked: bool,
    pub settings_saving: bool,
    pub settings_ops_busy: bool,
    pub loading_or_uninitialized: bool,
    pub confirm_unsaved: bool,
    pub has_changes: bool,
    pub from_settings: bool,
    pub to_settings: bool,
}

/// タブ切替要求に対する判定結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabSwitchDecision {
    /// 更新適用中または設定保存/運用処理中のため切替を抑止する。
    Blocked,
    /// `/settings` の未保存変更破棄確認モーダルを開く。
    ConfirmUnsavedLeave,
    /// 即時にタブを切り替える。
    Switch,
}

/// タブ切替要求をブロック・離脱確認・即時切替のいずれかへ振り分ける。
pub fn decide_tab_switch(input: TabSwitchGuardInput) -> TabSwitchDecision {
    if input.update_locked {
        return TabSwitchDecision::Blocked;
    }
    let leaving_settings = input.from_settings && !input.to_settings;
    let settings_busy = input.settings_saving || input.settings_ops_busy;
    match input.origin {
        TabSwitchOrigin::UserNavBar => {
            if settings_busy {
                return TabSwitchDecision::Blocked;
            }
        }
        TabSwitchOrigin::Programmatic => {
            if leaving_settings && settings_busy {
                return TabSwitchDecision::Blocked;
            }
        }
    }
    if should_confirm_unsaved_leave(
        input.loading_or_uninitialized,
        input.confirm_unsaved,
        input.has_changes,
        input.from_settings,
        input.to_settings,
    ) {
        TabSwitchDecision::ConfirmUnsavedLeave
    } else {
        TabSwitchDecision::Switch
    }
}

/// `/settings` の節内 `TextInput` が現在画面へマウントされているか判定する。
pub fn is_settings_section_input_visible(on_settings_tab: bool, section_visible: bool) -> bool {
    on_settings_tab && section_visible
}

/// `/settings` のカスタム画質 `TextInput` が現在画面へマウントされているか判定する。
pub fn is_settings_custom_quality_input_visible(
    on_settings_tab: bool,
    quality_section_visible: bool,
    is_custom: bool,
) -> bool {
    on_settings_tab && quality_section_visible && is_custom
}
