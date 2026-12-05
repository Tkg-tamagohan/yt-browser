//! キューの永続化・プレイリスト保存と拡張からのメタ補完
//! （FR-29・FR-30・FR-47・FR-48、仕様決定 AX・AY・BX・BY）。
//! 実処理は `ytb_core::workflow::queue` へ委譲する。

use std::sync::Arc;

use crate::adapters::TauriEventSink;
use crate::error::UiError;
use tauri::{AppHandle, State};
use ytb_core::db::Db;
use ytb_core::model::{Playlist, PlaylistQueueState, QueueItem, QueueSnapshot, VideoRef};
use ytb_core::workflow;

/// `queue_save`（FR-30、仕様決定 AY）。一時キューの項目列と現在位置を全置換で保存する。
#[tauri::command]
pub async fn queue_save(
    items: Vec<QueueItem>,
    current_index: i64,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    workflow::queue::queue_save(items, current_index, db.inner())
        .await
        .map_err(UiError::from)
}

/// `queue_load`（FR-30、仕様決定 AY）。起動時の一時キュー復元用。
#[tauri::command]
pub async fn queue_load(db: State<'_, Db>) -> Result<QueueSnapshot, UiError> {
    workflow::queue::queue_load(db.inner())
        .await
        .map_err(UiError::from)
}

/// `queue_save_as_playlist`（FR-47、仕様決定 BX）。選択中キューの項目を
/// 順序どおり新規プレイリストへ複製する。
#[tauri::command]
pub async fn queue_save_as_playlist(
    name: String,
    items: Vec<VideoRef>,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
    app: AppHandle,
) -> Result<Playlist, UiError> {
    let sink = TauriEventSink::new(app);
    workflow::queue::queue_save_as_playlist(&name, items, db.inner(), meta_resolver.inner(), &sink)
        .await
        .map_err(UiError::from)
}

/// `queue_playlist_save`（FR-48、仕様決定 BY）。プレイリストキューの現在位置を保存する。
#[tauri::command]
pub async fn queue_playlist_save(
    playlist_id: i64,
    current_index: i64,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    workflow::queue::queue_playlist_save(playlist_id, current_index, db.inner())
        .await
        .map_err(UiError::from)
}

/// `queue_playlist_clear`（FR-48）。保存済みのプレイリストキュー行を消す。
#[tauri::command]
pub async fn queue_playlist_clear(playlist_id: i64, db: State<'_, Db>) -> Result<(), UiError> {
    workflow::queue::queue_playlist_clear(playlist_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `queue_playlist_load`（FR-48）。起動時のプレイリストキュー復元用。
#[tauri::command]
pub async fn queue_playlist_load(db: State<'_, Db>) -> Result<Vec<PlaylistQueueState>, UiError> {
    workflow::queue::queue_playlist_load(db.inner())
        .await
        .map_err(UiError::from)
}

/// `video_meta_lookup`（FR-29、仕様決定 AX）。`videos` 台帳 → `watch_history` の順で補完する。
#[tauri::command]
pub async fn video_meta_lookup(
    video_id: String,
    db: State<'_, Db>,
) -> Result<Option<VideoRef>, UiError> {
    workflow::queue::video_meta_lookup(&video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `video_meta_resolve`（FR-29・FR-98、仕様決定 BD・ED）。
/// YouTube Data API v3 優先 → 失敗/欠落時 InnerTube `player` で遅延解決する。
#[tauri::command]
pub async fn video_meta_resolve(
    video_id: String,
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
    innertube: State<'_, Arc<ytb_core::innertube::InnerTube>>,
) -> Result<Option<VideoRef>, UiError> {
    workflow::queue::video_meta_resolve(&video_id, ytapi.inner(), innertube.inner())
        .await
        .map_err(UiError::from)
}
