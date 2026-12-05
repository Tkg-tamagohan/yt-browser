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
}
