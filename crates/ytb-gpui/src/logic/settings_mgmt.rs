//! `/settings` 管理・運用 6 節（カテゴリ・ブロック・NG フィルタ・NG ユーザー・運用・通知履歴）の
//! 純粋ロジック（Phase 4-8b）。
//!
//! 兄弟モジュールへの依存を持たず、`i18n` と `ytb_core::model` のみへ依存する。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ytb_core::model::{
    BlockedChannel, Category, Filter, FILTER_KINDS as CORE_FILTER_KINDS,
    FILTER_TARGETS as CORE_FILTER_TARGETS,
};

use crate::i18n::{t, Language};
use crate::logic::async_guard::{GenerationToken, InFlightTracker, RequestGeneration};

/// NG フィルタ対象一覧（`ytb_core::model::FILTER_TARGETS` と同一）。
pub const FILTER_TARGETS: &[&str] = CORE_FILTER_TARGETS;

/// NG フィルタ種別一覧（`ytb_core::model::FILTER_KINDS` と同一）。
pub const FILTER_KINDS: &[&str] = CORE_FILTER_KINDS;

/// 通知履歴の最大保持件数（セッション内メモリ保持、超過時は古い方から削除）。
pub const NOTICE_HISTORY_MAX: usize = 200;

/// 既定のデータバックアップファイル名。
pub const DEFAULT_BACKUP_FILE_NAME: &str = "yt-browser-backup.json";

/// `chat_author` フィルタのうち NG ユーザー節で扱う行（`literal` / `regex` のみ、`highlight` 除外）を抽出する。
/// 入力順（`filter_list` の ID 昇順）を維持する。
pub fn ng_author_rows(filters: &[Filter]) -> Vec<Filter> {
    filters
        .iter()
        .filter(|f| f.target == "chat_author" && (f.kind == "literal" || f.kind == "regex"))
        .cloned()
        .collect()
}

/// フィルタ対象の i18n キーを返す（未定義値は `None`）。
pub fn filter_target_label_key(target: &str) -> Option<&'static str> {
    match target {
        "video_title" => Some("filter.target.video_title"),
        "video_desc" => Some("filter.target.video_desc"),
        "channel_title" => Some("filter.target.channel_title"),
        "channel_id" => Some("filter.target.channel_id"),
        "chat_text" => Some("filter.target.chat_text"),
        "chat_author" => Some("filter.target.chat_author"),
        _ => None,
    }
}

/// フィルタ対象の表示ラベルを解決する（未定義値は生値を返す）。
pub fn filter_target_label(lang: Language, target: &str) -> String {
    match filter_target_label_key(target) {
        Some(key) => t(lang, key).to_string(),
        None => target.to_string(),
    }
}

/// フィルタ種別の i18n キーを返す（未定義値は `None`）。
pub fn filter_kind_label_key(kind: &str) -> Option<&'static str> {
    match kind {
        "literal" => Some("filter.kind.literal"),
        "regex" => Some("filter.kind.regex"),
        "highlight" => Some("filter.kind.highlight"),
        _ => None,
    }
}

/// フィルタ種別の表示ラベルを解決する（未定義値は生値を返す）。
pub fn filter_kind_label(lang: Language, kind: &str) -> String {
    match filter_kind_label_key(kind) {
        Some(key) => t(lang, key).to_string(),
        None => kind.to_string(),
    }
}

/// 通知履歴の 1 エントリ（アクションはラベル表示のみ保持）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeHistoryEntry {
    pub id: u64,
    pub msg: String,
    pub at_epoch_ms: i64,
    pub action_label: Option<String>,
}

/// セッション内の通知履歴ストア（上限 `NOTICE_HISTORY_MAX` 件）。
#[derive(Clone, Debug, Default)]
pub struct NoticeHistoryStore {
    entries: VecDeque<NoticeHistoryEntry>,
}

impl NoticeHistoryStore {
    /// 履歴へ 1 件追加し、上限を超えた分は古い方から落とす。
    pub fn push(&mut self, entry: NoticeHistoryEntry) {
        self.entries.push_back(entry);
        while self.entries.len() > NOTICE_HISTORY_MAX {
            self.entries.pop_front();
        }
    }

    /// 新しい順（降順）の参照一覧を返す。
    pub fn items_desc(&self) -> Vec<&NoticeHistoryEntry> {
        self.entries.iter().rev().collect()
    }

    /// 保持件数を返す。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 履歴が空か返す。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 履歴を全消去する。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// 現在の UNIX エポックミリ秒を返す。
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 通知発行時刻（UNIX エポックミリ秒）をローカル時刻 `HH:MM:SS` へ整形する。
pub fn format_notice_at(epoch_ms: i64, tz_offset_minutes: i32) -> String {
    let local_sec = epoch_ms.div_euclid(1_000) + i64::from(tz_offset_minutes) * 60;
    let secs_in_day = local_sec.rem_euclid(86_400);
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;
    let s = secs_in_day % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// 診断 zip 保存ダイアログの既定ファイル名
/// （`yt-browser-diag-<yyyymmdd>-<hhmmss>.zip`、ローカル時刻）を生成する。
pub fn diag_file_name(epoch_ms: i64, tz_offset_minutes: i32) -> String {
    let local_sec = epoch_ms.div_euclid(1_000) + i64::from(tz_offset_minutes) * 60;
    let days = local_sec.div_euclid(86_400);
    let secs_in_day = local_sec.rem_euclid(86_400);
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;
    let s = secs_in_day % 60;

    // Howard Hinnant's civil_from_days algorithm（外部クレート非依存）
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("yt-browser-diag-{yr:04}{mo:02}{d:02}-{h:02}{m:02}{s:02}.zip")
}

/// DB サイズ表示用のバイト数整形（`B` / `KB` / `MB`、Svelte 版 `fmtBytes` と同一規則）。
pub fn fmt_bytes(n: u64) -> String {
    const MIB: u64 = 1 << 20;
    const KIB: u64 = 1 << 10;
    if n >= MIB {
        format!("{:.1} MB", n as f64 / MIB as f64)
    } else if n >= KIB {
        format!("{:.1} KB", n as f64 / KIB as f64)
    } else {
        format!("{n} B")
    }
}

/// カテゴリ一覧で `index` と隣接位置 `index + delta`（`-1` / `1`）を入れ替える。
/// 範囲外や移動なしの場合は `false` を返す。
pub fn move_category_adjacent(categories: &mut [Category], index: usize, delta: isize) -> bool {
    if index >= categories.len() {
        return false;
    }
    let Some(to) = index.checked_add_signed(delta) else {
        return false;
    };
    if to >= categories.len() || to == index {
        return false;
    }
    categories.swap(index, to);
    true
}

/// カテゴリ並べ替え保存完了後の次アクション。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CategoryReorderNext {
    /// 完了（待機状態へ戻る）。
    Idle,
    /// 飛行中に追加の並べ替えがあったため最新順を追い送りする。
    ResendLatest,
    /// 保存失敗のため DB から `list_categories` を再取得してロールバックする。
    ReloadFromDb,
}

/// カテゴリ並べ替え保存の直列化・追い送り状態機械。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryReorderState {
    in_flight: bool,
    pending_again: bool,
    run_seq: u64,
}

impl CategoryReorderState {
    /// 保存要求を受け付ける。新規に飛行を開始すべきなら `Some(run_seq)` を返し、
    /// 既に飛行中なら追い送りフラグを立てて `None` を返す。
    pub fn request_persist(&mut self) -> Option<u64> {
        if self.in_flight {
            self.pending_again = true;
            None
        } else {
            self.in_flight = true;
            self.pending_again = false;
            self.run_seq = self.run_seq.wrapping_add(1);
            Some(self.run_seq)
        }
    }

    /// 並べ替え保存の成功完了を反映し、追い送りが必要かを返す。
    /// 古い世代（`seq != self.run_seq`）の応答は無視して `Idle` を返す。
    pub fn on_persist_ok(&mut self, seq: u64) -> CategoryReorderNext {
        if !self.in_flight || seq != self.run_seq {
            return CategoryReorderNext::Idle;
        }
        if self.pending_again {
            self.pending_again = false;
            CategoryReorderNext::ResendLatest
        } else {
            self.in_flight = false;
            CategoryReorderNext::Idle
        }
    }

    /// 並べ替え保存の失敗完了を反映し、DB 再取得によるロールバックを指示する。
    /// 古い世代（`seq != self.run_seq`）の応答は無視して `Idle` を返す。
    pub fn on_persist_err(&mut self, seq: u64) -> CategoryReorderNext {
        if !self.in_flight || seq != self.run_seq {
            return CategoryReorderNext::Idle;
        }
        self.in_flight = false;
        self.pending_again = false;
        CategoryReorderNext::ReloadFromDb
    }

    /// 外部全再同期（`data_import` 等）時に進行中の古い並べ替え世代を無効化する。
    pub fn invalidate(&mut self) {
        self.in_flight = false;
        self.pending_again = false;
        self.run_seq = self.run_seq.wrapping_add(1);
    }

    /// 現在保存飛行中か返す。
    pub fn is_busy(&self) -> bool {
        self.in_flight
    }
}

/// `/settings` 運用節（`ops`）の確認モーダル対象アクション。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpsConfirmAction {
    /// データインポート（選択済みファイルパスで DB を上書き）。
    DataImport { path: PathBuf },
    /// 孤児行削除（`db_cleanup_orphans`）。
    DbCleanupOrphans,
}

/// `/settings` 運用確認モーダルが現在アクティブ（`/settings` タブ表示中かつ確認待ちあり）か判定する。
pub fn is_ops_confirm_modal_active(on_settings_tab: bool, has_ops_confirm: bool) -> bool {
    on_settings_tab && has_ops_confirm
}

/// `/settings` の確認モーダル（未保存離脱確認または運用確認）がアクティブか統合判定する。
#[cfg(test)]
pub fn is_settings_modal_active(
    on_settings_tab: bool,
    has_pending_leave: bool,
    has_ops_confirm: bool,
) -> bool {
    on_settings_tab && (has_pending_leave || has_ops_confirm)
}

/// `/settings` の運用操作（`ops`）を開始できるか判定する（一括保存中・別運用操作中・ファイルダイアログ表示中は抑止）。
pub fn can_start_settings_ops(
    ops_busy: bool,
    ops_dialog_open: bool,
    settings_saving: bool,
) -> bool {
    !ops_busy && !ops_dialog_open && !settings_saving
}

/// `/settings` の運用確認モーダルをキャンセル閉鎖できるか判定する（運用操作実行中および一括保存中は抑止）。
pub fn can_cancel_settings_ops_confirm(ops_busy: bool, settings_saving: bool) -> bool {
    !ops_busy && !settings_saving
}

/// `settings_save` の逐次書込ループや完了反映を継続してよいか、インポート世代の一致で判定する。
pub fn should_continue_settings_save(
    captured_import_gen: GenerationToken,
    current_import_gen: RequestGeneration,
) -> bool {
    current_import_gen.is_current(captured_import_gen)
}

/// `filter_add` 応答反映時に実行すべき UI 更新範囲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterAddUiActions {
    /// 成功した追加行を `upsert_filter_sorted` で即時反映し一覧を再取得するか。
    pub upsert_and_reload: bool,
    /// 入力欄（`filter_pattern` / `filter_pattern_input`）をクリアするか。
    pub clear_input: bool,
    /// 成功または失敗トーストを表示するか。
    pub show_toast: bool,
}

/// `filter_add` 完了時の UI 更新範囲を判定する。
///
/// `data_import` は `filters` テーブルを変更しないため、追加成功時はインポート世代が
/// 変わっていても即時反映と一覧再取得を実行し、入力欄クリアとトースト通知のみ世代一致時
/// に限定する。
pub fn filter_add_ui_actions(
    succeeded: bool,
    captured_import_gen: GenerationToken,
    current_import_gen: RequestGeneration,
) -> FilterAddUiActions {
    let same_gen = should_continue_settings_save(captured_import_gen, current_import_gen);
    FilterAddUiActions {
        upsert_and_reload: succeeded,
        clear_input: succeeded && same_gen,
        show_toast: same_gen,
    }
}

/// `/settings` の入力欄無効化同期に使用する状態スナップショット。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsInputLockState {
    pub initialized: bool,
    pub loading: bool,
    pub saving: bool,
    pub discarding_secret_keys_empty: bool,
    pub ops_busy: bool,
    pub ops_dialog_open: bool,
}

/// `/settings` のフォーム入力欄と管理節（フィルタ／NG ユーザー）入力欄の無効化状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsInputsDisabled {
    /// 一括保存対象フォーム入力 14 個（`set_form_inputs_disabled`）を無効化するか。
    pub form_inputs_disabled: bool,
    /// `filter_pattern_input` / `nguser_pattern_input` の 2 入力欄を無効化するか。
    pub mgmt_inputs_disabled: bool,
}

/// `/settings` の状態からフォーム入力欄・管理節入力欄の無効化状態を算出する。
///
/// - 一括保存対象フォーム入力は未初期化・読込中・一括保存中・復号不能秘匿値の破棄中・
///   運用操作中・運用ダイアログ表示中のいずれかで無効化する（未初期化の既定値誤編集を防止）。
/// - フィルタ／NG ユーザー入力欄は `filters` テーブルが `settings` 一括読込対象外のため、
///   未初期化・読込中のみでは無効化せず、一括保存中・秘匿値破棄中・運用操作中・
///   運用ダイアログ表示中の排他状態（`can_start_settings_ops` および秘匿値破棄中）に
///   同期して無効化する（既存の `sync_form_inputs_for_ops` と `pages/settings_mgmt.rs` の
///   `mgmt_busy` 契約を維持）。
pub fn resolve_settings_inputs_disabled(state: SettingsInputLockState) -> SettingsInputsDisabled {
    let mgmt_inputs_disabled =
        !can_start_settings_ops(state.ops_busy, state.ops_dialog_open, state.saving)
            || !state.discarding_secret_keys_empty;
    let form_inputs_disabled = !state.initialized || state.loading || mgmt_inputs_disabled;
    SettingsInputsDisabled {
        form_inputs_disabled,
        mgmt_inputs_disabled,
    }
}

/// `filter_add` 成功時に新規行を `id` 昇順で即時反映する（削除飛行中の ID は挿入しない）。
pub fn upsert_filter_sorted(
    filters: &mut Vec<Filter>,
    added: Filter,
    removing_ids: &InFlightTracker<i64>,
) {
    if removing_ids.contains(&added.id) {
        return;
    }
    if let Some(existing) = filters.iter_mut().find(|f| f.id == added.id) {
        *existing = added;
    } else {
        filters.push(added);
        filters.sort_by_key(|f| f.id);
    }
}

/// `filter_list` 取得結果から現在削除飛行中の ID を除外して返す（連続削除中の一時復活を防止）。
pub fn apply_filter_list_excluding_removing(
    mut fetched: Vec<Filter>,
    removing_ids: &InFlightTracker<i64>,
) -> Vec<Filter> {
    fetched.retain(|f| !removing_ids.contains(&f.id));
    fetched
}

/// `blocked_channels` 取得結果から現在解除飛行中のチャンネル ID を除外して返す。
pub fn apply_blocked_list_excluding_unblocking(
    mut fetched: Vec<BlockedChannel>,
    unblocking_ids: &InFlightTracker<String>,
) -> Vec<BlockedChannel> {
    fetched.retain(|b| !unblocking_ids.contains(&b.channel_id));
    fetched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_filter(id: i64, target: &str, kind: &str, pattern: &str) -> Filter {
        Filter {
            id,
            target: target.to_string(),
            kind: kind.to_string(),
            pattern: pattern.to_string(),
            enabled: true,
            created_at: String::new(),
        }
    }

    fn mk_cat(id: i64, name: &str, sort_order: i64) -> Category {
        Category {
            id,
            name: name.to_string(),
            sort_order,
        }
    }

    /// SM-01: `ng_author_rows` が `chat_author` の `literal` / `regex` のみを ID 昇順で抽出し `highlight` や他対象を除外する。
    #[test]
    fn sm_01_ng_author_rows_filters_and_preserves_order() {
        let filters = vec![
            mk_filter(1, "chat_text", "literal", "spam"),
            mk_filter(2, "chat_author", "literal", "bad_user"),
            mk_filter(3, "chat_author", "highlight", "vip_user"),
            mk_filter(4, "video_title", "regex", "clickbait"),
            mk_filter(5, "chat_author", "regex", "^bot_[0-9]+$"),
            mk_filter(6, "chat_author", "unknown", "other"),
        ];
        let rows = ng_author_rows(&filters);
        let ids: Vec<i64> = rows.iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![2, 5]);
        assert_eq!(rows[0].pattern, "bad_user");
        assert_eq!(rows[1].pattern, "^bot_[0-9]+$");
    }

    /// SM-02: フィルタ対象・種別の定数と i18n ラベル解決（日英＋未知値フォールバック）を検証する。
    #[test]
    fn sm_02_filter_target_and_kind_labels() {
        assert_eq!(FILTER_TARGETS.len(), 6);
        assert_eq!(FILTER_KINDS.len(), 3);
        for &target in FILTER_TARGETS {
            assert!(filter_target_label_key(target).is_some());
            assert_ne!(filter_target_label(Language::Ja, target), target);
            assert_ne!(filter_target_label(Language::En, target), target);
        }
        for &kind in FILTER_KINDS {
            assert!(filter_kind_label_key(kind).is_some());
            assert_ne!(filter_kind_label(Language::Ja, kind), kind);
            assert_ne!(filter_kind_label(Language::En, kind), kind);
        }
        assert_eq!(
            filter_target_label(Language::Ja, "custom_target"),
            "custom_target"
        );
        assert_eq!(
            filter_kind_label(Language::En, "custom_kind"),
            "custom_kind"
        );
    }

    /// SM-03: `NoticeHistoryStore` の上限 200 件・古い順削除・新しい順表示・アクションラベル保持・クリアを検証する。
    #[test]
    fn sm_03_notice_history_store_ring_and_order() {
        let mut store = NoticeHistoryStore::default();
        assert!(store.is_empty());

        for i in 1..=(NOTICE_HISTORY_MAX as u64 + 5) {
            store.push(NoticeHistoryEntry {
                id: i,
                msg: format!("msg-{i}"),
                at_epoch_ms: i as i64 * 1_000,
                action_label: (i % 2 == 0).then(|| format!("act-{i}")),
            });
        }
        assert_eq!(store.len(), NOTICE_HISTORY_MAX);
        let desc = store.items_desc();
        assert_eq!(desc.len(), NOTICE_HISTORY_MAX);
        // 最新が先頭、最古の 1..=5 は押し出されている
        assert_eq!(desc[0].id, NOTICE_HISTORY_MAX as u64 + 5);
        assert_eq!(desc.last().unwrap().id, 6);
        assert_eq!(desc[1].action_label.as_deref(), Some("act-204"));
        assert_eq!(desc[0].action_label, None);

        store.clear();
        assert!(store.is_empty());
        assert!(store.items_desc().is_empty());
    }

    /// SM-04: `format_notice_at` と `diag_file_name` がローカル時差を反映して整形することを検証する。
    #[test]
    fn sm_04_notice_time_and_diag_filename_formatting() {
        // 2026-01-05 23:30:45 UTC = 1767655845000 ms
        // JST (+540 分) では 2026-01-06 08:30:45
        let epoch_ms = 1_767_655_845_000i64;
        assert_eq!(format_notice_at(epoch_ms, 0), "23:30:45");
        assert_eq!(format_notice_at(epoch_ms, 540), "08:30:45");
        assert_eq!(
            diag_file_name(epoch_ms, 0),
            "yt-browser-diag-20260105-233045.zip"
        );
        assert_eq!(
            diag_file_name(epoch_ms, 540),
            "yt-browser-diag-20260106-083045.zip"
        );
    }

    /// SM-05: `fmt_bytes` が B / KB / MB の境界を正しく整形する。
    #[test]
    fn sm_05_fmt_bytes_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024 + 512 * 1024), "3.5 MB");
    }

    /// SM-06: カテゴリ隣接移動・直列化・追い送り・失敗時 DB ロールバック契約を検証する。
    #[test]
    fn sm_06_category_reorder_serialization_and_rollback() {
        let mut cats = vec![mk_cat(10, "A", 0), mk_cat(20, "B", 1), mk_cat(30, "C", 2)];
        assert!(!move_category_adjacent(&mut cats, 0, -1));
        assert!(!move_category_adjacent(&mut cats, 2, 1));
        // 範囲外 index と負の delta / isize::MIN の組み合わせでもパニックしない
        assert!(!move_category_adjacent(&mut cats, 3, -1));
        assert!(!move_category_adjacent(&mut cats, 5, -4));
        assert!(!move_category_adjacent(&mut cats, 1, isize::MIN));
        assert!(!move_category_adjacent(&mut cats, 1, 0));
        assert!(move_category_adjacent(&mut cats, 0, 1));
        assert_eq!(
            cats.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![20, 10, 30]
        );

        let mut st = CategoryReorderState::default();
        assert!(!st.is_busy());
        let seq1 = st.request_persist().expect("first persist starts");
        assert!(st.is_busy());
        // 飛行中の追加操作は追い送り予約になり、新規起動しない
        assert_eq!(st.request_persist(), None);
        assert_eq!(st.on_persist_ok(seq1), CategoryReorderNext::ResendLatest);
        assert!(st.is_busy());
        // 追い送り完了で待機へ戻る
        assert_eq!(st.on_persist_ok(seq1), CategoryReorderNext::Idle);
        assert!(!st.is_busy());

        // 失敗時は飛行解除して DB 再取得（ロールバック）を指示する
        let seq2 = st.request_persist().expect("second persist starts");
        assert_eq!(st.request_persist(), None);
        assert_eq!(st.on_persist_err(seq2), CategoryReorderNext::ReloadFromDb);
        assert!(!st.is_busy());

        // invalidate 後の古い世代応答は無視される
        let seq3 = st.request_persist().expect("third persist starts");
        st.invalidate();
        assert!(!st.is_busy());
        assert_eq!(st.on_persist_ok(seq3), CategoryReorderNext::Idle);
        assert_eq!(st.on_persist_err(seq3), CategoryReorderNext::Idle);
    }

    /// SM-07: `/settings` 統合モーダル有効判定が未保存離脱・`ops` 確認の双方で `on_settings_tab` を必須とすることを検証する。
    #[test]
    fn sm_07_settings_modal_active_requires_settings_tab() {
        assert!(is_ops_confirm_modal_active(true, true));
        assert!(!is_ops_confirm_modal_active(false, true));
        assert!(!is_ops_confirm_modal_active(true, false));

        assert!(is_settings_modal_active(true, true, false));
        assert!(is_settings_modal_active(true, false, true));
        assert!(is_settings_modal_active(true, true, true));
        assert!(!is_settings_modal_active(true, false, false));
        assert!(!is_settings_modal_active(false, true, false));
        assert!(!is_settings_modal_active(false, false, true));
    }

    /// SM-08: `/settings` 一括保存と運用操作の相互排他およびインポート世代照合による保存中断判定を検証する。
    #[test]
    fn sm_08_ops_and_settings_save_mutual_exclusion_and_import_gen() {
        assert!(can_start_settings_ops(false, false, false));
        assert!(!can_start_settings_ops(true, false, false));
        assert!(!can_start_settings_ops(false, true, false));
        assert!(!can_start_settings_ops(false, false, true));

        let mut import_gen = RequestGeneration::new();
        let g0 = import_gen.current();
        assert!(should_continue_settings_save(g0, import_gen));
        let g1 = import_gen.issue();
        assert!(should_continue_settings_save(g1, import_gen));
        import_gen.invalidate();
        assert!(!should_continue_settings_save(g1, import_gen));
    }

    /// SM-09: `filters` / `blocked` の追加・削除・再取得並走時の昇順即時挿入と削除飛行中除外を検証する。
    #[test]
    fn sm_09_filter_and_blocked_concurrent_reconciliation() {
        let mut filters = vec![
            mk_filter(1, "chat_text", "literal", "a"),
            mk_filter(5, "chat_author", "literal", "u5"),
        ];
        let mut removing: InFlightTracker<i64> = InFlightTracker::new();
        let _rm3 = removing.try_acquire(3).expect("acquire 3");

        // 削除飛行中の ID=3 は挿入されず、ID=2 は昇順位置へ即時挿入される
        upsert_filter_sorted(
            &mut filters,
            mk_filter(3, "chat_text", "literal", "rm"),
            &removing,
        );
        upsert_filter_sorted(
            &mut filters,
            mk_filter(2, "chat_author", "literal", "u2"),
            &removing,
        );
        assert_eq!(
            filters.iter().map(|f| f.id).collect::<Vec<_>>(),
            vec![1, 2, 5]
        );

        // 先行読取結果に削除飛行中 ID=3 や ID=5 が含まれていても除外される
        let _rm5 = removing.try_acquire(5).expect("acquire 5");
        let reconciled = apply_filter_list_excluding_removing(
            vec![
                mk_filter(1, "chat_text", "literal", "a"),
                mk_filter(2, "chat_author", "literal", "u2"),
                mk_filter(3, "chat_text", "literal", "rm"),
                mk_filter(5, "chat_author", "literal", "u5"),
            ],
            &removing,
        );
        assert_eq!(
            reconciled.iter().map(|f| f.id).collect::<Vec<_>>(),
            vec![1, 2]
        );

        // ブロック解除飛行中のチャンネルも再取得結果から除外される
        let mut unblocking: InFlightTracker<String> = InFlightTracker::new();
        let _ub = unblocking
            .try_acquire("UC_RM".to_string())
            .expect("acquire UC_RM");
        let blocked = apply_blocked_list_excluding_unblocking(
            vec![
                BlockedChannel {
                    channel_id: "UC_KEEP".to_string(),
                    title: "Keep".to_string(),
                    created_at: String::new(),
                },
                BlockedChannel {
                    channel_id: "UC_RM".to_string(),
                    title: "Remove".to_string(),
                    created_at: String::new(),
                },
            ],
            &unblocking,
        );
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].channel_id, "UC_KEEP");
    }

    /// SM-10: 運用確認モーダルは `ops_busy` および `saving` の双方でキャンセル抑止される。
    #[test]
    fn sm_10_ops_confirm_cancel_guards_both_ops_busy_and_saving() {
        assert!(can_cancel_settings_ops_confirm(false, false));
        assert!(!can_cancel_settings_ops_confirm(true, false));
        assert!(!can_cancel_settings_ops_confirm(false, true));
        assert!(!can_cancel_settings_ops_confirm(true, true));
    }

    /// GU-06: 管理操作の実行可否ガード（`ops_busy` / `ops_dialog_open` / `settings_saving`）と
    /// フィルタ追加時のインポート世代照合契約を検証する。
    #[test]
    fn sm_10_mgmt_ops_guard_and_filter_import_gen() {
        assert!(can_start_settings_ops(false, false, false));
        assert!(!can_start_settings_ops(true, false, false));
        assert!(!can_start_settings_ops(false, true, false));
        assert!(!can_start_settings_ops(false, false, true));
        assert!(!can_start_settings_ops(true, true, true));

        let mut import_gen = RequestGeneration::new();
        let captured = import_gen.current();
        assert!(should_continue_settings_save(captured, import_gen));

        // インポート開始・完了による世代無効化後は入力欄クリア・トースト抑止の判定に用いる
        import_gen.invalidate();
        assert!(!should_continue_settings_save(captured, import_gen));

        // 無効化後の新規操作は新しい世代で継続可能
        let next = import_gen.current();
        assert!(should_continue_settings_save(next, import_gen));
    }

    /// SM-11: `filter_add` 完了前にインポート開始（世代更新）および失敗が起きても、
    /// 成功行の即時反映（削除飛行中除外）と再取得は実行し、入力欄クリアとトーストは抑止する。
    #[test]
    fn sm_11_filter_add_ui_actions_on_import_gen_mismatch() {
        let mut import_gen = RequestGeneration::new();
        let captured_before_import = import_gen.current();

        // 世代一致時の成功・失敗
        assert_eq!(
            filter_add_ui_actions(true, captured_before_import, import_gen),
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: true,
                show_toast: true,
            }
        );
        assert_eq!(
            filter_add_ui_actions(false, captured_before_import, import_gen),
            FilterAddUiActions {
                upsert_and_reload: false,
                clear_input: false,
                show_toast: true,
            }
        );

        // インポート開始による世代無効化（その後の失敗時も世代は戻らない）
        import_gen.invalidate();

        let actions_on_stale_success =
            filter_add_ui_actions(true, captured_before_import, import_gen);
        assert_eq!(
            actions_on_stale_success,
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: false,
                show_toast: false,
            }
        );

        // 世代不一致時の成功でも削除飛行中除外を守りつつ一覧へ昇順反映される
        let mut filters = vec![
            mk_filter(1, "chat_text", "literal", "first"),
            mk_filter(5, "chat_text", "literal", "last"),
        ];
        let mut removing: InFlightTracker<i64> = InFlightTracker::new();
        let _rm3 = removing.try_acquire(3).expect("acquire 3");
        let mut reloaded = false;
        let mut cleared = false;
        let mut toasted = false;

        if actions_on_stale_success.clear_input {
            cleared = true;
        }
        if actions_on_stale_success.upsert_and_reload {
            upsert_filter_sorted(
                &mut filters,
                mk_filter(2, "chat_text", "literal", "spam"),
                &removing,
            );
            upsert_filter_sorted(
                &mut filters,
                mk_filter(3, "chat_text", "literal", "removing"),
                &removing,
            );
            reloaded = true;
        }
        if actions_on_stale_success.show_toast {
            toasted = true;
        }

        assert_eq!(
            filters
                .iter()
                .map(|f| (f.id, f.pattern.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "first"), (2, "spam"), (5, "last")]
        );
        assert!(reloaded);
        assert!(!cleared);
        assert!(!toasted);

        // 世代不一致時の失敗は反映・クリア・トーストのいずれも抑止
        assert_eq!(
            filter_add_ui_actions(false, captured_before_import, import_gen),
            FilterAddUiActions {
                upsert_and_reload: false,
                clear_input: false,
                show_toast: false,
            }
        );

        // 世代更新後の新規追加は通常通り全 UI 更新を実行
        let next_gen = import_gen.current();
        assert_eq!(
            filter_add_ui_actions(true, next_gen, import_gen),
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: true,
                show_toast: true,
            }
        );
    }

    /// SM-12: `settings_add_nguser` と対称に `filter_add_ui_actions` を適用した際、
    /// `import_gen` 世代不一致時の成功では `clear_input` / `show_toast` を抑止しつつ
    /// `filters` テーブルへコミット済みの `chat_author` 行は削除飛行中除外を守って反映し、
    /// 失敗時は全 UI 更新を抑止することを検証する。
    #[test]
    fn sm_12_nguser_add_ui_actions_on_import_gen_mismatch() {
        let mut import_gen = RequestGeneration::new();
        let captured_before_import = import_gen.current();

        // 世代一致時の成功・失敗
        assert_eq!(
            filter_add_ui_actions(true, captured_before_import, import_gen),
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: true,
                show_toast: true,
            }
        );
        assert_eq!(
            filter_add_ui_actions(false, captured_before_import, import_gen),
            FilterAddUiActions {
                upsert_and_reload: false,
                clear_input: false,
                show_toast: true,
            }
        );

        // インポート開始による世代無効化
        import_gen.invalidate();

        let actions_on_stale_success =
            filter_add_ui_actions(true, captured_before_import, import_gen);
        assert_eq!(
            actions_on_stale_success,
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: false,
                show_toast: false,
            }
        );

        let mut nguser_pattern = "bad_author".to_string();
        let mut filters = vec![
            mk_filter(1, "chat_author", "literal", "existing_user"),
            mk_filter(5, "chat_text", "literal", "unrelated_text"),
        ];
        let mut removing: InFlightTracker<i64> = InFlightTracker::new();
        let _rm3 = removing.try_acquire(3).expect("acquire 3");
        let mut reloaded = false;
        let mut toasted = false;

        if actions_on_stale_success.clear_input {
            nguser_pattern.clear();
        }
        if actions_on_stale_success.upsert_and_reload {
            upsert_filter_sorted(
                &mut filters,
                mk_filter(2, "chat_author", "literal", "bad_author"),
                &removing,
            );
            upsert_filter_sorted(
                &mut filters,
                mk_filter(3, "chat_author", "literal", "removing_user"),
                &removing,
            );
            reloaded = true;
        }
        if actions_on_stale_success.show_toast {
            toasted = true;
        }

        // 入力欄クリアとトーストは抑止され、削除飛行中 ID=3 を除いた NG ユーザー行のみ反映される
        assert_eq!(nguser_pattern, "bad_author");
        assert!(reloaded);
        assert!(!toasted);
        assert_eq!(
            ng_author_rows(&filters)
                .iter()
                .map(|f| (f.id, f.pattern.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "existing_user"), (2, "bad_author")]
        );

        // 世代不一致時の失敗は入力欄クリア・一覧反映・再取得・トーストのすべてを抑止
        let actions_on_stale_err = filter_add_ui_actions(false, captured_before_import, import_gen);
        assert_eq!(
            actions_on_stale_err,
            FilterAddUiActions {
                upsert_and_reload: false,
                clear_input: false,
                show_toast: false,
            }
        );

        // 世代更新後の新規追加は通常通り全 UI 更新を実行
        let next_gen = import_gen.current();
        assert_eq!(
            filter_add_ui_actions(true, next_gen, import_gen),
            FilterAddUiActions {
                upsert_and_reload: true,
                clear_input: true,
                show_toast: true,
            }
        );
    }

    /// SM-13: 読込・未初期化・一括保存・秘匿値破棄・運用操作・運用ダイアログ表示の各状態における
    /// `form_inputs_disabled` と `mgmt_inputs_disabled` の同期マトリクスを検証する。
    #[test]
    fn sm_13_resolve_settings_inputs_disabled_matrix() {
        let base = SettingsInputLockState {
            initialized: true,
            loading: false,
            saving: false,
            discarding_secret_keys_empty: true,
            ops_busy: false,
            ops_dialog_open: false,
        };

        let cases = [
            ("idle", base, false, false),
            (
                "uninitialized",
                SettingsInputLockState {
                    initialized: false,
                    ..base
                },
                true,
                false,
            ),
            (
                "initial_loading",
                SettingsInputLockState {
                    initialized: false,
                    loading: true,
                    ..base
                },
                true,
                false,
            ),
            (
                "reloading",
                SettingsInputLockState {
                    loading: true,
                    ..base
                },
                true,
                false,
            ),
            (
                "bulk_saving",
                SettingsInputLockState {
                    saving: true,
                    ..base
                },
                true,
                true,
            ),
            (
                "discarding_secret_only",
                SettingsInputLockState {
                    discarding_secret_keys_empty: false,
                    ..base
                },
                true,
                true,
            ),
            (
                "discarding_secret_with_saving",
                SettingsInputLockState {
                    saving: true,
                    discarding_secret_keys_empty: false,
                    ..base
                },
                true,
                true,
            ),
            (
                "ops_busy",
                SettingsInputLockState {
                    ops_busy: true,
                    ..base
                },
                true,
                true,
            ),
            (
                "ops_dialog_open",
                SettingsInputLockState {
                    ops_dialog_open: true,
                    ..base
                },
                true,
                true,
            ),
            (
                "uninitialized_while_saving",
                SettingsInputLockState {
                    initialized: false,
                    saving: true,
                    ..base
                },
                true,
                true,
            ),
            (
                "uninitialized_while_discarding_secret",
                SettingsInputLockState {
                    initialized: false,
                    discarding_secret_keys_empty: false,
                    ..base
                },
                true,
                true,
            ),
            (
                "loading_while_discarding_secret",
                SettingsInputLockState {
                    loading: true,
                    discarding_secret_keys_empty: false,
                    ..base
                },
                true,
                true,
            ),
            (
                "ops_busy_remains_after_save",
                SettingsInputLockState {
                    saving: false,
                    ops_busy: true,
                    ..base
                },
                true,
                true,
            ),
        ];

        for (label, state, expected_form, expected_mgmt) in cases {
            assert_eq!(
                resolve_settings_inputs_disabled(state),
                SettingsInputsDisabled {
                    form_inputs_disabled: expected_form,
                    mgmt_inputs_disabled: expected_mgmt,
                },
                "case={label}"
            );
        }
    }
}
