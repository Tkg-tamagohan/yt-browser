//! 動画内ブックマーク（FR-49、仕様決定 BZ）の純粋ロジック。
//!
//! 位置表記・空ラベル復帰・一覧並び順・タイトルフォールバックを提供する。

use std::cmp::Ordering;

use ytb_core::model::VideoBookmark;
use ytb_core::workflow::bookmark::fmt_position_label;

/// 位置表記（`"h:mm:ss"` / `"m:ss"`）。0 以下・非有限は `"0:00"`。
pub fn fmt_bookmark_sec(sec: f64) -> String {
    if !sec.is_finite() || sec <= 0.0 {
        return "0:00".to_string();
    }
    fmt_position_label(sec.floor() as i64)
}

/// 整数秒からの位置表記（DB 保存済みの `position_sec` 用）。
pub fn fmt_bookmark_sec_i64(sec: i64) -> String {
    fmt_position_label(sec)
}

/// ラベル入力の整形。前後の空白を除き、空・空白のみは位置表記へ戻す。
pub fn normalize_bookmark_label(input: &str, position_sec: i64) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        fmt_position_label(position_sec)
    } else {
        trimmed.to_string()
    }
}

/// ブックマーク一覧の表示順。保存の新しい順（`created_at` 降順、同時刻は `id` 降順）。
pub fn bookmark_compare(a: &VideoBookmark, b: &VideoBookmark) -> Ordering {
    b.created_at
        .cmp(&a.created_at)
        .then_with(|| b.id.cmp(&a.id))
}

/// 一覧のタイトル表示。解決できていなければ動画 ID にフォールバックする。
pub fn bookmark_title(b: &VideoBookmark) -> &str {
    match b.title.as_deref() {
        Some(title) if !title.is_empty() => title,
        _ => b.video_id.as_str(),
    }
}

/// 共有ブックマークラベル編集欄（`bookmark_label_input`）の編集状態と世代管理。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BookmarkEditState {
    pub editing_id: Option<i64>,
    pub edit_gen: u64,
    pub saving: bool,
}

impl BookmarkEditState {
    /// 編集を開始する。保存進行中は他行編集開始を抑止して `false` を返す。
    pub fn begin_edit(&mut self, id: i64) -> bool {
        if self.saving {
            return false;
        }
        self.editing_id = Some(id);
        self.edit_gen = self.edit_gen.wrapping_add(1);
        true
    }

    /// 編集状態を解除する（キャンセル・対象削除・対象消滅・パネル閉鎖・タブ切替共通）。
    ///
    /// 世代カウンタを必ず加算し、進行中保存の遅延完了を失効させる。
    pub fn cancel_edit(&mut self) {
        self.editing_id = None;
        self.saving = false;
        self.edit_gen = self.edit_gen.wrapping_add(1);
    }

    /// 非同期保存開始時に `(対象 ID, 捕捉世代)` を返し `saving = true` にする。
    pub fn begin_save(&mut self) -> Option<(i64, u64)> {
        if self.saving {
            return None;
        }
        let id = self.editing_id?;
        self.saving = true;
        Some((id, self.edit_gen))
    }

    /// 非同期保存完了を反映する。
    ///
    /// 対象 ID と編集世代の双方一致時のみ `saving` を解除し、成功時は編集終了と世代加算を行って
    /// `true`（共有 `TextInput` クリア要）を返す。不一致時は状態を変更せず `false` を返す。
    pub fn finish_save(&mut self, id: i64, captured_gen: u64, succeeded: bool) -> bool {
        if self.editing_id != Some(id) || self.edit_gen != captured_gen {
            return false;
        }
        self.saving = false;
        if succeeded {
            self.editing_id = None;
            self.edit_gen = self.edit_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// 一覧再取得後に編集中ブックマークが消滅していれば編集解除すべきと判定する。
    pub fn should_cancel_for_list(&self, remaining_ids: impl IntoIterator<Item = i64>) -> bool {
        let Some(editing_id) = self.editing_id else {
            return false;
        };
        !remaining_ids.into_iter().any(|id| id == editing_id)
    }

    /// 指定 ID のブックマーク削除時に編集中対象と一致すれば編集解除すべきと判定する。
    pub const fn should_cancel_for_removed(&self, removed_id: i64) -> bool {
        matches!(self.editing_id, Some(editing_id) if editing_id == removed_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: i64, video_id: &str, created_at: &str, title: Option<&str>) -> VideoBookmark {
        VideoBookmark {
            id,
            video_id: video_id.into(),
            position_sec: 75,
            label: "1:15".into(),
            created_at: created_at.into(),
            title: title.map(Into::into),
        }
    }

    /// BM-01: 位置表記（小数切捨て・境界値・負値/非有限）。
    #[test]
    fn bm_01_fmt_bookmark_sec() {
        assert_eq!(fmt_bookmark_sec(0.0), "0:00");
        assert_eq!(fmt_bookmark_sec(-10.0), "0:00");
        assert_eq!(fmt_bookmark_sec(f64::NAN), "0:00");
        assert_eq!(fmt_bookmark_sec(f64::INFINITY), "0:00");
        assert_eq!(fmt_bookmark_sec(65.9), "1:05");
        assert_eq!(fmt_bookmark_sec(3661.4), "1:01:01");
        assert_eq!(fmt_bookmark_sec_i64(754), "12:34");
    }

    /// BM-02: ラベル整形（トリム・空白時位置復帰）。
    #[test]
    fn bm_02_normalize_bookmark_label() {
        assert_eq!(normalize_bookmark_label("  見どころ  ", 90), "見どころ");
        assert_eq!(normalize_bookmark_label("", 90), "1:30");
        assert_eq!(normalize_bookmark_label("   \t ", 3605), "1:00:05");
    }

    /// BM-03: 降順比較とタイトルフォールバック。
    #[test]
    fn bm_03_compare_and_title_fallback() {
        let a = sample(1, "vidA0000001", "2026-12-01 10:00:00", Some("Title A"));
        let b = sample(2, "vidB0000002", "2026-12-01 10:00:00", None);
        let c = sample(3, "vidC0000003", "2026-12-02 09:00:00", Some(""));

        let mut list = [a.clone(), b.clone(), c.clone()];
        list.sort_by(bookmark_compare);
        assert_eq!(list.iter().map(|x| x.id).collect::<Vec<_>>(), vec![3, 2, 1]);

        assert_eq!(bookmark_title(&a), "Title A");
        assert_eq!(bookmark_title(&b), "vidB0000002");
        assert_eq!(bookmark_title(&c), "vidC0000003");
    }

    /// BM-04: 保存進行中は他行の編集開始を抑止し、対象 ID と世代を維持する。
    #[test]
    fn bm_04_begin_edit_blocked_while_saving() {
        let mut st = BookmarkEditState::default();
        assert!(st.begin_edit(10));
        let gen1 = st.edit_gen;
        assert_eq!(st.begin_save(), Some((10, gen1)));
        assert!(st.saving);

        // 保存中は二重保存も他行編集も抑止される
        assert_eq!(st.begin_save(), None);
        assert!(!st.begin_edit(20));
        assert_eq!(st.editing_id, Some(10));
        assert_eq!(st.edit_gen, gen1);
        assert!(st.saving);
    }

    /// BM-05: キャンセル・対象消滅・パネル閉鎖による解除は世代を加算し、遅延旧完了が新セッションの saving を壊さない。
    #[test]
    fn bm_05_cancel_edit_increments_gen_and_blocks_stale_save_completion() {
        let mut st = BookmarkEditState::default();
        assert!(st.begin_edit(10));
        let (id1, gen1) = st.begin_save().unwrap();

        // 保存飛行中にパネル閉鎖・対象消滅等で解除される
        st.cancel_edit();
        assert_eq!(st.editing_id, None);
        assert!(!st.saving);
        assert_ne!(st.edit_gen, gen1);

        // 別行を編集して保存開始する
        assert!(st.begin_edit(20));
        let (id2, gen2) = st.begin_save().unwrap();
        assert_ne!(gen2, gen1);

        // 旧セッション（id1, gen1）の完了が遅れて届いても、現行セッションの saving・editing_id を破壊しない
        assert!(!st.finish_save(id1, gen1, true));
        assert_eq!(st.editing_id, Some(id2));
        assert_eq!(st.edit_gen, gen2);
        assert!(st.saving);

        // 現行セッションの成功完了では saving 解除・編集終了・入力クリア要求（true）となる
        assert!(st.finish_save(id2, gen2, true));
        assert_eq!(st.editing_id, None);
        assert!(!st.saving);
        assert_ne!(st.edit_gen, gen2);
    }

    /// BM-06: 保存失敗時は双方一致時のみ saving を解除し、編集対象を維持してリトライ可能にする。
    #[test]
    fn bm_06_finish_save_failure_preserves_editing_target() {
        let mut st = BookmarkEditState::default();
        assert!(st.begin_edit(30));
        let (id, g) = st.begin_save().unwrap();

        // ID 不一致・世代不一致は無視
        assert!(!st.finish_save(99, g, false));
        assert!(!st.finish_save(id, g.wrapping_add(1), false));
        assert!(st.saving);

        // 一致時は saving のみ解除し、editing_id は残して入力クリアしない（false）
        assert!(!st.finish_save(id, g, false));
        assert_eq!(st.editing_id, Some(30));
        assert!(!st.saving);
        assert_eq!(st.edit_gen, g);
    }

    /// BM-07: 未編集状態では begin_save が None を返す。
    #[test]
    fn bm_07_begin_save_requires_active_edit() {
        let mut st = BookmarkEditState::default();
        assert_eq!(st.begin_save(), None);
    }

    /// BM-08: `should_cancel_for_list` / `should_cancel_for_removed` の全 5 分岐
    /// （既存 `BM-05`..`BM-07` と重複しないため `BM-08` を採番）。
    #[test]
    fn bm_08_should_cancel_for_list_and_removed() {
        let mut st = BookmarkEditState::default();

        // 1) 未編集時は一覧が空でも解除不要
        assert!(!st.should_cancel_for_list(std::iter::empty()));
        assert!(!st.should_cancel_for_list([10, 20]));

        // 4) 未編集時の削除通知は解除不要
        assert!(!st.should_cancel_for_removed(10));

        // 編集開始後は対象 ID 基準で判定する
        assert!(st.begin_edit(20));

        // 2) 一覧に残存していれば維持
        assert!(!st.should_cancel_for_list([10, 20, 30]));

        // 3) 一覧から消滅（空一覧含む）していれば解除
        assert!(st.should_cancel_for_list([10, 30]));
        assert!(st.should_cancel_for_list(std::iter::empty()));

        // 4) 他 ID の削除なら維持
        assert!(!st.should_cancel_for_removed(10));

        // 5) 編集中 ID の削除なら解除
        assert!(st.should_cancel_for_removed(20));
    }
}
