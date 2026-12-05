//! ライブ配信待機のコマンド（FR-44、仕様決定 BT、設計書 §3.1）。
//! 実処理は `ytb_core::workflow::livewait` へ委譲する。

use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::adapters::TauriEventSink;
use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::innertube::InnerTube;
use ytb_core::livewait::LiveWaitPoller;
use ytb_core::model::{LiveWait, LiveWaitAddOutcome, VideoRef};
use ytb_core::workflow;
use ytb_core::ytapi::YtApi;

/// `live_wait_add`（仕様決定 BT(1)・ED）。行のメタとともに待機登録する。
#[tauri::command]
pub async fn live_wait_add(
    video: VideoRef,
    db: State<'_, Db>,
    ytapi: State<'_, Arc<YtApi>>,
    innertube: State<'_, Arc<InnerTube>>,
    poller: State<'_, Arc<LiveWaitPoller>>,
    app: AppHandle,
) -> Result<LiveWaitAddOutcome, UiError> {
    let sink = TauriEventSink::new(app);
    workflow::livewait::live_wait_add(
        video,
        db.inner(),
        ytapi.inner(),
        innertube.inner(),
        poller.inner(),
        &sink,
    )
    .await
    .map_err(UiError::from)
}

/// `live_wait_remove`（仕様決定 BT(2)）。待機の個別解除（冪等）。
#[tauri::command]
pub async fn live_wait_remove(
    video_id: String,
    db: State<'_, Db>,
    app: AppHandle,
) -> Result<(), UiError> {
    let sink = TauriEventSink::new(app);
    workflow::livewait::live_wait_remove(&video_id, db.inner(), &sink)
        .await
        .map_err(UiError::from)
}

/// `live_wait_list`（仕様決定 BT(2)(5)）。待機一覧の復元・表示用。
#[tauri::command]
pub async fn live_wait_list(db: State<'_, Db>) -> Result<Vec<LiveWait>, UiError> {
    workflow::livewait::live_wait_list(db.inner())
        .await
        .map_err(UiError::from)
}
