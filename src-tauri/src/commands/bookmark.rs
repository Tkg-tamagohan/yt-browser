//! 動画内ブックマークのコマンド（FR-49、仕様決定 BZ、設計書 §3.1）。
//! 実処理は `ytb_core::workflow::bookmark` へ委譲する。

use tauri::State;

use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::model::VideoBookmark;
use ytb_core::workflow;

/// `bookmark_add`（FR-49）。mpv の再生位置を整数秒へ切り捨てて保存する。
#[tauri::command]
pub async fn bookmark_add(
    video_id: String,
    position_sec: f64,
    db: State<'_, Db>,
) -> Result<Option<VideoBookmark>, UiError> {
    workflow::bookmark::bookmark_add(&video_id, position_sec, db.inner())
        .await
        .map_err(UiError::from)
}

/// `bookmark_list`。表示用タイトルは `videos` 台帳 → `watch_history` の順で解決する。
#[tauri::command]
pub async fn bookmark_list(db: State<'_, Db>) -> Result<Vec<VideoBookmark>, UiError> {
    workflow::bookmark::bookmark_list(db.inner())
        .await
        .map_err(UiError::from)
}

/// `bookmark_remove`。未登録の行 ID でも正常終了とする（冪等）。
#[tauri::command]
pub async fn bookmark_remove(id: i64, db: State<'_, Db>) -> Result<(), UiError> {
    workflow::bookmark::bookmark_remove(id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `bookmark_set_label`。空・空白のみのラベルは位置表記へ戻す。
#[tauri::command]
pub async fn bookmark_set_label(
    id: i64,
    label: String,
    db: State<'_, Db>,
) -> Result<VideoBookmark, UiError> {
    workflow::bookmark::bookmark_set_label(id, &label, db.inner())
        .await
        .map_err(UiError::from)
}
