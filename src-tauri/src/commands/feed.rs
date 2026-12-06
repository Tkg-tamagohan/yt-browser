//! チャンネル購読・フィード系コマンド（設計書 §3.1）。

use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use tauri::{AppHandle, Emitter, State};

use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::feed::FeedPoller;
use ytb_core::innertube::InnerTube;
use ytb_core::model::{
    BackfillOutcome, Category, Channel, FeedFilter, FeedItem, FeedNewItems, PlayingChannel,
};
use ytb_core::workflow;
use ytb_core::yt::YtDlpResolver;
use ytb_core::ytapi::YtApi;

#[cfg(test)]
use ytb_core::workflow::channel::ResolvedVideoChannel;
#[cfg(test)]
use ytb_core::workflow::feed::BACKFILL_TABS;

/// 動画のチャンネル情報を `ytb_core::workflow::channel` へ委譲するラッパ。
#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn resolve_video_channel(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
) -> ResolvedVideoChannel {
    workflow::channel::resolve_video_channel(video_id, db, ytapi, innertube, resolver).await
}

#[cfg(test)]
async fn resolve_video_channel_with_timeout(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
    fallback_timeout: Duration,
) -> ResolvedVideoChannel {
    workflow::channel::resolve_video_channel_with_timeout(
        video_id,
        db,
        ytapi,
        innertube,
        resolver,
        fallback_timeout,
    )
    .await
}

#[cfg(test)]
async fn resolve_channel_ref(
    r: ytb_core::model::ChannelRef,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
) -> Result<String, UiError> {
    workflow::channel::resolve_channel_ref(r, db, ytapi, resolver)
        .await
        .map_err(UiError::from)
}

/// `subscribe_channel`（設計書 §3.1）。UC ID・channel URL・@handle を受け取り、
/// RSS を 1 回取得して存在確認と初期一覧の投入を行う。取得したエントリは未読で積む
/// （登録直後に新着が一覧に現れるのが受け入れ条件）。
#[tauri::command]
pub async fn subscribe_channel(
    input: String,
    category_id: Option<i64>,
    db: State<'_, Db>,
    poller: State<'_, Arc<FeedPoller>>,
    ytapi: State<'_, Arc<YtApi>>,
    resolver: State<'_, YtDlpResolver>,
    app: AppHandle,
) -> Result<Channel, UiError> {
    let res = workflow::channel::subscribe_channel(
        &input,
        category_id,
        db.inner(),
        poller.inner(),
        ytapi.inner(),
        resolver.inner(),
    )
    .await?;
    if res.touched_count > 0
        && !crate::util::webview_suspend::suppress_emit_if_suspended(
            &app,
            crate::util::webview_suspend::DirtyDomain::Feed,
        )
    {
        let _ = app.emit(
            "feed://new_items",
            FeedNewItems {
                count: res.touched_count,
            },
        );
    }
    Ok(res.channel)
}

/// 再生中動画のチャンネル解決（FR-12、仕様決定 U・DY）。
#[tauri::command]
pub async fn playing_channel(
    video_id: String,
    db: State<'_, Db>,
    ytapi: State<'_, Arc<YtApi>>,
    innertube: State<'_, Arc<InnerTube>>,
    resolver: State<'_, YtDlpResolver>,
) -> Result<PlayingChannel, UiError> {
    workflow::channel::playing_channel(
        &video_id,
        db.inner(),
        ytapi.inner(),
        innertube.inner(),
        resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `unsubscribe_channel`。購読解除し、そのチャンネルの未読を既読化する。
#[tauri::command]
pub async fn unsubscribe_channel(channel_id: String, db: State<'_, Db>) -> Result<(), UiError> {
    workflow::feed::unsubscribe_channel(&channel_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// 購読チャンネル一覧。
#[tauri::command]
pub async fn list_channels(db: State<'_, Db>) -> Result<Vec<Channel>, UiError> {
    workflow::feed::list_channels(db.inner())
        .await
        .map_err(UiError::from)
}

/// チャンネルのカテゴリ割り当て（null で未分類に戻す）。
#[tauri::command]
pub async fn set_channel_category(
    channel_id: String,
    category_id: Option<i64>,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    workflow::feed::set_channel_category(&channel_id, category_id, db.inner())
        .await
        .map_err(UiError::from)
}

#[tauri::command]
pub async fn list_categories(db: State<'_, Db>) -> Result<Vec<Category>, UiError> {
    workflow::feed::list_categories(db.inner())
        .await
        .map_err(UiError::from)
}

#[tauri::command]
pub async fn create_category(name: String, db: State<'_, Db>) -> Result<Category, UiError> {
    workflow::feed::create_category(&name, db.inner())
        .await
        .map_err(UiError::from)
}

/// `category_reorder`（FR-63、仕様決定 CN）。カテゴリの並べ替え。
/// `category_ids` が現在のカテゴリ全件と同一集合でなければ変更しない
/// （`playlist_reorder_lists` と同じ検証規則）。
#[tauri::command]
pub async fn category_reorder(category_ids: Vec<i64>, db: State<'_, Db>) -> Result<(), UiError> {
    workflow::feed::category_reorder(&category_ids, db.inner())
        .await
        .map_err(UiError::from)
}

/// `list_feed`（設計書 §3.1）。NG フィルタの動画系 target もここで適用する（FR-9）。
#[tauri::command]
pub async fn list_feed(
    filter: FeedFilter,
    db: State<'_, Db>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<Vec<FeedItem>, UiError> {
    workflow::feed::list_feed(filter, db.inner(), ng.inner())
        .await
        .map_err(UiError::from)
}

/// `mark_read`（設計書 §3.1）。`all: true` で一括既読、それ以外は `video_ids` を個別既読。
#[tauri::command]
pub async fn mark_read(
    video_ids: Option<Vec<String>>,
    all: Option<bool>,
    db: State<'_, Db>,
) -> Result<u64, UiError> {
    workflow::feed::mark_read(video_ids, all, db.inner())
        .await
        .map_err(UiError::from)
}

/// 手動の即時更新。全チャンネル（または指定チャンネル）の次回予定を現在に戻し、
/// メタ遅延解決・ライブ状態再確認ワーカーも手動トリガーで起床させる（FR-96）。
#[tauri::command]
pub fn feed_refresh(
    channel_id: Option<String>,
    poller: State<'_, Arc<FeedPoller>>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    workflow::feed::feed_refresh(channel_id.as_deref(), poller.inner(), meta_resolver.inner());
    Ok(())
}

/// `feed_backfill`（FR-21・FR-55、仕様決定 AN・CF）。購読チャンネルの
/// `/videos`・`/streams`・`/shorts` タブを yt-dlp flat-playlist で遡り、
/// 各タブ 100 件ずつ既読・投入済みで積む。
/// 取得済み位置は `channels` のタブ別カラムに保持し、再呼び出しで続きを遡る。
/// 一部のタブの取得失敗は `errors` に乗せて他タブの結果を維持する。
#[tauri::command]
pub async fn feed_backfill(
    channel_id: String,
    db: State<'_, Db>,
    resolver: State<'_, YtDlpResolver>,
    poller: State<'_, Arc<FeedPoller>>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<BackfillOutcome, UiError> {
    workflow::feed::feed_backfill(
        &channel_id,
        db.inner(),
        resolver.inner(),
        poller.inner(),
        meta_resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
