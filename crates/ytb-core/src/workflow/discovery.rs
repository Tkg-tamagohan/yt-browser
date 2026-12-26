//! 検索・概要欄取得・関連動画フィルタの共通ワークフロー。

use std::collections::HashSet;

use crate::db::Db;
use crate::filter::{Matcher, NgMatcher};
use crate::innertube::InnerTube;
use crate::model::{is_channel_id, MediaId, SearchPage, SearchResult};
use crate::yt::{self, YtDlpResolver};
use crate::ytapi::{QuotaBucket, YtApi, YtVideoItem, SEARCH_MAX_PAGES_PER_CALL, VIDEOS_BATCH_MAX};

use super::{parse_video_id, run_db, WorkflowError};

/// 検索の既定表示件数（設計書 §5 の `ytsearch<N>`）。
pub const SEARCH_LIMIT: u32 = 20;
/// `count` 引数の上限。「さらに読み込む」の増分はこの範囲で行う。
pub const SEARCH_COUNT_MAX: u32 = 500;
/// `ytsearch` のフェッチ倍率。ブロック・NG フィルタで抜けた分を
/// 後続候補で埋めるため、表示件数の 3 倍を取ってから絞る。
pub const SEARCH_FETCH_FACTOR: u32 = 3;
/// 検索語の最大バイト長。
pub const SEARCH_QUERY_MAX_BYTES: usize = 256;

/// `search`（設計書 §3.1、FR-4・FR-100・仕様決定 EF）。
pub async fn search(
    query: &str,
    count: Option<u32>,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    ng: &NgMatcher,
) -> Result<SearchPage, WorkflowError> {
    let matcher = ng.get();
    search_with(query, count, db, ytapi, resolver, &matcher).await
}

/// マッチャを明示注入して検索を実行する（テスト・本体共用）。
///
/// `youtube.api_key` が有効な間は Data API v3 `SearchSession`（`search.list` +
/// `videos.list` 併用・10 分 TTL）を優先し、未設定・無効キー・クォータ上限・障害時は
/// `yt-dlp ytsearch` + 条件付き `videos.list` 補強へ透過フォールバックする。
pub async fn search_with(
    query: &str,
    count: Option<u32>,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    matcher: &Matcher,
) -> Result<SearchPage, WorkflowError> {
    let q = query.trim().to_string();
    if q.is_empty() {
        return Err(WorkflowError::invalid_input("検索語が空です"));
    }
    if q.len() > SEARCH_QUERY_MAX_BYTES {
        return Err(WorkflowError::invalid_input("検索語が長すぎます"));
    }
    let count = count.unwrap_or(SEARCH_LIMIT).clamp(1, SEARCH_COUNT_MAX);
    let blocked = run_db(db, |db| Ok(db.blocked_ids()?)).await?;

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
            tracing::debug!(
                error = %e,
                "YtApi search.list に失敗したため yt-dlp ytsearch へフォールバック"
            );
        }
    }

    let path = resolver.resolve(db).await.ok_or(yt::YtError::NotFound)?;
    let po_token = run_db(db, |db| Ok(yt::po_token_setting(db))).await?;
    let js_runtime = resolver.js_runtime_deno(db).await;
    let raw = yt::search(
        &path,
        &q,
        count * SEARCH_FETCH_FACTOR,
        po_token.as_deref(),
        js_runtime.as_deref(),
    )
    .await?;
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

/// 概要欄を `YtApi::videos_list` → `InnerTube::description` の順で取得する（結果はキャッシュしない）。
pub async fn fetch_description(
    video_id: &str,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<String, WorkflowError> {
    let trimmed = video_id.trim();
    if MediaId::parse(trimmed)
        .or_else(|| MediaId::parse_url(trimmed))
        .is_some_and(|m| !m.capabilities().supports_video_desc_resolve)
        || trimmed.starts_with("tw:")
    {
        return Ok(String::new());
    }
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
    if MediaId::parse(&video_id).is_some_and(|m| !m.capabilities().supports_innertube_related) {
        return Ok(Vec::new());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Filter;
    use crate::ports::NoopEventSink;
    use crate::yt::SETTING_YTDLP_PATH;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TempFile(std::path::PathBuf);
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_fake_ytsearch_script(tag: &str, jsonl_body: &str) -> (TempFile, TempFile) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let data_path =
            std::env::temp_dir().join(format!("ytb_wf_search_data_{tag}_{pid}_{nonce}.jsonl"));
        std::fs::write(&data_path, jsonl_body).unwrap();

        #[cfg(windows)]
        let script_path =
            std::env::temp_dir().join(format!("ytb_wf_fake_search_{tag}_{pid}_{nonce}.cmd"));
        #[cfg(not(windows))]
        let script_path =
            std::env::temp_dir().join(format!("ytb_wf_fake_search_{tag}_{pid}_{nonce}.sh"));

        #[cfg(windows)]
        {
            let body = format!("@echo off\r\ntype \"{}\"\r\n", data_path.display());
            std::fs::write(&script_path, body).unwrap();
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let body = format!("#!/bin/sh\ncat \"{}\"\n", data_path.display());
            std::fs::write(&script_path, body).unwrap();
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (TempFile(script_path), TempFile(data_path))
    }

    async fn spawn_search_mock(
        replies: Vec<(u16, String)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let queue: Arc<Mutex<VecDeque<(u16, String)>>> =
            Arc::new(Mutex::new(VecDeque::from(replies)));

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let rec = Arc::clone(&rec_clone);
                let q = Arc::clone(&queue);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or_default().to_string();
                    rec.lock().unwrap().push(line);
                    let (status, body) = q
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((200, r#"{"items":[]}"#.to_string()));
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), recorded, srv)
    }

    /// WFD-01: 空・空白・256 バイト超の検索語を `InvalidInput` として拒否する。
    #[tokio::test]
    async fn wfd_01_search_rejects_empty_and_oversized_queries() {
        let db = Db::connect_in_memory().unwrap();
        let ytapi = YtApi::new(None);
        let resolver = YtDlpResolver::new(None);
        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));

        for bad in ["", "   ", "\t\n"] {
            assert!(matches!(
                search(bad, None, &db, &ytapi, &resolver, &ng).await,
                Err(WorkflowError::InvalidInput(_))
            ));
        }
        let too_long = "a".repeat(SEARCH_QUERY_MAX_BYTES + 1);
        assert!(matches!(
            search(&too_long, None, &db, &ytapi, &resolver, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }

    /// WFD-02: `search` が `YtApi` SearchSession を優先し、`count` 境界・ブロック・NG・`has_more` を反映する。
    #[tokio::test]
    async fn wfd_02_search_prefers_ytapi_and_applies_ng_and_bounds() {
        let db = Db::connect_in_memory().unwrap();
        db.setting_set(SETTING_YTDLP_PATH, "/nonexistent/yt-dlp-should-not-run")
            .unwrap();
        db.blocked_add("UCblocked000000000000001", "Blocked CH")
            .unwrap();
        db.filter_add("video_desc", "literal", "案件リンク")
            .unwrap();

        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));
        ng.refresh().unwrap();

        let (base, recorded, srv) = spawn_search_mock(vec![
            (
                200,
                r#"{"nextPageToken":"p2","items":[
                    {"id":{"videoId":"vidWfApi001"}},
                    {"id":{"videoId":"vidWfApi002"}},
                    {"id":{"videoId":"vidWfApi003"}},
                    {"id":{"videoId":"vidWfApi004"}}
                ]}"#
                .to_string(),
            ),
            (
                200,
                r#"{"items":[
                    {"id":"vidWfApi001","snippet":{"title":"Blocked","channelId":"UCblocked000000000000001","description":"ok"}},
                    {"id":"vidWfApi002","snippet":{"title":"Sponsored","channelId":"UCgood000000000000000002","description":"詳細は案件リンクへ"}},
                    {"id":"vidWfApi003","snippet":{"title":"Good 1","channelId":"UCgood000000000000000003","channelTitle":"Good CH 3","description":"normal"},"contentDetails":{"duration":"PT1M30S"},"statistics":{"viewCount":"100"}},
                    {"id":"vidWfApi004","snippet":{"title":"Good 2","channelId":"UCgood000000000000000004","channelTitle":"Good CH 4","description":"clean"},"contentDetails":{"duration":"PT2M"},"statistics":{"viewCount":"200"}}
                ]}"#
                .to_string(),
            ),
        ])
        .await;

        let ytapi = YtApi::with_test_base_url(Some("AIzaSyWF_SEARCH".to_string()), base);
        let resolver = YtDlpResolver::new(None);

        // count=1 にクランプされ、2 件生き残ったうち 1 件のみ返し、バッファ残余のため has_more=true
        let p1 = search("rust", Some(1), &db, &ytapi, &resolver, &ng)
            .await
            .unwrap();
        assert_eq!(p1.items.len(), 1);
        assert_eq!(p1.items[0].video_id, "vidWfApi003");
        assert!(p1.has_more);
        assert_eq!(recorded.lock().unwrap().len(), 2);

        // count=SEARCH_COUNT_MAX+100 は 500 にクランプされ、count == SEARCH_COUNT_MAX で has_more=false
        let matcher = Matcher::empty();
        let p_max = search_with(
            "rust",
            Some(SEARCH_COUNT_MAX + 100),
            &db,
            &ytapi,
            &resolver,
            &matcher,
        )
        .await
        .unwrap();
        assert!(!p_max.has_more);

        srv.abort();
    }

    /// WFD-03: `YtApi` 失敗時に `yt-dlp` フォールバック＋条件付き `videos.list` 補強が機能する。
    #[tokio::test]
    async fn wfd_03_search_with_fallback_and_conditional_enrichment() {
        let mut jsonl_lines = Vec::with_capacity(25);
        jsonl_lines.push(
            r#"{"id":"vidWfFal000","title":"Handle Video","uploader":"Handle CH","uploader_id":"@blocked_handle","duration":60,"view_count":10}"#.to_string(),
        );
        for i in 1..25 {
            let vid = format!("vidWfFal{i:03}");
            let ch_id = format!("UCwfall00000000000000{i:03}");
            jsonl_lines.push(format!(
                r#"{{"id":"{vid}","title":"Fallback {i}","channel_id":"{ch_id}","channel":"Ch {i}","duration":90,"view_count":{i}}}"#
            ));
        }
        let (_script_guard, _data_guard) =
            write_fake_ytsearch_script("wf_fallback", &jsonl_lines.join("\n"));

        let db = Db::connect_in_memory().unwrap();
        db.setting_set(SETTING_YTDLP_PATH, _script_guard.0.to_str().unwrap())
            .unwrap();
        db.blocked_add("UCblocked000000000000001", "Blocked CH")
            .unwrap();
        let resolver = YtDlpResolver::new(None);

        let (base, recorded, srv) = spawn_search_mock(vec![
            (
                403,
                r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
            ),
            (
                200,
                r#"{"items":[{"id":"vidWfFal000","snippet":{"title":"Handle Video","channelId":"UCblocked000000000000001","channelTitle":"Blocked Resolved"}}]}"#.to_string(),
            ),
        ])
        .await;

        let ytapi = YtApi::with_test_base_url(Some("AIzaSyWF_FALL".to_string()), base);
        let res = search_with("q", Some(20), &db, &ytapi, &resolver, &Matcher::empty())
            .await
            .unwrap();
        assert_eq!(res.items.len(), 20);
        assert!(!res.items.iter().any(|r| r.video_id == "vidWfFal000"));
        assert!(res.has_more);
        assert_eq!(recorded.lock().unwrap().len(), 2);

        srv.abort();
    }

    /// WFD-04: `get_related` がブロック済みチャンネルと NG フィルタを除外する。
    #[tokio::test]
    async fn wfd_04_get_related_filters_blocked_and_ng() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
            let next_body = r#"{"contents":{"twoColumnWatchNextResults":{"secondaryResults":{"secondaryResults":{"results":[
                {"compactVideoRenderer":{"videoId":"relVid00001","title":{"simpleText":"Blocked"},"longBylineText":{"runs":[{"text":"B","navigationEndpoint":{"browseEndpoint":{"browseId":"UCblockedRel000000000001"}}}]}}},
                {"compactVideoRenderer":{"videoId":"relVid00002","title":{"simpleText":"NG Video"},"longBylineText":{"runs":[{"text":"N","navigationEndpoint":{"browseEndpoint":{"browseId":"UCgoodRel000000000000002"}}}]}}},
                {"compactVideoRenderer":{"videoId":"relVid00003","title":{"simpleText":"Keep Video"},"longBylineText":{"runs":[{"text":"K","navigationEndpoint":{"browseEndpoint":{"browseId":"UCgoodRel000000000000003"}}}]}}}
            ]}}}}}"#;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET ") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{next_body}",
                        next_body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let db = Db::connect_in_memory().unwrap();
        db.blocked_add("UCblockedRel000000000001", "Blocked")
            .unwrap();
        db.filter_add("video_title", "literal", "NG Video").unwrap();
        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));
        ng.refresh().unwrap();

        let tube = InnerTube::with_test_urls(
            format!("http://{addr}/watch"),
            format!("http://{addr}/api"),
            Duration::from_secs(5),
        );

        let related = get_related("jNQXAC9IVRw", &db, &tube, &ng).await.unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].video_id, "relVid00003");
        let _ = Filter {
            id: 0,
            target: String::new(),
            kind: String::new(),
            pattern: String::new(),
            enabled: true,
            created_at: String::new(),
        };

        srv.abort();
    }

    /// WFD-05: Twitch メディアは概要欄・関連動画取得で YouTube 外部呼び出しを行わず空を返す。
    #[tokio::test]
    async fn wfd_05_twitch_skips_youtube_description_and_related() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let db = Db::connect_in_memory().unwrap();
        let events = Arc::new(NoopEventSink);
        let ng = NgMatcher::new(db.clone(), events);
        let ytapi = YtApi::with_test_base_url(
            Some("dummy-api-key-for-unit-test".to_string()),
            format!("http://{addr}"),
        );
        assert!(ytapi.can_use(QuotaBucket::Shared));
        let tube = InnerTube::with_test_urls(
            format!("http://{addr}/watch"),
            format!("http://{addr}/api"),
            Duration::from_secs(2),
        );

        for input in [
            "tw:live:shroud",
            "tw:vod:123456789",
            "tw:clip:FunSlug-1",
            "https://www.twitch.tv/shroud",
        ] {
            assert_eq!(fetch_description(input, &ytapi, &tube).await.unwrap(), "");
            assert_eq!(get_description(input, &ytapi, &tube).await.unwrap(), "");
            assert!(get_related(input, &db, &tube, &ng)
                .await
                .unwrap()
                .is_empty());
        }
        // 前後空白付きおよび不正 `tw:` プレフィックスでも外部呼び出しを発火しない。
        for raw in [
            "  tw:live:shroud  ",
            "  https://www.twitch.tv/shroud  ",
            "tw:live:BAD",
        ] {
            assert_eq!(fetch_description(raw, &ytapi, &tube).await.unwrap(), "");
        }

        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }
}
