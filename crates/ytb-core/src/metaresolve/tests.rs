use super::*;
use crate::model::{BroadcastStatus, MetaSnapshot};

fn snap(
    is_live_now: Option<bool>,
    has_details: bool,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    is_upcoming: bool,
    is_live_content: Option<bool>,
    playability: Option<&str>,
) -> MetaSnapshot {
    MetaSnapshot {
        published_at: None,
        description: String::new(),
        broadcast: BroadcastStatus {
            is_live_now,
            start_ms,
            end_ms,
            scheduled_start_ms: None,
            has_details,
            is_upcoming,
        },
        is_live_content,
        playability: playability.map(|s| s.to_string()),
    }
}

/// MR-01: InnerTube メタ応答の放送系材料から kind を分類する
/// （FR-56、仕様決定 CG）。通常動画の手掛かりが無いときは None。
#[test]
fn classify_kind_matrix() {
    // 放送中のライブ
    assert_eq!(
        classify_kind(&snap(
            Some(true),
            true,
            Some(1),
            None,
            false,
            Some(true),
            Some("OK")
        )),
        Some("live")
    );
    // 放送中のプレミア（通常動画資産の放送中）は premiere（暫定解釈）
    assert_eq!(
        classify_kind(&snap(
            Some(true),
            true,
            Some(1),
            None,
            false,
            Some(false),
            Some("OK")
        )),
        Some("premiere")
    );
    // 予定あり・未終了の放送詳細は upcoming
    assert_eq!(
        classify_kind(&snap(Some(false), true, Some(1), None, false, None, None)),
        Some("upcoming")
    );
    // isUpcoming 単独でも upcoming
    assert_eq!(
        classify_kind(&snap(None, false, None, None, true, None, None)),
        Some("upcoming")
    );
    // 終了済みの放送詳細で isLiveContent 真 → ライブのアーカイブ
    assert_eq!(
        classify_kind(&snap(
            Some(false),
            true,
            Some(1),
            Some(2),
            false,
            Some(true),
            Some("OK")
        )),
        Some("live")
    );
    // 終了済みの放送詳細で isLiveContent 偽/欠落 → 公開済みプレミア
    assert_eq!(
        classify_kind(&snap(
            Some(false),
            true,
            Some(1),
            Some(2),
            false,
            Some(false),
            Some("UNPLAYABLE")
        )),
        Some("premiere")
    );
    assert_eq!(
        classify_kind(&snap(
            Some(false),
            true,
            Some(1),
            Some(2),
            false,
            None,
            Some("OK")
        )),
        Some("premiere")
    );
    // 放送系の手掛かりが無い応答は None（呼び出し側が shorts 判定へ回す）
    assert_eq!(
        classify_kind(&snap(
            None,
            false,
            None,
            None,
            false,
            Some(false),
            Some("OK")
        )),
        None
    );
    assert_eq!(
        classify_kind(&snap(Some(false), false, None, None, false, None, None)),
        None
    );
}

/// MR-02: 詳細を持たない応答での補助材料（FR-56、仕様決定 CG）。
/// isLiveContent 真だけで 'live'、LIVE_STREAM_OFFLINE だけで 'upcoming'。
#[test]
fn classify_kind_details_less() {
    // details を持たないライブアーカイブ資産
    assert_eq!(
        classify_kind(&snap(
            Some(false),
            false,
            None,
            None,
            false,
            Some(true),
            Some("OK")
        )),
        Some("live")
    );
    // details 未展開の未開始放送（再生状態の補助、暫定解釈）
    assert_eq!(
        classify_kind(&snap(
            None,
            false,
            None,
            None,
            false,
            Some(false),
            Some("LIVE_STREAM_OFFLINE")
        )),
        Some("upcoming")
    );
    // 再生不可・材料ゼロは None
    assert_eq!(
        classify_kind(&snap(
            None,
            false,
            None,
            None,
            false,
            Some(false),
            Some("UNPLAYABLE")
        )),
        None
    );
}

/// MR-03: 予定開始の表現差を分類側が気にしないこと（FR-56、仕様決定 CG）。
/// startTimestamp / scheduledStartTimestamp のどちらでも has_details 真
/// かつ未終了なら 'upcoming'（時刻の解釈は BroadcastStatus 側の責務）。
#[test]
fn classify_kind_scheduled_variants() {
    let mut s = snap(Some(false), true, Some(1_000), None, false, None, None);
    assert_eq!(classify_kind(&s), Some("upcoming"));
    s.broadcast.start_ms = None;
    s.broadcast.scheduled_start_ms = Some(1_000);
    assert_eq!(classify_kind(&s), Some("upcoming"));
    // isLiveNow 欠落（未開始のロビー形）でも details 有りは upcoming
    let s = snap(
        None,
        true,
        Some(1_000),
        None,
        true,
        None,
        Some("LIVE_STREAM_OFFLINE"),
    );
    assert_eq!(classify_kind(&s), Some("upcoming"));
}

/// DB-MR-12: FR-96/EB — `ResolverCore` 統合テスト（モック InnerTube HTTP サーバ使用）。
/// 状態遷移（upcoming → live → ended）、HTTP 429 指数バックオフ、連続 3 回通信失敗中断、
/// 連続 6 回 LOGIN_REQUIRED 個別解除、および手動 60 秒クールダウンを検証する。
#[tokio::test]
async fn resolver_core_refresh_backoff_breaker_and_manual_cooldown() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mode = Arc::new(Mutex::new("live".to_string()));
    let hits = Arc::new(AtomicUsize::new(0));
    let mode_srv = Arc::clone(&mode);
    let hits_srv = Arc::clone(&hits);

    let srv = tokio::spawn(async move {
        let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.starts_with("GET ") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                )
            } else {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let cur = lock(&mode_srv).clone();
                match cur.as_str() {
                    "429" => "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string(),
                    "500" => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string(),
                    "login_required" => {
                        let body = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED"},"videoDetails":{"videoId":"mr_vid_0001"}}"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                    "ended" => {
                        let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"mr_vid_0001","isLiveContent":true,"shortDescription":"d"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T08:00:00+00:00","liveBroadcastDetails":{"isLiveNow":false,"startTimestamp":"2026-11-27T08:00:00+00:00","endTimestamp":"2026-11-27T09:00:00+00:00"}}}}"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                    _ => {
                        let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"mr_vid_0001","isLiveContent":true,"shortDescription":"d"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T08:00:00+00:00","liveBroadcastDetails":{"isLiveNow":true,"startTimestamp":"2026-11-27T08:00:00+00:00"}}}}"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    }
                }
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr0000000000000000001";
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "mr_vid_0001",
            channel_id: ch,
            channel_title: "CH",
            title: "Live",
            thumbnail_url: None,
            published_at: Some("2026-11-27T08:00:00+00:00"),
            kind: "upcoming",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_secs(5),
    ));
    let core = ResolverCore::new(db.clone(), Arc::new(YtApi::new(None)), tube);
    let t0 = Instant::now();
    let now_ms = 1_795_767_000_000i64;

    // 1) 初回解決で upcoming -> live へ遷移する
    let changed = core.resolve_once(t0, now_ms).await;
    assert_eq!(changed, 1);
    let row = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    assert_eq!(row[0].broadcast_state.as_deref(), Some("live"));
    assert_eq!(row[0].kind, "live");

    // 2) 手動更新の 60 秒クールダウン検証（初回は通り、30 秒後はガード、61 秒後は通る）
    core.wake_manual();
    assert!(core.take_manual_force_at(t0));
    core.wake_manual();
    assert!(!core.take_manual_force_at(t0 + Duration::from_secs(30)));
    core.wake_manual();
    assert!(core.take_manual_force_at(t0 + Duration::from_secs(61)));

    // 3) LOGIN_REQUIRED 連続 5 回では live を保持、6 回目で個別解除
    *lock(&mode) = "login_required".to_string();
    let t_blk = t0 + Duration::from_secs(121);
    for step in 0..5 {
        core.wake_manual();
        let step_t = t_blk + Duration::from_secs(120 * step);
        let step_ms = now_ms + 120_000 * (step as i64 + 1);
        let c = core.resolve_once(step_t, step_ms).await;
        assert_eq!(c, 0);
        let item = &db
            .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
            .unwrap()[0];
        assert_eq!(item.broadcast_state.as_deref(), Some("live"));
    }
    core.wake_manual();
    let c6 = core
        .resolve_once(t_blk + Duration::from_secs(600), now_ms + 720_000)
        .await;
    assert_eq!(c6, 1);
    let cleared = &db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()[0];
    assert_eq!(cleared.broadcast_state, None);

    // 4) HTTP 429 で指数バックオフ（5分 → 10分 → 15分上限）と実応答中断・クールダウン中スキップ
    let b0 = t_blk + Duration::from_secs(1000);
    core.record_rate_limit_at(b0);
    assert!(core.is_rate_limited_at(b0 + Duration::from_secs(299)));
    assert!(!core.is_rate_limited_at(b0 + Duration::from_secs(301)));
    let hits_before = hits.load(Ordering::SeqCst);
    assert_eq!(
        core.resolve_once(b0 + Duration::from_secs(10), now_ms + 1_000_000)
            .await,
        0
    );
    assert_eq!(hits.load(Ordering::SeqCst), hits_before);

    core.record_rate_limit_at(b0);
    assert!(core.is_rate_limited_at(b0 + Duration::from_secs(599)));
    core.record_rate_limit_at(b0);
    assert!(core.is_rate_limited_at(b0 + Duration::from_secs(899)));
    core.clear_rate_limit();

    // 5) 連続 3 回通信失敗（500）でのサイクル中断と、実 HTTP 429 応答での即中断
    for i in 0..4 {
        let id = format!("brk_vid_{i:03}");
        db.feed_ingest(
            ch,
            &[crate::db::NewVideo {
                video_id: &id,
                channel_id: ch,
                channel_title: "CH",
                title: &id,
                thumbnail_url: None,
                published_at: Some("2026-11-27T07:00:00+00:00"),
                kind: "live",
            }],
            None,
            None,
        )
        .unwrap();
        db.videos_resolve_meta_tx(&ResolveMetaParams {
            video_id: &id,
            needs_published: false,
            published_at: None,
            needs_desc: true,
            description: "",
            needs_kind: true,
            resolved_kind: Some("live"),
            broadcast_state: Some("live"),
            broadcast_start_ms: Some(now_ms),
            now_ms,
        })
        .unwrap();
    }
    *lock(&mode) = "500".to_string();
    let hits_before_500 = hits.load(Ordering::SeqCst);
    core.resolve_once(b0 + Duration::from_secs(1000), now_ms + 2_000_000)
        .await;
    // 4 件中 3 件失敗した時点でブレーカーが働き、4 件目は呼ばれない
    assert_eq!(hits.load(Ordering::SeqCst) - hits_before_500, 3);

    // 実 HTTP 429 応答を 1 回受けると即中断し rate_limit 状態へ入る
    *lock(&mode) = "429".to_string();
    let hits_before_429 = hits.load(Ordering::SeqCst);
    let t_429 = b0 + Duration::from_secs(1300);
    core.resolve_once(t_429, now_ms + 2_500_000).await;
    assert_eq!(hits.load(Ordering::SeqCst) - hits_before_429, 1);
    assert!(core.is_rate_limited_at(t_429 + Duration::from_secs(299)));
    core.clear_rate_limit();

    // 6) ended 遷移で broadcast_state='ended' になること
    *lock(&mode) = "ended".to_string();
    let c_end = core
        .resolve_once(b0 + Duration::from_secs(1600), now_ms + 3_000_000)
        .await;
    assert!(c_end >= 1);
    let ended_item = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()
        .into_iter()
        .find(|i| i.video_id == "brk_vid_000")
        .unwrap();
    assert_eq!(ended_item.broadcast_state.as_deref(), Some("ended"));

    srv.abort();
}

async fn spawn_ytapi_and_shorts_mocks(
    ytapi_handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    shorts_handler: impl Fn(&str) -> (u16, Duration) + Send + Sync + 'static,
) -> (
    String,
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let yt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yt_addr = yt_listener.local_addr().unwrap();
    let yt_reqs = Arc::new(Mutex::new(Vec::new()));
    let yt_reqs_srv = Arc::clone(&yt_reqs);
    let yt_handler = Arc::new(ytapi_handler);
    let yt_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yt_listener.accept().await {
            let reqs = Arc::clone(&yt_reqs_srv);
            let handler = Arc::clone(&yt_handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut raw = Vec::new();
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                let line = text.lines().next().unwrap_or_default().to_string();
                lock(&reqs).push(line.clone());
                let (status, body) = handler(&line);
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

    let sh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sh_addr = sh_listener.local_addr().unwrap();
    let sh_handler = Arc::new(shorts_handler);
    let sh_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = sh_listener.accept().await {
            let handler = Arc::clone(&sh_handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let line = req.lines().next().unwrap_or_default().to_string();
                let (status, delay) = handler(&line);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let resp = match status {
                    200 => "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    303 => "HTTP/1.1 303 See Other\r\nLocation: /watch\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    404 => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    429 => "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    500 => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    other => format!(
                        "HTTP/1.1 {other} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (
        format!("http://{yt_addr}"),
        format!("http://{sh_addr}/shorts/"),
        yt_reqs,
        yt_srv,
        sh_srv,
    )
}

/// DB-MR-13: 未解決と FR-96 放送再確認の最大 50 件 1 バッチ統合、`+00:00` 正規化、および `JoinSet` による `shorts_probe` 並列実行を検証する。
#[tokio::test]
async fn ytapi_combined_50_batch_utc_normalization_and_parallel_shorts_probe() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1300000000000000001";
    let now_ms = 1_795_767_000_000i64;

    // FR-96 再確認対象 5 件（upcoming -> live）+ 未解決 45 件（うち 4 件を short/非short の並列 shorts_probe 対象に）
    let mut entries = Vec::new();
    let ids_ref: Vec<String> = (0..5).map(|i| format!("ref_vid_{i:03}")).collect();
    let ids_unres: Vec<String> = (0..45).map(|i| format!("unr_vid_{i:03}")).collect();
    for id in &ids_ref {
        entries.push(crate::db::NewVideo {
            video_id: id,
            channel_id: ch,
            channel_title: "CH",
            title: id,
            thumbnail_url: None,
            published_at: Some("2026-11-27T07:00:00+00:00"),
            kind: "upcoming",
        });
    }
    for id in &ids_unres {
        entries.push(crate::db::NewVideo {
            video_id: id,
            channel_id: ch,
            channel_title: "CH",
            title: id,
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        });
    }
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &entries,
        etag: None,
        last_modified: None,
    })
    .unwrap();

    for id in &ids_ref {
        db.videos_resolve_meta_tx(&ResolveMetaParams {
            video_id: id,
            needs_published: false,
            published_at: None,
            needs_desc: true,
            description: "ok",
            needs_kind: false,
            resolved_kind: None,
            broadcast_state: Some("upcoming"),
            broadcast_start_ms: Some(now_ms),
            now_ms: now_ms - 3_600_000,
        })
        .unwrap();
    }
    // 45 件中 41 件は broadcast_state を持たせ、残り 4 件（unr_vid_000..003）は通常動画として shorts_probe へ回す
    let items_json: Vec<String> = ids_ref
        .iter()
        .map(|id| {
            format!(
                r#"{{"id":"{id}","snippet":{{"title":"{id}","publishedAt":"2026-11-27T16:00:00+09:00","description":"live now","liveBroadcastContent":"live"}},"contentDetails":{{"duration":"P0D"}},"liveStreamingDetails":{{"actualStartTime":"2026-11-27T08:00:00Z"}}}}"#
            )
        })
        .chain(ids_unres.iter().enumerate().map(|(idx, id)| {
            if idx < 4 {
                format!(
                    r#"{{"id":"{id}","snippet":{{"title":"{id}","publishedAt":"2026-11-27T10:00:00Z","description":"desc {id}","liveBroadcastContent":"none"}},"contentDetails":{{"duration":"PT30S"}}}}"#
                )
            } else {
                format!(
                    r#"{{"id":"{id}","snippet":{{"title":"{id}","publishedAt":"2026-11-27T10:00:00Z","description":"desc {id}","liveBroadcastContent":"live"}},"contentDetails":{{"duration":"P0D"}},"liveStreamingDetails":{{"actualStartTime":"2026-11-27T08:00:00Z"}}}}"#
                )
            }
        }))
        .collect();
    let body = format!(r#"{{"items":[{}]}}"#, items_json.join(","));

    let (yt_base, sh_base, yt_reqs, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        move |_| (200, body.clone()),
        |line| {
            let status = if line.contains("unr_vid_000") || line.contains("unr_vid_001") {
                200
            } else {
                303
            };
            (status, Duration::from_millis(120))
        },
    )
    .await;

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyMR13_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube).with_test_shorts_base_url(sh_base);

    let started = Instant::now();
    let changed = core.resolve_once(started, now_ms).await;
    let elapsed = started.elapsed();

    assert!(changed >= 45);
    // 4 件 × 120ms = 480ms 未満（並列実行により概ね 120ms 強）
    assert!(
        elapsed < Duration::from_millis(400),
        "shorts_probe should run in parallel via JoinSet, elapsed={elapsed:?}"
    );

    let reqs = lock(&yt_reqs);
    assert_eq!(reqs.len(), 1, "expected 1 combined batch request");
    let id_part = reqs[0]
        .split("id=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    assert_eq!(
        id_part.matches("%2C").count(),
        49,
        "expected 50 IDs in 1 batch"
    );

    let feed = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 100, |_| true)
        .unwrap();
    let u0 = feed.iter().find(|i| i.video_id == "unr_vid_000").unwrap();
    let u2 = feed.iter().find(|i| i.video_id == "unr_vid_002").unwrap();
    let r0 = feed.iter().find(|i| i.video_id == "ref_vid_000").unwrap();
    assert_eq!(u0.kind, "short");
    assert_eq!(
        u0.published_at.as_deref(),
        Some("2026-11-27T10:00:00+00:00")
    );
    assert_eq!(u2.kind, "video");
    assert_eq!(r0.broadcast_state.as_deref(), Some("live"));
    assert_eq!(r0.kind, "live");

    yt_srv.abort();
    sh_srv.abort();
}

/// DB-MR-14: ガード 2 — `videos.list` HTTP 200 応答から欠落した未解決 ID に対して `meta_checked=1` / `description=""` の確定書込も毎 tick InnerTube フォールバックも行わず、`fails` 加算と `KIND_FAILED (2)` に留めることを検証する。
#[tokio::test]
async fn ytapi_guard2_omitted_unresolved_does_not_mark_checked_or_fallback() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1400000000000000001";
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "omit_unr_01",
            channel_id: ch,
            channel_title: "CH",
            title: "Deleted or Private",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let innertube_hits = Arc::new(AtomicUsize::new(0));
    let tube_hits_srv = Arc::clone(&innertube_hits);
    let tube_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tube_addr = tube_listener.local_addr().unwrap();
    let tube_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = tube_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            tube_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        }
    });

    let (yt_base, sh_base, _, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        |_| (200, r#"{"items":[]}"#.to_string()),
        |_| (303, Duration::ZERO),
    )
    .await;

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyMR14_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{tube_addr}/watch"),
        format!("http://{tube_addr}/api"),
        Duration::from_secs(2),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube).with_test_shorts_base_url(sh_base);

    let now_ms = 1_795_767_000_000i64;
    for step in 1..=FAIL_MAX {
        let changed = core
            .resolve_once(Instant::now(), now_ms + step as i64)
            .await;
        assert_eq!(changed, 0);
    }

    // InnerTube へは一度もフォールバックしない
    assert_eq!(innertube_hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        lock(&core.fails).get("omit_unr_01").copied(),
        Some(FAIL_MAX)
    );

    // meta_checked=0, description=NULL のまま残り、kind_state=KIND_FAILED (2) になる
    let still_targeted = db.meta_resolve_targets(10).unwrap();
    assert_eq!(still_targeted.len(), 1);
    assert_eq!(still_targeted[0].video_id, "omit_unr_01");
    assert!(still_targeted[0].needs_desc);

    let (meta_checked, desc, kind_state) = db.videos_test_meta_state("omit_unr_01").unwrap();
    assert_eq!(meta_checked, 0);
    assert_eq!(desc, None);
    assert_eq!(kind_state, KIND_FAILED);

    yt_srv.abort();
    sh_srv.abort();
    tube_srv.abort();
}

/// DB-MR-15: ガード 3 — `videos.list` HTTP 200 から連続欠落した `FR-96` 再確認対象（`live` と `upcoming` 双方）が 3 回連続欠落後に `broadcast_state = None` へ解除されることを検証する。
#[tokio::test]
async fn ytapi_guard3_missing_broadcast_clears_both_live_and_upcoming_after_threshold() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1500000000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[
            crate::db::NewVideo {
                video_id: "miss_live01",
                channel_id: ch,
                channel_title: "CH",
                title: "Missing Live",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "live",
            },
            crate::db::NewVideo {
                video_id: "miss_up__01",
                channel_id: ch,
                channel_title: "CH",
                title: "Missing Upcoming",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "upcoming",
            },
        ],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    for (id, state) in [("miss_live01", "live"), ("miss_up__01", "upcoming")] {
        db.videos_resolve_meta_tx(&ResolveMetaParams {
            video_id: id,
            needs_published: false,
            published_at: None,
            needs_desc: true,
            description: "desc",
            needs_kind: false,
            resolved_kind: None,
            broadcast_state: Some(state),
            broadcast_start_ms: Some(now_ms),
            now_ms: now_ms - 3_600_000,
        })
        .unwrap();
    }

    let (yt_base, sh_base, _, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        |_| (200, r#"{"items":[]}"#.to_string()),
        |_| (303, Duration::ZERO),
    )
    .await;
    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyMR15_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube).with_test_shorts_base_url(sh_base);

    let t0 = Instant::now();
    // 1 回目・2 回目の欠落では broadcast_state を維持
    for step in 0..2 {
        core.wake_manual();
        let c = core
            .resolve_once(
                t0 + Duration::from_secs(120 * step),
                now_ms + 120_000 * (step as i64 + 1),
            )
            .await;
        assert_eq!(c, 0);
        let rows = db
            .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
            .unwrap();
        assert_eq!(
            rows.iter()
                .find(|r| r.video_id == "miss_live01")
                .unwrap()
                .broadcast_state
                .as_deref(),
            Some("live")
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.video_id == "miss_up__01")
                .unwrap()
                .broadcast_state
                .as_deref(),
            Some("upcoming")
        );
    }

    // 3 回目の連続欠落で live / upcoming ともに None へ解除
    core.wake_manual();
    let c3 = core
        .resolve_once(t0 + Duration::from_secs(240), now_ms + 360_000)
        .await;
    assert_eq!(c3, 2);
    let rows = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.video_id == "miss_live01")
            .unwrap()
            .broadcast_state,
        None
    );
    assert_eq!(
        rows.iter()
            .find(|r| r.video_id == "miss_up__01")
            .unwrap()
            .broadcast_state,
        None
    );

    yt_srv.abort();
    sh_srv.abort();
}

/// DB-MR-16: ガード 4（`actualEndTime` 後の再確認・解決で既存 `premiere` を `live` へ上書きしないこと）と `ytapi` クォータ・エラー時の InnerTube フォールバックを検証する。
#[tokio::test]
async fn ytapi_guard4_preserves_premiere_and_falls_back_on_quota_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1600000000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[
            crate::db::NewVideo {
                video_id: "prem_ref_01",
                channel_id: ch,
                channel_title: "CH",
                title: "Premiere Refresh",
                thumbnail_url: None,
                published_at: Some("2026-11-27T07:00:00+00:00"),
                kind: "premiere",
            },
            crate::db::NewVideo {
                video_id: "prem_res_01",
                channel_id: ch,
                channel_title: "CH",
                title: "Premiere Resolve",
                thumbnail_url: None,
                published_at: None,
                kind: "premiere",
            },
        ],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    db.videos_resolve_meta_tx(&ResolveMetaParams {
        video_id: "prem_ref_01",
        needs_published: false,
        published_at: None,
        needs_desc: true,
        description: "ok",
        needs_kind: false,
        resolved_kind: None,
        broadcast_state: Some("live"),
        broadcast_start_ms: Some(now_ms),
        now_ms: now_ms - 3_600_000,
    })
    .unwrap();

    let ended_body = r#"{
        "items": [
            {
                "id": "prem_ref_01",
                "snippet": {"title": "Premiere Refresh", "liveBroadcastContent": "none"},
                "contentDetails": {"duration": "PT5M"},
                "liveStreamingDetails": {
                    "actualStartTime": "2026-11-27T08:00:00Z",
                    "actualEndTime": "2026-11-27T08:05:00Z"
                }
            },
            {
                "id": "prem_res_01",
                "snippet": {"title": "Premiere Resolve", "publishedAt": "2026-11-27T08:00:00Z", "description": "prem desc", "liveBroadcastContent": "none"},
                "contentDetails": {"duration": "PT5M"},
                "liveStreamingDetails": {
                    "actualStartTime": "2026-11-27T08:00:00Z",
                    "actualEndTime": "2026-11-27T08:05:00Z"
                }
            }
        ]
    }"#
    .to_string();

    let call_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_idx_srv = Arc::clone(&call_idx);
    let (yt_base, sh_base, _, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        move |_| {
            if call_idx_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                (200, ended_body.clone())
            } else {
                (
                    403,
                    r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
                )
            }
        },
        |_| (303, Duration::ZERO),
    )
    .await;

    let tube_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tube_addr = tube_listener.local_addr().unwrap();
    let tube_srv = tokio::spawn(async move {
        let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
        while let Ok((mut stream, _)) = tube_listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.starts_with("GET ") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                )
            } else {
                let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"fb_unr_0001","isLiveContent":false,"shortDescription":"from innertube"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T09:00:00+00:00"}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyMR16_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{tube_addr}/watch"),
        format!("http://{tube_addr}/api"),
        Duration::from_secs(5),
    ));
    let core =
        ResolverCore::new(db.clone(), ytapi.clone(), tube).with_test_shorts_base_url(sh_base);

    // 1) actualEndTime 応答でも premiere のまま保持される
    let c1 = core.resolve_once(Instant::now(), now_ms).await;
    assert!(c1 >= 2);
    let feed = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    let ref_item = feed.iter().find(|r| r.video_id == "prem_ref_01").unwrap();
    let res_item = feed.iter().find(|r| r.video_id == "prem_res_01").unwrap();
    assert_eq!(ref_item.kind, "premiere");
    assert_eq!(ref_item.broadcast_state.as_deref(), Some("ended"));
    assert_eq!(res_item.kind, "premiere");
    assert_eq!(res_item.broadcast_state.as_deref(), Some("ended"));

    // 2) ytapi が 403 quotaExceeded を返したら InnerTube へ透過フォールバックする
    db.feed_ingest(
        ch,
        &[crate::db::NewVideo {
            video_id: "fb_unr_0001",
            channel_id: ch,
            channel_title: "CH",
            title: "Fallback Target",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        None,
        None,
    )
    .unwrap();
    let c2 = core.resolve_once(Instant::now(), now_ms + 10_000).await;
    assert!(c2 >= 1);
    assert!(!ytapi.can_use(QuotaBucket::Shared));
    let fb = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()
        .into_iter()
        .find(|r| r.video_id == "fb_unr_0001")
        .unwrap();
    assert_eq!(
        fb.published_at.as_deref(),
        Some("2026-11-27T09:00:00+00:00")
    );

    yt_srv.abort();
    sh_srv.abort();
    tube_srv.abort();
}

/// ガード 3: `ytapi` 欠落（3 回）と `InnerTube` 制限応答（6 回）の連続カウンタを分離し、
/// 経路が切り替わったときに前経路のカウントを引き継がないことを検証する。
#[tokio::test]
async fn ytapi_guard3_separates_ytapi_missing_and_innertube_blocked_streaks() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1700000000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[
            crate::db::NewVideo {
                video_id: "mix_live_01",
                channel_id: ch,
                channel_title: "CH",
                title: "Mixed Live 1",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "live",
            },
            crate::db::NewVideo {
                video_id: "mix_live_02",
                channel_id: ch,
                channel_title: "CH",
                title: "Mixed Live 2",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "live",
            },
        ],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    for id in ["mix_live_01", "mix_live_02"] {
        db.videos_resolve_meta_tx(&ResolveMetaParams {
            video_id: id,
            needs_published: false,
            published_at: None,
            needs_desc: true,
            description: "desc",
            needs_kind: false,
            resolved_kind: None,
            broadcast_state: Some("live"),
            broadcast_start_ms: Some(now_ms),
            now_ms: now_ms - 3_600_000,
        })
        .unwrap();
    }

    let yt_mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let yt_mode_srv = Arc::clone(&yt_mode);
    let (yt_base, sh_base, _, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        move |_| {
            if yt_mode_srv.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                (
                    403,
                    r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
                )
            } else {
                (200, r#"{"items":[]}"#.to_string())
            }
        },
        |_| (303, Duration::ZERO),
    )
    .await;

    let tube_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tube_addr = tube_listener.local_addr().unwrap();
    let tube_srv = tokio::spawn(async move {
        let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
        while let Ok((mut stream, _)) = tube_listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.starts_with("GET ") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                )
            } else {
                let body = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED"}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyMIX_17".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{tube_addr}/watch"),
        format!("http://{tube_addr}/api"),
        Duration::from_secs(2),
    ));
    let core =
        ResolverCore::new(db.clone(), ytapi.clone(), tube).with_test_shorts_base_url(sh_base);

    // 1) 経路横断 1: InnerTube 制限応答 2 回 → ytapi 復帰後の欠落 1 回目で消えず、3 回目で消える
    let t0 = Instant::now();
    // 先に ytapi を 403 quotaExceeded にして InnerTube 経路へ落とす（2 巡）
    ytapi.on_key_changed(Some("AIzaSyMIX_17_A"));
    core.wake_manual();
    assert_eq!(core.resolve_once(t0, now_ms).await, 0);
    // クォータ遮断中に InnerTube で 2 回目の LOGIN_REQUIRED を記録
    core.wake_manual();
    assert_eq!(
        core.resolve_once(t0 + Duration::from_secs(120), now_ms + 120_000)
            .await,
        0
    );

    // API キー変更で ytapi 復帰（200 items:[]）。1 回目・2 回目は維持され、3 回目で解除される
    yt_mode.store(1, std::sync::atomic::Ordering::SeqCst);
    ytapi.on_key_changed(Some("AIzaSyMIX_17_B"));
    for step in 1..=2 {
        core.wake_manual();
        let c = core
            .resolve_once(
                t0 + Duration::from_secs(120 * (step + 1)),
                now_ms + 120_000 * (step as i64 + 1),
            )
            .await;
        assert_eq!(c, 0, "ytapi omission #{step} should not clear live state");
        let feed = db
            .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
            .unwrap();
        assert_eq!(
            feed.iter()
                .find(|r| r.video_id == "mix_live_01")
                .unwrap()
                .broadcast_state
                .as_deref(),
            Some("live")
        );
    }
    core.wake_manual();
    assert_eq!(
        core.resolve_once(t0 + Duration::from_secs(480), now_ms + 480_000)
            .await,
        2
    );
    let feed_after = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    assert_eq!(
        feed_after
            .iter()
            .find(|r| r.video_id == "mix_live_01")
            .unwrap()
            .broadcast_state,
        None
    );

    // 2) 経路横断 2: ytapi 欠落 2 回 → InnerTube 制限応答へ切り替えても 6 回必要（合計 3 で消えない）
    let t1 = t0 + Duration::from_secs(600);
    let m1 = now_ms + 600_000;
    for step in 0..2 {
        core.wake_manual();
        assert_eq!(
            core.resolve_once(
                t1 + Duration::from_secs(120 * step),
                m1 + 120_000 * step as i64
            )
            .await,
            0
        );
    }
    // ここで mix_live_02 だけ復活させ、InnerTube 制限応答が 6 回必要であることを確認
    db.videos_apply_broadcast_refresh(
        "mix_live_02",
        Some("live"),
        Some("live"),
        Some(m1),
        m1 + 250_000,
        false,
    )
    .unwrap();
    // ytapi 欠落 2 回を積む
    for step in 0..2 {
        core.wake_manual();
        assert_eq!(
            core.resolve_once(
                t1 + Duration::from_secs(360 + 120 * step),
                m1 + 360_000 + 120_000 * step as i64
            )
            .await,
            0
        );
    }
    // InnerTube へ切替：1〜5 回目は維持、6 回目で解除
    yt_mode.store(0, std::sync::atomic::Ordering::SeqCst);
    ytapi.on_key_changed(Some("AIzaSyMIX_17_C"));
    for step in 0..5 {
        core.wake_manual();
        let c = core
            .resolve_once(
                t1 + Duration::from_secs(600 + 120 * step),
                m1 + 600_000 + 120_000 * step as i64,
            )
            .await;
        assert_eq!(
            c, 0,
            "InnerTube blocked #{step} should not clear before threshold 6"
        );
    }
    core.wake_manual();
    assert_eq!(
        core.resolve_once(t1 + Duration::from_secs(1200), m1 + 1_200_000)
            .await,
        1
    );

    yt_srv.abort();
    sh_srv.abort();
    tube_srv.abort();
}

/// Shorts 判定だけが連続失敗する場合に `ytapi` 成功だけで `fails` を消さず、
/// `FAIL_MAX (5)` 回で選出から外れることを検証する。
#[tokio::test]
async fn ytapi_shorts_probe_repeated_failure_reaches_fail_max() {
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCmr1800000000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "sh_fail_001",
            channel_id: ch,
            channel_title: "CH",
            title: "Shorts Fail",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let (yt_base, _, yt_reqs, yt_srv, sh_srv_unused) = spawn_ytapi_and_shorts_mocks(
        |_| {
            (
                200,
                r#"{"items":[{"id":"sh_fail_001","snippet":{"title":"Shorts Fail","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}}]}"#.to_string(),
            )
        },
        |_| (303, Duration::ZERO),
    )
    .await;
    sh_srv_unused.abort();

    // 接続即切断で HEAD /shorts/sh_fail_001 を毎回エラーにする
    let bad_sh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_sh_addr = bad_sh_listener.local_addr().unwrap();
    let bad_sh_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = bad_sh_listener.accept().await {
            drop(stream);
        }
    });

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSySH_FAIL_18".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube)
        .with_test_shorts_base_url(format!("http://{bad_sh_addr}/shorts/"));

    for step in 1..=FAIL_MAX {
        let _ = core
            .resolve_once(Instant::now(), now_ms + step as i64 * 1000)
            .await;
        assert_eq!(
            lock(&core.fails).get("sh_fail_001").copied(),
            Some(step),
            "fails should reach {step} even though videos.list succeeded"
        );
    }

    // FAIL_MAX 到達後は選出から外れ、以降の tick では videos.list を呼ばない
    let reqs_before = yt_reqs.lock().unwrap().len();
    let c_after = core
        .resolve_once(Instant::now(), now_ms + (FAIL_MAX as i64 + 1) * 1000)
        .await;
    assert_eq!(c_after, 0);
    assert_eq!(yt_reqs.lock().unwrap().len(), reqs_before);

    yt_srv.abort();
    bad_sh_srv.abort();
}

/// P2A-05: `MetaResolver` の 0 件無期限待機、0→1 件追加での即時起床、および上限スリープ（15 分）到達を決定論的に検証する。
#[tokio::test(start_paused = true)]
async fn p2a_05_meta_resolver_idle_wake_and_max_sleep_cap() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let resolver = MetaResolver::new_test_no_net(db.clone(), ytapi, tube);
    let shutdown = ShutdownToken::new();
    let handle = tokio::spawn(resolver.clone().run(shutdown.clone()));

    // 初回周回を完了させ、0 件無期限待機へ入らせる
    tokio::task::yield_now().await;
    assert_eq!(resolver.test_wake_count.load(Ordering::SeqCst), 0);
    assert_eq!(resolver.test_cycle_count.load(Ordering::SeqCst), 1);

    // 0 件時は 2 時間進めても 1 回も起床しない
    tokio::time::advance(Duration::from_secs(2 * 3600)).await;
    tokio::task::yield_now().await;
    assert_eq!(resolver.test_wake_count.load(Ordering::SeqCst), 0);

    // 0 件 -> 1 件追加（24 時間超の upcoming 放送行: 次回再確認 6 時間後 > MAX_SLEEP 15 分）
    let ch = "UCp2a050000000000000001";
    let now_ms = epoch_ms();
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "p2a_mr_0001",
            channel_id: ch,
            channel_title: "CH",
            title: "Far Upcoming",
            thumbnail_url: None,
            published_at: Some("2026-11-27T08:00:00+00:00"),
            kind: "upcoming",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    // メタ解決済み（kind_state=1, description=""）かつ broadcast_state='upcoming'・checked=now・start=48h後（24h超なので6時間間隔）
    db.videos_resolve_meta_tx(&ResolveMetaParams {
        video_id: "p2a_mr_0001",
        needs_published: false,
        published_at: None,
        needs_desc: true,
        description: "",
        needs_kind: true,
        resolved_kind: Some("upcoming"),
        broadcast_state: Some("upcoming"),
        broadcast_start_ms: Some(now_ms + 48 * 3_600_000),
        now_ms,
    })
    .unwrap();

    // wake_now() で即時起床する
    resolver.wake_now();
    tokio::task::yield_now().await;
    assert_eq!(resolver.test_wake_count.load(Ordering::SeqCst), 1);
    assert_eq!(resolver.test_cycle_count.load(Ordering::SeqCst), 2);

    // 次回待機は 6 時間後だが MAX_SLEEP（15 分）で上限キャップされる
    // 14 分 59 秒時点ではまだ起床しない
    tokio::time::advance(MAX_SLEEP - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(resolver.test_wake_count.load(Ordering::SeqCst), 1);

    // 残り 1 秒進めて上限 15 分に到達すると起床する
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(resolver.test_wake_count.load(Ordering::SeqCst), 2);

    shutdown.cancel();
    handle.await.unwrap();
}

/// B-6 回帰テスト: Shorts 判定で `200` は short、`3xx`/`404` のみ非 short 確定 (`KIND_RESOLVED`)、
/// `429`/`5xx` は一時失敗 (`KIND_FAILED`, `fails` 加算) とし、429 受信時は `record_rate_limit_at` クールダウンへ
/// 連動することを `probe_shorts_parallel`（ytapi 経路）および `shorts_probe`（InnerTube 経路）双方で検証する。
#[tokio::test]
async fn shorts_probe_429_and_5xx_are_transient_not_resolved_and_429_triggers_cooldown() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCb6test000000000000001";
    let now_ms = 1_795_767_000_000i64;
    let videos = [
        ("sh_200_001", "Short 200"),
        ("sh_303_001", "NotShort 303"),
        ("sh_404_001", "NotShort 404"),
        ("sh_500_001", "Err 500"),
        ("sh_429_001", "Err 429"),
    ];
    let entries: Vec<crate::db::NewVideo<'_>> = videos
        .iter()
        .map(|(id, title)| crate::db::NewVideo {
            video_id: id,
            channel_id: ch,
            channel_title: "CH",
            title,
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        })
        .collect();
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &entries,
        etag: None,
        last_modified: None,
    })
    .unwrap();

    // 1) probe_shorts_parallel 経路 (ytapi)
    let (yt_base, sh_base, _, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        |_| {
            (
                200,
                r#"{"items":[
                    {"id":"sh_200_001","snippet":{"title":"Short 200","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}},
                    {"id":"sh_303_001","snippet":{"title":"NotShort 303","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}},
                    {"id":"sh_404_001","snippet":{"title":"NotShort 404","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}},
                    {"id":"sh_500_001","snippet":{"title":"Err 500","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}},
                    {"id":"sh_429_001","snippet":{"title":"Err 429","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}}
                ]}"#.to_string(),
            )
        },
        |line| {
            let status = if line.contains("sh_200_001") {
                200
            } else if line.contains("sh_303_001") {
                303
            } else if line.contains("sh_404_001") {
                404
            } else if line.contains("sh_500_001") {
                500
            } else if line.contains("sh_429_001") {
                429
            } else {
                404
            };
            (status, Duration::ZERO)
        },
    )
    .await;

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyB6_TEST".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube).with_test_shorts_base_url(sh_base);
    let t0 = Instant::now();
    let changed = core.resolve_once(t0, now_ms).await;
    assert!(changed >= 1);
    assert!(core.is_rate_limited_at(t0 + Duration::from_secs(299)));

    let feed_items = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 20, |_| true)
        .unwrap();
    let kind_state_of = |vid: &str| -> (String, i64) {
        let kind = feed_items
            .iter()
            .find(|i| i.video_id == vid)
            .unwrap()
            .kind
            .clone();
        let (_, _, kind_state) = db.videos_test_meta_state(vid).unwrap();
        (kind, kind_state)
    };
    assert_eq!(
        kind_state_of("sh_200_001"),
        ("short".to_string(), KIND_RESOLVED)
    );
    assert_eq!(
        kind_state_of("sh_303_001"),
        ("video".to_string(), KIND_RESOLVED)
    );
    assert_eq!(
        kind_state_of("sh_404_001"),
        ("video".to_string(), KIND_RESOLVED)
    );
    assert_eq!(
        kind_state_of("sh_500_001"),
        ("video".to_string(), KIND_FAILED)
    );
    assert_eq!(
        kind_state_of("sh_429_001"),
        ("video".to_string(), KIND_FAILED)
    );
    assert_eq!(lock(&core.fails).get("sh_500_001").copied(), Some(1));
    assert_eq!(lock(&core.fails).get("sh_429_001").copied(), Some(1));
    assert!(!lock(&core.fails).contains_key("sh_303_001"));
    assert!(!lock(&core.fails).contains_key("sh_404_001"));

    yt_srv.abort();
    sh_srv.abort();

    // 2) InnerTube 経路 (shorts_probe -> 429 で rate_limit 連動 + KIND_FAILED + fails 加算)
    let db2 = Db::connect_in_memory().unwrap();
    db2.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "sh_it_429",
            channel_id: ch,
            channel_title: "CH",
            title: "IT Shorts 429",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let it_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let it_addr = it_listener.local_addr().unwrap();
    let it_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = it_listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /watch") {
                r#"<html>"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"1.0","VISITOR_DATA":"v1"</html>"#
            } else {
                r#"{"videoDetails":{"shortDescription":"ok"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T10:00:00Z"}}}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let sh429_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sh429_addr = sh429_listener.local_addr().unwrap();
    let sh429_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = sh429_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });

    let tube2 = Arc::new(InnerTube::with_test_urls(
        format!("http://{it_addr}/watch"),
        format!("http://{it_addr}/api"),
        Duration::from_secs(2),
    ));
    let core2 = ResolverCore::new(db2.clone(), Arc::new(YtApi::new(None)), tube2)
        .with_test_shorts_base_url(format!("http://{sh429_addr}/shorts/"));
    let t1 = Instant::now();
    let changed2 = core2.resolve_once(t1, now_ms).await;
    assert_eq!(changed2, 1);
    assert!(core2.is_rate_limited_at(t1 + Duration::from_secs(299)));
    assert_eq!(lock(&core2.fails).get("sh_it_429").copied(), Some(1));
    let (_, _, ks) = db2.videos_test_meta_state("sh_it_429").unwrap();
    assert_eq!(ks, KIND_FAILED);

    it_srv.abort();
    sh429_srv.abort();
}

/// PR #342 指摘回帰テスト: `ytapi` 経路で Shorts 429 受信後のクールダウン中は
/// `needs_kind` のみ未解決の行に対して `videos.list` と `/shorts/` を再試行せず、
/// `next_sleep_duration` も解除時刻まで待機し、新着行の `published_at`/`description` は解決しつつ
/// `/shorts/` をスキップし、クールダウン明けの確定応答で `rate_limit_streak` を解除する。
#[tokio::test]
async fn ytapi_shorts_429_skips_cooldown_retries_defers_new_shorts_and_clears_after_recovery() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCrltest000000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "v_rl_001",
            channel_id: ch,
            channel_title: "CH",
            title: "RL Video 1",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let sh_calls = Arc::new(AtomicUsize::new(0));
    let sh_calls_srv = Arc::clone(&sh_calls);
    let sh_allow_ok = Arc::new(AtomicBool::new(false));
    let sh_allow_ok_srv = Arc::clone(&sh_allow_ok);

    let (yt_base, sh_base, yt_reqs, yt_srv, sh_srv) = spawn_ytapi_and_shorts_mocks(
        |_| {
            (
                200,
                r#"{"items":[
                    {"id":"v_rl_001","snippet":{"title":"RL Video 1","publishedAt":"2026-11-27T10:00:00Z","description":"desc1","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}},
                    {"id":"v_rl_new","snippet":{"title":"RL Video New","publishedAt":"2026-11-27T11:00:00Z","description":"desc2","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT45S"}}
                ]}"#.to_string(),
            )
        },
        move |_| {
            sh_calls_srv.fetch_add(1, Ordering::SeqCst);
            let status = if sh_allow_ok_srv.load(Ordering::SeqCst) {
                303
            } else {
                429
            };
            (status, Duration::ZERO)
        },
    )
    .await;

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyRL_TEST".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let core = ResolverCore::new(db.clone(), ytapi, tube).with_test_shorts_base_url(sh_base);

    let t0 = Instant::now();
    // 1) 初回: ytapi でメタ解決 + /shorts/ が 429 を返しクールダウン発動
    assert_eq!(core.resolve_once(t0, now_ms).await, 1);
    assert_eq!(lock(&yt_reqs).len(), 1);
    assert_eq!(sh_calls.load(Ordering::SeqCst), 1);
    assert!(core.is_rate_limited_at(t0 + Duration::from_secs(299)));

    // 2) クールダウン中に needs_kind のみ残存 -> next_sleep_duration は残余時間 (> TICK) を返す
    let wait = core
        .next_sleep_duration(t0 + Duration::from_secs(10), now_ms)
        .unwrap();
    assert!(
        wait > Duration::from_secs(280) && wait <= Duration::from_secs(300),
        "unexpected sleep during shorts 429 cooldown: {wait:?}"
    );

    // 3) クールダウン内の 2 回目 resolve_once は videos.list も /shorts/ も呼ばない
    assert_eq!(
        core.resolve_once(t0 + Duration::from_secs(60), now_ms)
            .await,
        0
    );
    assert_eq!(lock(&yt_reqs).len(), 1);
    assert_eq!(sh_calls.load(Ordering::SeqCst), 1);

    // 4) クールダウン中に新着行を追加 -> published_at/description は ytapi で解決し /shorts/ はスキップ
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "v_rl_new",
            channel_id: ch,
            channel_title: "CH",
            title: "RL Video New",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    assert_eq!(
        core.next_sleep_duration(t0 + Duration::from_secs(60), now_ms),
        Some(TICK)
    );
    assert_eq!(
        core.resolve_once(t0 + Duration::from_secs(60), now_ms)
            .await,
        1
    );
    {
        let reqs = lock(&yt_reqs);
        assert_eq!(reqs.len(), 2);
        assert!(reqs[1].contains("v_rl_new"));
        assert!(!reqs[1].contains("v_rl_001"));
    }
    assert_eq!(sh_calls.load(Ordering::SeqCst), 1);

    // 5) クールダウン明けに確定応答 (303) を返すと両方確定し、rate_limit_streak が 0 へ戻る
    sh_allow_ok.store(true, Ordering::SeqCst);
    let t_after = t0 + Duration::from_secs(301);
    assert_eq!(core.resolve_once(t_after, now_ms).await, 0);
    assert_eq!(lock(&yt_reqs).len(), 3);
    assert_eq!(sh_calls.load(Ordering::SeqCst), 3);
    assert!(!core.is_rate_limited_at(t_after));
    assert_eq!(*lock(&core.rate_limit_streak), 0);
    assert_eq!(
        db.videos_test_meta_state("v_rl_001").unwrap().2,
        KIND_RESOLVED
    );
    assert_eq!(
        db.videos_test_meta_state("v_rl_new").unwrap().2,
        KIND_RESOLVED
    );

    yt_srv.abort();
    sh_srv.abort();
}

/// PR #342 指摘回帰テスト: InnerTube 経路の `resolve_one` で `videos_resolve_meta_tx` コミット後に
/// `shorts_probe` が 500 で失敗しても確定済み `changed` が破棄されず `resolve_once` が 1 を返す。
#[tokio::test]
async fn innertube_resolve_one_preserves_changed_when_shorts_probe_fails() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCit500test0000000000001";
    let now_ms = 1_795_767_000_000i64;
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "sh_it_500",
            channel_id: ch,
            channel_title: "CH",
            title: "IT Shorts 500",
            thumbnail_url: None,
            published_at: None,
            kind: "video",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let it_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let it_addr = it_listener.local_addr().unwrap();
    let it_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = it_listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /watch") {
                r#"<html>"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"1.0","VISITOR_DATA":"v1"</html>"#
            } else {
                r#"{"videoDetails":{"shortDescription":"ok"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T10:00:00Z"}}}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let sh500_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sh500_addr = sh500_listener.local_addr().unwrap();
    let sh500_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = sh500_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });

    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{it_addr}/watch"),
        format!("http://{it_addr}/api"),
        Duration::from_secs(2),
    ));
    let core = ResolverCore::new(db.clone(), Arc::new(YtApi::new(None)), tube)
        .with_test_shorts_base_url(format!("http://{sh500_addr}/shorts/"));
    let t0 = Instant::now();
    assert_eq!(core.resolve_once(t0, now_ms).await, 1);
    assert_eq!(lock(&core.fails).get("sh_it_500").copied(), Some(1));
    let (meta_checked, desc, ks) = db.videos_test_meta_state("sh_it_500").unwrap();
    assert_eq!(meta_checked, 1);
    assert_eq!(desc.as_deref(), Some("ok"));
    assert_eq!(ks, KIND_FAILED);
    let feed_items = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    let item = feed_items
        .iter()
        .find(|i| i.video_id == "sh_it_500")
        .unwrap();
    assert_eq!(
        item.published_at.as_deref(),
        Some("2026-11-27T10:00:00+00:00")
    );

    it_srv.abort();
    sh500_srv.abort();
}
