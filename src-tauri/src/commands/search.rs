//! 検索・関連動画系コマンド（設計書 §3.1、FR-4・FR-100）。

use std::sync::Arc;

use tauri::State;

use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::filter::NgMatcher;
use ytb_core::model::SearchPage;
use ytb_core::yt::YtDlpResolver;
use ytb_core::ytapi::YtApi;

/// `search`（設計書 §3.1、FR-4・FR-100・仕様決定 EF）。
/// `youtube.api_key` が有効な間は Data API v3 `SearchSession`（`search.list` +
/// `videos.list` 併用・10 分 TTL）を優先し、未設定・無効キー・クォータ上限・障害時は
/// `yt-dlp ytsearch` + 条件付き `videos.list` 補強へ透過フォールバックする。
/// `count` は返す表示件数の上限（省略時 `SEARCH_LIMIT`）。
/// 「さらに読み込む」は累積 `count` 増加で呼び出し、キャッシュ済み生存数が満たせば
/// 追加通信なしで先頭 `[0..count]` を返す。2 ページ上限やフィルタで `items.len() < count`
/// となっても次ページやバッファ残余があれば `has_more: true` を返す（FR-25・FR-100）。
#[tauri::command]
pub async fn search(
    query: String,
    count: Option<u32>,
    db: State<'_, Db>,
    ytapi: State<'_, Arc<YtApi>>,
    resolver: State<'_, YtDlpResolver>,
    ng: State<'_, Arc<NgMatcher>>,
) -> Result<SearchPage, UiError> {
    ytb_core::workflow::discovery::search(
        &query,
        count,
        db.inner(),
        ytapi.inner(),
        resolver.inner(),
        ng.inner(),
    )
    .await
    .map_err(UiError::from)
}

#[cfg(test)]
pub(crate) async fn search_with(
    query: &str,
    count: Option<u32>,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    matcher: &ytb_core::filter::Matcher,
) -> Result<SearchPage, UiError> {
    ytb_core::workflow::discovery::search_with(query, count, db, ytapi, resolver, matcher)
        .await
        .map_err(UiError::from)
}

/// `get_related`（設計書 §3.1、FR-4）。InnerTube `next` の関連動画から
/// ブロック済みチャンネルと動画系 NG フィルタを除いて返す。
#[tauri::command]
pub async fn get_related(
    video_id: String,
    db: State<'_, Db>,
    innertube: State<'_, Arc<ytb_core::innertube::InnerTube>>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<Vec<ytb_core::model::SearchResult>, UiError> {
    ytb_core::workflow::discovery::get_related(&video_id, db.inner(), innertube.inner(), ng.inner())
        .await
        .map_err(UiError::from)
}

/// `get_description`（設計書 §3.1、FR-33・FR-98、仕様決定 BB・ED）。
/// YouTube Data API v3 の利用が可能なら `videos.list` を優先し、未設定・障害時は
/// InnerTube `player` の `videoDetails.shortDescription` へ透過フォールバックする。
/// 概要欄パネルが開くたびと再生中動画の切替で呼ばれ、結果はキャッシュしない。
#[tauri::command]
pub async fn get_description(
    video_id: String,
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
    innertube: State<'_, Arc<ytb_core::innertube::InnerTube>>,
) -> Result<String, UiError> {
    ytb_core::workflow::discovery::get_description(&video_id, ytapi.inner(), innertube.inner())
        .await
        .map_err(UiError::from)
}

#[cfg(test)]
async fn fetch_description(
    video_id: &str,
    ytapi: &ytb_core::ytapi::YtApi,
    innertube: &ytb_core::innertube::InnerTube,
) -> Result<String, UiError> {
    ytb_core::workflow::discovery::fetch_description(video_id, ytapi, innertube)
        .await
        .map_err(UiError::from)
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
