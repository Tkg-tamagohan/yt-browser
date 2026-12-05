//! 検索・関連動画系コマンド（設計書 §3.1、FR-4・FR-100）。

use std::collections::HashSet;
use std::sync::Arc;

use tauri::State;

use super::parse_video_id;
use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::filter::{Matcher, NgMatcher};
use ytb_core::model::{is_channel_id, SearchPage, SearchResult};
use ytb_core::yt::{self, YtDlpResolver};
use ytb_core::ytapi::{
    QuotaBucket, YtApi, YtVideoItem, SEARCH_MAX_PAGES_PER_CALL, VIDEOS_BATCH_MAX,
};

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
    let matcher = ng.get();
    search_with(&query, count, &db, &ytapi, &resolver, &matcher).await
}

pub(crate) async fn search_with(
    query: &str,
    count: Option<u32>,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    matcher: &Matcher,
) -> Result<SearchPage, UiError> {
    let q = query.trim().to_string();
    if q.is_empty() {
        return Err(UiError::invalid_input("検索語が空です"));
    }
    if q.len() > 256 {
        return Err(UiError::invalid_input("検索語が長すぎます"));
    }
    let count = count.unwrap_or(SEARCH_LIMIT).clamp(1, SEARCH_COUNT_MAX);
    let blocked = super::run_db(db, |db| Ok(db.blocked_ids()?)).await?;

    match ytapi
        .search_videos(&q, SEARCH_MAX_PAGES_PER_CALL, |items| {
            items
                .iter()
                .filter(|it| is_api_item_allowed(it, &blocked, matcher))
                .count()
                >= count as usize
        })
        .await
    {
        Ok(outcome) => {
            let mut seen = HashSet::new();
            let mut results: Vec<SearchResult> = outcome
                .items
                .into_iter()
                .filter(|it| is_api_item_allowed(it, &blocked, matcher))
                .filter(|it| seen.insert(it.video_id.clone()))
                .map(|it| it.to_search_result())
                .collect();
            let has_buffered_more = results.len() > count as usize;
            results.truncate(count as usize);
            return Ok(SearchPage {
                items: results,
                has_more: (has_buffered_more || outcome.has_more) && count < SEARCH_COUNT_MAX,
            });
        }
        Err(e) => {
            let _ = e.should_fallback();
            tracing::debug!(error = %e, "YtApi search.list に失敗したため yt-dlp ytsearch へフォールバック");
        }
    }

    let path = resolver.resolve(db).await.ok_or(yt::YtError::NotFound)?;
    let po_token = super::run_db(db, |db| Ok(yt::po_token_setting(db))).await?;
    let raw = yt::search(&path, &q, count * SEARCH_FETCH_FACTOR, po_token.as_deref()).await?;
    let raw_len = raw.len();
    let items =
        filter_and_enrich_fallback_results(raw, count as usize, &blocked, matcher, ytapi).await;
    let has_more = (items.len() >= count as usize
        || raw_len >= (count * SEARCH_FETCH_FACTOR) as usize)
        && count < SEARCH_COUNT_MAX;
    Ok(SearchPage { items, has_more })
}

fn is_api_item_allowed(item: &YtVideoItem, blocked: &HashSet<String>, matcher: &Matcher) -> bool {
    let channel_id = item
        .video_ref
        .channel_id
        .as_deref()
        .filter(|s| is_channel_id(s));
    let not_blocked = channel_id.map(|c| !blocked.contains(c)).unwrap_or(true);
    not_blocked
        && !matcher.is_video_ng(
            &item.video_ref.title,
            item.video_ref.channel_title.as_deref(),
            channel_id,
            Some(item.meta.description.as_str()),
        )
}

fn is_fallback_pre_allowed(r: &SearchResult, blocked: &HashSet<String>, matcher: &Matcher) -> bool {
    let not_blocked = r
        .channel_id
        .as_deref()
        .map(|c| !blocked.contains(c))
        .unwrap_or(true);
    not_blocked
        && !matcher.is_video_ng(
            &r.title,
            r.channel_title.as_deref(),
            r.channel_id.as_deref(),
            None,
        )
}

fn needs_fallback_enrichment(
    r: &SearchResult,
    blocked: &HashSet<String>,
    matcher: &Matcher,
) -> bool {
    matcher.has_video_desc_rules()
        || (r.channel_id.is_none() && (!blocked.is_empty() || matcher.has_channel_id_rules()))
        || (r.channel_title.is_none() && matcher.has_channel_title_rules())
}

async fn filter_and_enrich_fallback_results(
    raw: Vec<SearchResult>,
    count: usize,
    blocked: &HashSet<String>,
    matcher: &Matcher,
    ytapi: &YtApi,
) -> Vec<SearchResult> {
    let mut seen = HashSet::new();
    let pre_filtered: Vec<SearchResult> = raw
        .into_iter()
        .filter(|r| seen.insert(r.video_id.clone()))
        .filter(|r| is_fallback_pre_allowed(r, blocked, matcher))
        .collect();

    let mut survivors: Vec<SearchResult> = Vec::with_capacity(count.min(pre_filtered.len()));
    let mut enrichment_enabled = ytapi.can_use(QuotaBucket::Shared);
    let mut idx = 0usize;

    while idx < pre_filtered.len() && survivors.len() < count {
        if !enrichment_enabled || !needs_fallback_enrichment(&pre_filtered[idx], blocked, matcher) {
            survivors.push(pre_filtered[idx].clone());
            idx += 1;
            continue;
        }

        let mut end = idx;
        let mut batch_ids: Vec<&str> = Vec::new();
        while end < pre_filtered.len() && batch_ids.len() < VIDEOS_BATCH_MAX {
            if needs_fallback_enrichment(&pre_filtered[end], blocked, matcher) {
                batch_ids.push(pre_filtered[end].video_id.as_str());
            }
            end += 1;
        }

        match ytapi.videos_list(&batch_ids).await {
            Ok(map) => {
                for r in &pre_filtered[idx..end] {
                    if survivors.len() >= count {
                        break;
                    }
                    let mut cand = r.clone();
                    if needs_fallback_enrichment(&cand, blocked, matcher) {
                        if let Some(item) = map.get(&cand.video_id) {
                            if let Some(cid) = item
                                .video_ref
                                .channel_id
                                .as_deref()
                                .filter(|s| is_channel_id(s))
                            {
                                cand.channel_id = Some(cid.to_string());
                            }
                            if let Some(ct) = item.video_ref.channel_title.as_deref() {
                                cand.channel_title = Some(ct.to_string());
                            }
                            if item.duration_sec.is_some() {
                                cand.duration_sec = item.duration_sec;
                            }
                            if item.view_count.is_some() {
                                cand.view_count = item.view_count;
                            }
                            if item.video_ref.thumbnail_url.is_some() {
                                cand.thumbnail_url = item.video_ref.thumbnail_url.clone();
                            }
                            let not_blocked = cand
                                .channel_id
                                .as_deref()
                                .map(|c| !blocked.contains(c))
                                .unwrap_or(true);
                            let ng = matcher.is_video_ng(
                                &cand.title,
                                cand.channel_title.as_deref(),
                                cand.channel_id.as_deref(),
                                Some(item.meta.description.as_str()),
                            );
                            if not_blocked && !ng {
                                survivors.push(cand);
                            }
                        } else {
                            survivors.push(cand);
                        }
                    } else {
                        survivors.push(cand);
                    }
                }
            }
            Err(e) => {
                let _ = e.should_fallback();
                tracing::debug!(
                    error = %e,
                    "yt::search フォールバック時の videos.list 補強に失敗したため無補強で続行"
                );
                enrichment_enabled = false;
                for r in &pre_filtered[idx..end] {
                    if survivors.len() >= count {
                        break;
                    }
                    survivors.push(r.clone());
                }
            }
        }

        idx = end;
    }

    survivors
}

/// 検索の既定表示件数（設計書 §5 の `ytsearch<N>`）。
const SEARCH_LIMIT: u32 = 20;
/// `count` 引数の上限。「さらに読み込む」の増分はこの範囲で行う。
const SEARCH_COUNT_MAX: u32 = 500;
/// ytsearch のフェッチ倍率。ブロック・NG フィルタで抜けた分を
/// 後続候補で埋めるため、表示件数の 3 倍を取ってから絞る。
const SEARCH_FETCH_FACTOR: u32 = 3;

/// `get_related`（設計書 §3.1、FR-4）。InnerTube `next` の関連動画から
/// ブロック済みチャンネルと動画系 NG フィルタを除いて返す。
#[tauri::command]
pub async fn get_related(
    video_id: String,
    db: State<'_, Db>,
    innertube: State<'_, Arc<ytb_core::innertube::InnerTube>>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<Vec<ytb_core::model::SearchResult>, UiError> {
    let video_id = parse_video_id(&video_id)?;
    let mut results = innertube.related(&video_id).await?;
    let blocked = super::run_db(db.inner(), |db| Ok(db.blocked_ids()?)).await?;
    let matcher = ng.get();
    results.retain(|r| {
        r.channel_id
            .as_deref()
            .map(|c| !blocked.contains(c))
            .unwrap_or(true)
            // InnerTube next の応答にも説明文フィールドは無いため
            // video_desc は評価しない（search と同じ暫定解釈）
            && !matcher.is_video_ng(
                &r.title,
                r.channel_title.as_deref(),
                r.channel_id.as_deref(),
                None,
            )
    });
    Ok(results)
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
    let video_id = parse_video_id(&video_id)?;
    fetch_description(&video_id, &ytapi, &innertube).await
}

async fn fetch_description(
    video_id: &str,
    ytapi: &ytb_core::ytapi::YtApi,
    innertube: &ytb_core::innertube::InnerTube,
) -> Result<String, UiError> {
    if ytapi.can_use(ytb_core::ytapi::QuotaBucket::Shared) {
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

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
