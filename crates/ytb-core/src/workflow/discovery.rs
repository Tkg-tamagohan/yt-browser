//! 概要欄取得・関連動画フィルタの共通ワークフロー。

use crate::db::Db;
use crate::filter::NgMatcher;
use crate::innertube::InnerTube;
use crate::model::SearchResult;
use crate::ytapi::{QuotaBucket, YtApi};

use super::{parse_video_id, run_db, WorkflowError};

/// 概要欄を `YtApi::videos_list` → `InnerTube::description` の順で取得する（結果はキャッシュしない）。
pub async fn fetch_description(
    video_id: &str,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<String, WorkflowError> {
    if ytapi.can_use(QuotaBucket::Shared) {
        match ytapi.videos_list(&[video_id]).await {
            Ok(mut map) => {
                if let Some(item) = map.remove(video_id) {
                    return Ok(item.meta.description);
                }
            }
            Err(e) => {
                let _ = e.should_fallback();
            }
        }
    }
    Ok(innertube.description(video_id).await?)
}

/// 入力を動画 ID へ正規化したうえで概要欄を取得する。
pub async fn get_description(
    video_id: &str,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<String, WorkflowError> {
    let id = parse_video_id(video_id)?;
    fetch_description(&id, ytapi, innertube).await
}

/// 関連動画を取得し、ブロック済みチャンネルと動画系 NG フィルタを除外して返す。
pub async fn get_related(
    video_id: &str,
    db: &Db,
    innertube: &InnerTube,
    ng: &NgMatcher,
) -> Result<Vec<SearchResult>, WorkflowError> {
    let video_id = parse_video_id(video_id)?;
    let mut results = innertube.related(&video_id).await?;
    let blocked = run_db(db, |db| Ok(db.blocked_ids()?)).await?;
    let matcher = ng.get();
    results.retain(|r| {
        r.channel_id
            .as_deref()
            .map(|c| !blocked.contains(c))
            .unwrap_or(true)
            && !matcher.is_video_ng(
                &r.title,
                r.channel_title.as_deref(),
                r.channel_id.as_deref(),
                None,
            )
    });
    Ok(results)
}
