//! 動画内ブックマークの共通ワークフロー（FR-49、仕様決定 BZ）。

use crate::db::{Db, DbError};
use crate::model::VideoBookmark;

use super::{parse_video_id, run_db, WorkflowError};

/// ラベルの文字数上限（livewait の MAX_WAIT_TEXT_LEN と同じ扱い）。
pub const MAX_LABEL_LEN: usize = 1024;

/// 位置表記（`"h:mm:ss"` / `"m:ss"`）。既定ラベルと空ラベルの復帰値に使う。
/// `fmtDuration`（`src/lib/format.ts`）と同じ表記規則。負値は 0 に揃える。
pub fn fmt_position_label(sec: i64) -> String {
    let s = sec.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let r = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{r:02}")
    } else {
        format!("{m}:{r:02}")
    }
}

/// `bookmark_add`（FR-49）。mpv の再生位置を整数秒へ切り捨てて保存する。
/// 同一動画の同一位置の重複は `Ok(None)` を返して抑止する。
pub async fn bookmark_add(
    video_id: &str,
    position_sec: f64,
    db: &Db,
) -> Result<Option<VideoBookmark>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    if crate::model::MediaId::parse(&id).is_some_and(|m| m.is_live_id()) {
        return Err(WorkflowError::invalid_input(
            "ライブ配信はブックマークできません",
        ));
    }
    // NaN は max(0.0) が 0.0 を返して吸収する。負値も 0 に揃える
    let pos = if position_sec.is_finite() {
        position_sec.max(0.0).floor() as i64
    } else {
        0
    };
    let label = fmt_position_label(pos);
    run_db(db, move |db| Ok(db.bookmark_insert(&id, pos, &label)?)).await
}

/// `bookmark_list`。表示用タイトルは `videos` 台帳 → `watch_history` の順で解決する。
pub async fn bookmark_list(db: &Db) -> Result<Vec<VideoBookmark>, WorkflowError> {
    run_db(db, |db| Ok(db.bookmark_list()?)).await
}

/// `bookmark_remove`。未登録の行 ID でも正常終了とする（冪等）。
pub async fn bookmark_remove(id: i64, db: &Db) -> Result<(), WorkflowError> {
    run_db(db, move |db| {
        db.bookmark_remove(id)?;
        Ok(())
    })
    .await
}

/// `bookmark_set_label`。空・空白のみのラベルは位置表記へ戻す。
/// 対象が存在しなければ `DbError::NotFound`。
pub async fn bookmark_set_label(
    id: i64,
    label: &str,
    db: &Db,
) -> Result<VideoBookmark, WorkflowError> {
    if label.chars().count() > MAX_LABEL_LEN {
        return Err(WorkflowError::invalid_input("ラベルが長すぎます"));
    }
    let label = label.trim().to_string();
    run_db(db, move |db| {
        let cur = db.bookmark_get(id)?.ok_or(DbError::NotFound)?;
        let resolved = if label.is_empty() {
            fmt_position_label(cur.position_sec)
        } else {
            label
        };
        db.bookmark_update_label(id, &resolved)?;
        db.bookmark_get(id)?.ok_or_else(|| DbError::NotFound.into())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WFB-01: 既定ラベルの位置表記。`m:ss` 未満 1 時間、`h:mm:ss` それ以上。負値は 0:00。
    #[test]
    fn wfb_01_fmt_position_label_formats() {
        assert_eq!(fmt_position_label(0), "0:00");
        assert_eq!(fmt_position_label(5), "0:05");
        assert_eq!(fmt_position_label(59), "0:59");
        assert_eq!(fmt_position_label(60), "1:00");
        assert_eq!(fmt_position_label(754), "12:34");
        assert_eq!(fmt_position_label(3599), "59:59");
        assert_eq!(fmt_position_label(3600), "1:00:00");
        assert_eq!(fmt_position_label(3661), "1:01:01");
        assert_eq!(fmt_position_label(-3), "0:00");
    }

    /// WFB-02: `bookmark_add` の小数切捨て・重複抑止、`bookmark_set_label` の空白復帰、`bookmark_remove` 冪等性。
    #[tokio::test]
    async fn wfb_02_bookmark_crud_and_empty_label_revert() {
        let db = Db::connect_in_memory().unwrap();
        let saved = bookmark_add("jNQXAC9IVRw", 125.9, &db)
            .await
            .unwrap()
            .expect("inserted");
        assert_eq!(saved.position_sec, 125);
        assert_eq!(saved.label, "2:05");

        // 同一動画・同一秒の重複は None
        let dup = bookmark_add("jNQXAC9IVRw", 125.1, &db).await.unwrap();
        assert!(dup.is_none());

        // ラベル更新と空白時位置表記復帰
        let updated = bookmark_set_label(saved.id, " 見どころ ", &db)
            .await
            .unwrap();
        assert_eq!(updated.label, "見どころ");

        let reverted = bookmark_set_label(saved.id, "   ", &db).await.unwrap();
        assert_eq!(reverted.label, "2:05");

        // 削除と冪等性
        bookmark_remove(saved.id, &db).await.unwrap();
        bookmark_remove(saved.id, &db).await.unwrap();
        assert!(bookmark_list(&db).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn twitch_live_bookmark_rejected_and_vod_clip_allowed() {
        let db = Db::connect_in_memory().unwrap();
        assert!(bookmark_add("tw:live:shroud", 10.0, &db).await.is_err());
        assert!(bookmark_add("https://www.twitch.tv/shroud", 10.0, &db)
            .await
            .is_err());
        let vod = bookmark_add("tw:vod:123456789", 65.8, &db)
            .await
            .unwrap()
            .expect("vod bookmark inserted");
        assert_eq!(vod.position_sec, 65);
        let clip = bookmark_add("tw:clip:FunSlug-1", 12.2, &db)
            .await
            .unwrap()
            .expect("clip bookmark inserted");
        assert_eq!(clip.position_sec, 12);
    }
}
