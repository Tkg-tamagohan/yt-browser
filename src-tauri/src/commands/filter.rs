//! NG フィルタ・チャンネルブロック系コマンド（設計書 §3.1、FR-5・FR-9）。

use std::sync::Arc;

use tauri::State;

use crate::error::UiError;
use ytb_core::db::Db;

/// `block_channel`（設計書 §3.1、FR-5）。検索・関連・フィードの全一覧から除外される。
#[tauri::command]
pub async fn block_channel(
    channel_id: String,
    title: String,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    ytb_core::workflow::filter::block_channel(&channel_id, &title, db.inner())
        .await
        .map_err(UiError::from)
}

/// `unblock_channel`（FR-5）。設定画面のブロック一覧から解除する。
#[tauri::command]
pub async fn unblock_channel(channel_id: String, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::filter::unblock_channel(&channel_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// ブロック中チャンネル一覧（設定画面用）。
#[tauri::command]
pub async fn blocked_channels(
    db: State<'_, Db>,
) -> Result<Vec<ytb_core::model::BlockedChannel>, UiError> {
    ytb_core::workflow::filter::blocked_channels(db.inner())
        .await
        .map_err(UiError::from)
}

/// `filter_add`（設計書 §3.1、FR-9・FR-69）。target/kind/pattern を
/// 検証して登録し、稼働中の NG 評価器を作り直す。
/// kind は `literal` / `regex` / `highlight`。`highlight` はチャット発言の
/// 強調表示に使う種別で、部分一致と同じ照合を専用集合で行う（仕様決定 CT）。
#[tauri::command]
pub async fn filter_add(
    target: String,
    kind: String,
    pattern: String,
    db: State<'_, Db>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<ytb_core::model::Filter, UiError> {
    ytb_core::workflow::filter::filter_add(&target, &kind, &pattern, db.inner(), ng.inner())
        .await
        .map_err(UiError::from)
}

/// `filter_remove`。削除して NG 評価器を作り直す。
#[tauri::command]
pub async fn filter_remove(
    id: i64,
    db: State<'_, Db>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<(), UiError> {
    ytb_core::workflow::filter::filter_remove(id, db.inner(), ng.inner())
        .await
        .map_err(UiError::from)
}

/// `filter_list`。登録済み NG フィルタの一覧。
#[tauri::command]
pub async fn filter_list(db: State<'_, Db>) -> Result<Vec<ytb_core::model::Filter>, UiError> {
    ytb_core::workflow::filter::filter_list(db.inner())
        .await
        .map_err(UiError::from)
}
