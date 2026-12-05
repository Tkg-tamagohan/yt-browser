//! NG フィルタ・チャンネルブロック系コマンド（設計書 §3.1、FR-5・FR-9）。

use std::sync::Arc;

use tauri::State;

use super::run_db;
use crate::error::UiError;
use ytb_core::db::Db;

/// `block_channel`（設計書 §3.1、FR-5）。検索・関連・フィードの全一覧から除外される。
#[tauri::command]
pub async fn block_channel(
    channel_id: String,
    title: String,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    let channel_id = channel_id.trim().to_string();
    if channel_id.is_empty() {
        return Err(UiError::invalid_input("channel_id が空です"));
    }
    let title = title.trim().to_string();
    run_db(db.inner(), move |db| {
        db.blocked_add(&channel_id, &title)?;
        Ok(())
    })
    .await
}

/// `unblock_channel`（FR-5）。設定画面のブロック一覧から解除する。
#[tauri::command]
pub async fn unblock_channel(channel_id: String, db: State<'_, Db>) -> Result<(), UiError> {
    let channel_id = channel_id.trim().to_string();
    run_db(db.inner(), move |db| {
        db.blocked_remove(&channel_id)?;
        Ok(())
    })
    .await
}

/// ブロック中チャンネル一覧（設定画面用）。
#[tauri::command]
pub async fn blocked_channels(
    db: State<'_, Db>,
) -> Result<Vec<ytb_core::model::BlockedChannel>, UiError> {
    run_db(db.inner(), |db| Ok(db.blocked_list()?)).await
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
    let target = target.trim().to_string();
    let kind = kind.trim().to_string();
    let pattern = pattern.trim().to_string();
    if !ytb_core::model::FILTER_TARGETS.contains(&target.as_str()) {
        return Err(UiError::invalid_input(format!(
            "target が不正です: {target}"
        )));
    }
    if !ytb_core::model::FILTER_KINDS.contains(&kind.as_str()) {
        return Err(UiError::invalid_input(
            "kind は literal / regex / highlight です",
        ));
    }
    if pattern.is_empty() {
        return Err(UiError::invalid_input("pattern が空です"));
    }
    if pattern.len() > 512 {
        return Err(UiError::invalid_input(
            "pattern が長すぎます（512 文字上限）",
        ));
    }
    if kind == "regex" {
        regex::Regex::new(&pattern)
            .map_err(|e| UiError::invalid_input(format!("正規表現が不正です: {e}")))?;
    }
    let db = db.inner().clone();
    let ng = ng.inner().clone();
    // フィルタ登録と Aho-Corasick / RegexSet の再構築（ng.refresh()）を
    // ブロッキング側へ逃がす
    tokio::task::spawn_blocking(move || -> Result<ytb_core::model::Filter, UiError> {
        let f = db.filter_add(&target, &kind, &pattern)?;
        ng.refresh()?;
        Ok(f)
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `filter_remove`。削除して NG 評価器を作り直す。
#[tauri::command]
pub async fn filter_remove(
    id: i64,
    db: State<'_, Db>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<(), UiError> {
    let db = db.inner().clone();
    let ng = ng.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), UiError> {
        db.filter_remove(id)?;
        ng.refresh()?;
        Ok(())
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `filter_list`。登録済み NG フィルタの一覧。
#[tauri::command]
pub async fn filter_list(db: State<'_, Db>) -> Result<Vec<ytb_core::model::Filter>, UiError> {
    run_db(db.inner(), |db| Ok(db.filter_list()?)).await
}
