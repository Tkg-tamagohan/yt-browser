use super::*;

fn status(
    is_live_now: Option<bool>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    scheduled: Option<i64>,
    has_details: bool,
    is_upcoming: bool,
) -> BroadcastStatus {
    BroadcastStatus {
        is_live_now,
        start_ms,
        end_ms,
        scheduled_start_ms: scheduled,
        has_details,
        is_upcoming,
    }
}

/// FR-44/BT: 放送状態の分類。優先順位は放送中 > 終了済み > 開始前 > 非放送。
#[test]
fn classify_broadcast_states() {
    // 予約配信のロビー（実応答形: isLiveNow:false＋startTimestamp）
    assert_eq!(
        classify_broadcast(&status(Some(false), Some(1000), None, None, true, true)),
        WaitBroadcast::Upcoming {
            scheduled_ms: Some(1000)
        }
    );
    // scheduledStartTimestamp があれば優先（未観測フィールド）
    assert_eq!(
        classify_broadcast(&status(
            Some(false),
            Some(1000),
            None,
            Some(2000),
            true,
            true
        )),
        WaitBroadcast::Upcoming {
            scheduled_ms: Some(2000)
        }
    );
    // isUpcoming だけでも開始前（liveBroadcastDetails を持たない予定形）
    assert_eq!(
        classify_broadcast(&status(None, None, None, None, false, true)),
        WaitBroadcast::Upcoming { scheduled_ms: None }
    );
    // 放送中
    assert_eq!(
        classify_broadcast(&status(Some(true), Some(500), None, None, true, false)),
        WaitBroadcast::Live
    );
    // isLiveNow:true と endTimestamp の矛盾形は放送中優先
    assert_eq!(
        classify_broadcast(&status(Some(true), Some(500), Some(900), None, true, false)),
        WaitBroadcast::Live
    );
    // 終了済み
    assert_eq!(
        classify_broadcast(&status(
            Some(false),
            Some(500),
            Some(900),
            None,
            true,
            false
        )),
        WaitBroadcast::Ended
    );
    // 詳細無し・非 upcoming は通常動画
    assert_eq!(
        classify_broadcast(&status(None, None, None, None, false, false)),
        WaitBroadcast::NotBroadcast
    );
}

/// FR-44/BT: ポーリング間隔。直前窓内は短間隔、それ以外は 60 秒。
#[test]
fn next_poll_ms_windows() {
    let start = 1_000_000i64;
    // 予定無しは定間隔
    assert_eq!(next_poll_ms(0, None), POLL_BASE_MS);
    // 窓の手前は定間隔
    assert_eq!(
        next_poll_ms(start - NEAR_BEFORE_MS - 1, Some(start)),
        POLL_BASE_MS
    );
    // 直前窓内（手前側・開始時刻・後側）と境界は短間隔
    assert_eq!(
        next_poll_ms(start - NEAR_BEFORE_MS, Some(start)),
        POLL_SHORT_MS
    );
    assert_eq!(next_poll_ms(start, Some(start)), POLL_SHORT_MS);
    assert_eq!(
        next_poll_ms(start + NEAR_AFTER_MS, Some(start)),
        POLL_SHORT_MS
    );
    // 窓を過ぎると定間隔へ戻る（遅延開始は定間隔で追い続ける）
    assert_eq!(
        next_poll_ms(start + NEAR_AFTER_MS + 1, Some(start)),
        POLL_BASE_MS
    );
}

/// FR-44/BT: 24 時間超過の自動解除。予定無しは登録時刻起点（暫定）。
#[test]
fn is_expired_deadline() {
    let start = 1_000_000i64;
    let registered = 500i64;
    assert!(!is_expired(start + EXPIRY_MS, Some(start), registered));
    assert!(is_expired(start + EXPIRY_MS + 1, Some(start), registered));
    // 予定無しは登録時刻を起点にする
    assert!(!is_expired(registered + EXPIRY_MS, None, registered));
    assert!(is_expired(registered + EXPIRY_MS + 1, None, registered));
}

/// FR-44/BT(3): `live_wait.action` の受理集合。未設定・その他は play。
#[test]
fn wait_action_parsing() {
    assert_eq!(wait_action_of(None), WaitAction::Play);
    assert_eq!(
        wait_action_of(Some("notify".to_string())),
        WaitAction::Notify
    );
    assert_eq!(wait_action_of(Some("play".to_string())), WaitAction::Play);
    assert_eq!(wait_action_of(Some("bogus".to_string())), WaitAction::Play);
    assert_eq!(wait_action_of(Some("".to_string())), WaitAction::Play);
}

/// DB-LW-07: FR-96/EB — `sync_feed_from_snapshot` による相乗り更新、
/// `ingested = 0`・未登録動画の抑止、およびボット判定応答での状態保護を検証する。
#[test]
fn sync_feed_from_snapshot_respects_ingested_and_bot_guard() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UClw0000000000000000001";
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "lw_ingested",
            channel_id: ch,
            channel_title: "CH",
            title: "Stream",
            thumbnail_url: None,
            published_at: Some("2026-11-27T08:00:00+00:00"),
            kind: "upcoming",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    db.favorite_add(&crate::model::VideoRef {
        video_id: "lw_placehld".to_string(),
        title: "Placeholder".to_string(),
        channel_id: Some(ch.to_string()),
        channel_title: Some("CH".to_string()),
        thumbnail_url: None,
    })
    .unwrap();

    let live_snap = MetaSnapshot {
        published_at: None,
        broadcast: BroadcastStatus {
            is_live_now: Some(true),
            start_ms: Some(1_795_767_000_000),
            end_ms: None,
            scheduled_start_ms: None,
            has_details: true,
            is_upcoming: false,
        },
        is_live_content: Some(true),
        playability: Some("OK".to_string()),
        description: String::new(),
    };

    // ingested=1 は更新され true
    assert!(sync_feed_from_snapshot(&db, "lw_ingested", &live_snap, 100));
    let item = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()
        .into_iter()
        .find(|i| i.video_id == "lw_ingested")
        .unwrap();
    assert_eq!(item.broadcast_state.as_deref(), Some("live"));
    assert_eq!(item.broadcast_start_ms, Some(1_795_767_000_000));

    // ingested=0 や未登録動画は false（通知不要）
    assert!(!sync_feed_from_snapshot(
        &db,
        "lw_placehld",
        &live_snap,
        100
    ));
    assert!(!sync_feed_from_snapshot(
        &db,
        "lw_unknown_",
        &live_snap,
        100
    ));

    // ボット判定応答（LOGIN_REQUIRED かつ詳細なし）は状態を消さず false
    let bot_snap = MetaSnapshot {
        playability: Some("LOGIN_REQUIRED".to_string()),
        ..Default::default()
    };
    assert!(!sync_feed_from_snapshot(&db, "lw_ingested", &bot_snap, 200));
    let kept = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()
        .into_iter()
        .find(|i| i.video_id == "lw_ingested")
        .unwrap();
    assert_eq!(kept.broadcast_state.as_deref(), Some("live"));
}

async fn spawn_lw_ytapi_mock(
    handler: impl Fn(&str, usize) -> (u16, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let reqs_srv = Arc::clone(&reqs);
    let handler = Arc::new(handler);
    let srv = tokio::spawn(async move {
        let mut idx = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let cur_idx = idx;
            idx += 1;
            let reqs_c = Arc::clone(&reqs_srv);
            let handler_c = Arc::clone(&handler);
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
                lock(&reqs_c).push(line.clone());
                let (status, body) = handler_c(&line, cur_idx);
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
    (format!("http://{addr}"), reqs, srv)
}

/// DB-LW-08: `LiveWaitPoller::poll_due` が 50 件超の待機項目を 50 件チャンクで一括巡回し、`ingested = 1` のフィード同期および終了済みプレミアの `premiere` 保持を行うことを検証する。
#[tokio::test]
async fn poll_due_batches_50_chunks_and_syncs_ingested_feed() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UClw0800000000000000001";
    let now_ms = epoch_ms();
    db.setting_set(SETTING_LIVE_WAIT_ACTION, "notify").unwrap();

    // 55 件登録: lw_000 (ingested live), lw_001 (ingested ended premiere), lw_002..054 (upcoming)
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[
            crate::db::NewVideo {
                video_id: "lw_batch000",
                channel_id: ch,
                channel_title: "CH",
                title: "Go Live",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "upcoming",
            },
            crate::db::NewVideo {
                video_id: "lw_batch001",
                channel_id: ch,
                channel_title: "CH",
                title: "Ended Premiere",
                thumbnail_url: None,
                published_at: Some("2026-11-27T08:00:00+00:00"),
                kind: "premiere",
            },
        ],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    for i in 0..55 {
        let vid = format!("lw_batch{i:03}");
        db.live_wait_insert(&LiveWait {
            video_id: vid.clone(),
            title: vid,
            channel_id: Some(ch.to_string()),
            channel_title: Some("CH".to_string()),
            thumbnail_url: None,
            scheduled_start_ms: Some(now_ms + 3_600_000),
            registered_ms: now_ms,
        })
        .unwrap();
    }

    let (yt_base, reqs, srv) = spawn_lw_ytapi_mock(|line, _| {
        let id_q = line.split("id=").nth(1).unwrap().split(' ').next().unwrap();
        let ids: Vec<String> = id_q.split("%2C").map(|s| s.to_string()).collect();
        let items: Vec<String> = ids
            .iter()
            .map(|id| {
                if id == "lw_batch000" {
                    r#"{"id":"lw_batch000","snippet":{"title":"Go Live","liveBroadcastContent":"live"},"contentDetails":{"duration":"P0D"},"liveStreamingDetails":{"actualStartTime":"2026-11-27T10:00:00Z"}}"#.to_string()
                } else if id == "lw_batch001" {
                    r#"{"id":"lw_batch001","snippet":{"title":"Ended Premiere","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT5M"},"liveStreamingDetails":{"actualStartTime":"2026-11-27T08:00:00Z","actualEndTime":"2026-11-27T08:05:00Z"}}"#.to_string()
                } else {
                    format!(
                        r#"{{"id":"{id}","snippet":{{"title":"{id}","liveBroadcastContent":"upcoming"}},"contentDetails":{{"duration":"P0D"}},"liveStreamingDetails":{{"scheduledStartTime":"2026-11-27T12:00:00Z"}}}}"#
                    )
                }
            })
            .collect();
        (200, format!(r#"{{"items":[{}]}}"#, items.join(",")))
    })
    .await;

    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyLW08_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = LiveWaitPoller::new_test(db.clone(), ytapi, tube);
    poller.poll_due().await;

    // 55 件 -> 50 件 + 5 件の 2 チャンク
    {
        let recorded = lock(&reqs);
        assert_eq!(recorded.len(), 2);
        let c0 = recorded[0]
            .split("id=")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .matches("%2C")
            .count();
        let c1 = recorded[1]
            .split("id=")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .matches("%2C")
            .count();
        let mut counts = vec![c0 + 1, c1 + 1];
        counts.sort();
        assert_eq!(counts, vec![5, 50]);
    }

    // lw_batch000 (Live) と lw_batch001 (Ended) は待機解除され、残余 53 件が残る
    let remaining = db.live_wait_list().unwrap();
    assert_eq!(remaining.len(), 53);
    assert!(db.live_wait_get("lw_batch000").unwrap().is_none());
    assert!(db.live_wait_get("lw_batch001").unwrap().is_none());

    // ingested フィード同期と premiere 保持を検証
    let feed = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap();
    let f0 = feed.iter().find(|r| r.video_id == "lw_batch000").unwrap();
    let f1 = feed.iter().find(|r| r.video_id == "lw_batch001").unwrap();
    assert_eq!(f0.broadcast_state.as_deref(), Some("live"));
    assert_eq!(f0.kind, "live");
    assert_eq!(f1.broadcast_state.as_deref(), Some("ended"));
    assert_eq!(f1.kind, "premiere");

    srv.abort();
}

/// DB-LW-09: `videos.list` HTTP 200 応答からの単発欠落で `live_wait` 行も `videos.broadcast_state` も削除せず次回へ繰り越すことを検証する。
#[tokio::test]
async fn poll_due_preserves_live_wait_and_broadcast_state_on_single_omission() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UClw0900000000000000001";
    let now_ms = epoch_ms();
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "CH",
        thumbnail_url: None,
        category_id: None,
        entries: &[crate::db::NewVideo {
            video_id: "lw_omit_001",
            channel_id: ch,
            channel_title: "CH",
            title: "Omitted Wait",
            thumbnail_url: None,
            published_at: Some("2026-11-27T08:00:00+00:00"),
            kind: "upcoming",
        }],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    db.videos_apply_broadcast_refresh(
        "lw_omit_001",
        Some("upcoming"),
        Some("upcoming"),
        Some(now_ms + 3_600_000),
        now_ms,
        false,
    )
    .unwrap();
    db.live_wait_insert(&LiveWait {
        video_id: "lw_omit_001".to_string(),
        title: "Omitted Wait".to_string(),
        channel_id: Some(ch.to_string()),
        channel_title: Some("CH".to_string()),
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    })
    .unwrap();

    let (yt_base, _, srv) = spawn_lw_ytapi_mock(|_, _| (200, r#"{"items":[]}"#.to_string())).await;
    let ytapi = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyLW09_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = LiveWaitPoller::new_test(db.clone(), ytapi, tube);
    poller.poll_due().await;

    assert!(db.live_wait_get("lw_omit_001").unwrap().is_some());
    let item = db
        .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
        .unwrap()
        .into_iter()
        .find(|r| r.video_id == "lw_omit_001")
        .unwrap();
    assert_eq!(item.broadcast_state.as_deref(), Some("upcoming"));
    assert!(lock(&poller.sched)
        .get("lw_omit_001")
        .and_then(|s| s.next_at)
        .is_some());

    srv.abort();
}

/// DB-LW-10: `ytapi` のクォータ上限・エラー時に `InnerTube` 個別巡回へ透過フォールバックすることを検証する。
#[tokio::test]
async fn poll_due_falls_back_to_innertube_on_ytapi_quota_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let now_ms = epoch_ms();
    db.setting_set(SETTING_LIVE_WAIT_ACTION, "notify").unwrap();
    db.live_wait_insert(&LiveWait {
        video_id: "lw_fb_00001".to_string(),
        title: "Fallback Wait".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    })
    .unwrap();

    let (yt_base, _, yt_srv) = spawn_lw_ytapi_mock(|_, _| {
        (
            403,
            r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        )
    })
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
                let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"lw_fb_00001","isLiveContent":true},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true,"startTimestamp":"2026-11-27T10:00:00+00:00"}}}}"#;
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
        Some("AIzaSyLW10_KEY".to_string()),
        yt_base,
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{tube_addr}/watch"),
        format!("http://{tube_addr}/api"),
        Duration::from_secs(5),
    ));
    let poller = LiveWaitPoller::new_test(db.clone(), ytapi.clone(), tube);
    poller.poll_due().await;

    assert!(!ytapi.can_use(QuotaBucket::Shared));
    assert!(db.live_wait_get("lw_fb_00001").unwrap().is_none());

    yt_srv.abort();
    tube_srv.abort();
}

/// P2A-04: `LiveWaitPoller` の 0 件無期限待機、0→1 件追加での即時起床、および上限スリープ（5 分）到達を決定論的に検証する。
#[tokio::test(start_paused = true)]
async fn p2a_04_livewait_poller_idle_wake_and_max_sleep_cap() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = LiveWaitPoller::new_test_no_net(db.clone(), ytapi, tube);
    let shutdown = ShutdownToken::new();
    let handle = tokio::spawn(poller.clone().run(shutdown.clone()));

    // 初回周回を完了させ、0 件無期限待機へ入らせる
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 0);
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 0);

    // 0 件時は 2 時間進めても 1 回も起床しない
    tokio::time::advance(Duration::from_secs(2 * 3600)).await;
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 0);

    // 0 件 -> 1 件追加 + wake_now() で即時起床してポーリングされる
    let now_ms = epoch_ms();
    db.live_wait_insert(&LiveWait {
        video_id: "p2a_lw_0001".to_string(),
        title: "Wait Item".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    })
    .unwrap();
    poller.wake_now();
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 1);
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 1);

    // 次回予定を 20 分後（> MAX_SLEEP 5 分）に設定し、上限スリープ到達を検証する
    {
        let mut sched = lock(&poller.sched);
        sched.entry("p2a_lw_0001".to_string()).or_default().next_at =
            Some(Instant::now() + Duration::from_secs(20 * 60));
    }
    poller.wake_now();
    tokio::task::yield_now().await;
    let wakes_after_rearm = poller.test_wake_count.load(Ordering::SeqCst);

    // 4 分 59 秒時点ではまだ起床しない
    tokio::time::advance(MAX_SLEEP - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        poller.test_wake_count.load(Ordering::SeqCst),
        wakes_after_rearm
    );

    // 残り 1 秒進めて上限 5 分に到達すると起床する
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        poller.test_wake_count.load(Ordering::SeqCst),
        wakes_after_rearm + 1
    );

    shutdown.cancel();
    handle.await.unwrap();
}

/// B-10 回帰テスト: `live_wait_get` の一時 DB `Err` 時に `sched` を削除せず `next_at` を
/// `DB_RETRY_WAIT` へ先送りし、`next_sleep_duration` が 0 ビジーループにならないことを検証する。
#[tokio::test(start_paused = true)]
async fn b10_livewait_db_err_defers_next_at_and_avoids_busy_loop() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let now_ms = epoch_ms();
    let vid = "b10_lw_0001";
    db.live_wait_insert(&LiveWait {
        video_id: vid.to_string(),
        title: "Wait Item".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    })
    .unwrap();

    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = LiveWaitPoller::new_test_no_net(db, ytapi, tube);
    poller.test_fail_wait_get.store(true, Ordering::SeqCst);

    poller.poll_due().await;
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 0);
    assert!(lock(&poller.sched).contains_key(vid));
    let wait = poller
        .next_sleep_duration(Instant::now())
        .expect("wait item should still be scheduled");
    assert!(
        wait > Duration::from_secs(5) && wait <= DB_RETRY_WAIT,
        "expected deferred wait around DB_RETRY_WAIT, got {wait:?}"
    );
}

#[derive(Default)]
struct CaptureLiveWaitEvents {
    events: Mutex<Vec<Arc<AppEvent>>>,
}

impl EventSink for CaptureLiveWaitEvents {
    fn emit(&self, event: Arc<AppEvent>) {
        lock(&self.events).push(event);
    }
}

fn new_test_poller_with_events(
    db: Db,
    ytapi: Arc<YtApi>,
    tube: Arc<InnerTube>,
    events: Arc<CaptureLiveWaitEvents>,
) -> Arc<LiveWaitPoller> {
    Arc::new(LiveWaitPoller {
        db,
        events: Some(events),
        players: None,
        ytapi,
        innertube: tube,
        twitch: std::sync::OnceLock::new(),
        sched: Mutex::new(HashMap::new()),
        wake: Notify::new(),
        test_skip_network: false,
        test_fail_wait_get: std::sync::atomic::AtomicBool::new(false),
        test_fail_wait_remove: std::sync::atomic::AtomicBool::new(false),
        test_wake_count: std::sync::atomic::AtomicUsize::new(0),
        test_poll_count: std::sync::atomic::AtomicUsize::new(0),
        test_wake_now_count: std::sync::atomic::AtomicUsize::new(0),
    })
}

/// CD-01: `meta_snapshot` 待機中に待機項目が解除された場合、`Ok(snap)` 先頭の
/// `ensure_wait_exists` で中断し、復帰通知・feed 同期・開始動作・`sched` 再登録を行わない。
#[tokio::test]
async fn cd01_poll_one_innertube_aborts_if_removed_during_meta_snapshot() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let now_ms = epoch_ms();
    let vid = "cd01_lw_rm1";
    let wait = LiveWait {
        video_id: vid.to_string(),
        title: "Removed During Fetch".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    };
    db.setting_set(SETTING_LIVE_WAIT_ACTION, "play").unwrap();
    db.live_wait_insert(&wait).unwrap();

    let server_db = db.clone();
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
                // `meta_snapshot` 応答直前に待機項目を削除し、取得中の解除競合を再現する
                let _ = server_db.live_wait_remove("cd01_lw_rm1");
                let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"cd01_lw_rm1","isLiveContent":true},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true,"startTimestamp":"2026-11-27T10:00:00+00:00"}}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let events = Arc::new(CaptureLiveWaitEvents::default());
    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{tube_addr}/watch"),
        format!("http://{tube_addr}/api"),
        Duration::from_secs(5),
    ));
    let poller = new_test_poller_with_events(db.clone(), ytapi, tube, events.clone());
    // もし誤って `after_success` が走れば復帰通知と `sched` 再挿入が観測される
    lock(&poller.sched).insert(
        vid.to_string(),
        WaitSchedule {
            next_at: Some(Instant::now()),
            consecutive_failures: FAIL_NOTIFY_THRESHOLD,
            degraded: true,
        },
    );

    poller.poll_one_innertube(&wait).await;

    assert!(db.live_wait_get(vid).unwrap().is_none());
    assert!(!lock(&poller.sched).contains_key(vid));
    assert!(lock(&events.events).is_empty());

    tube_srv.abort();
}

/// CD-01: `remove_entry` の DB 削除エラー時は `sched` を維持したまま `DB_RETRY_WAIT` へ先送りし、
/// 自動再生や各種通知を行わない。
#[tokio::test(start_paused = true)]
async fn cd01_remove_entry_db_error_keeps_sched_defers_and_skips_autoplay() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let now_ms = epoch_ms();
    let vid = "cd01_lw_err";
    let wait = LiveWait {
        video_id: vid.to_string(),
        title: "Remove Error Item".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    };
    db.setting_set(SETTING_LIVE_WAIT_ACTION, "play").unwrap();
    db.live_wait_insert(&wait).unwrap();

    let events = Arc::new(CaptureLiveWaitEvents::default());
    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = new_test_poller_with_events(db.clone(), ytapi, tube, events.clone());
    poller.test_fail_wait_remove.store(true, Ordering::SeqCst);
    lock(&poller.sched).insert(
        vid.to_string(),
        WaitSchedule {
            next_at: Some(Instant::now()),
            ..Default::default()
        },
    );

    poller.on_live(&wait).await;

    assert!(db.live_wait_get(vid).unwrap().is_some());
    assert!(lock(&poller.sched).contains_key(vid));
    let deferred = poller
        .next_sleep_duration(Instant::now())
        .expect("wait item should remain scheduled after remove error");
    assert!(
        deferred > Duration::from_secs(5) && deferred <= DB_RETRY_WAIT,
        "expected deferred wait around DB_RETRY_WAIT, got {deferred:?}"
    );
    assert!(lock(&events.events).is_empty());

    // `remove_wait` 経路でも同様に通知せず `sched` を維持する
    poller.remove_wait(&wait, "info", "ended".to_string());
    assert!(lock(&poller.sched).contains_key(vid));
    assert!(lock(&events.events).is_empty());
}

/// CD-01: すでに DB から削除済みの項目に対して `on_live` / `remove_wait` を呼んでも
/// 自動再生や通知を実行せず、`sched` のみ整理する。
#[tokio::test(start_paused = true)]
async fn cd01_on_live_skips_action_when_already_removed() {
    let db = Db::connect_in_memory().unwrap();
    let now_ms = epoch_ms();
    let vid = "cd01_lw_gone";
    let wait = LiveWait {
        video_id: vid.to_string(),
        title: "Already Removed".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        scheduled_start_ms: Some(now_ms + 3_600_000),
        registered_ms: now_ms,
    };
    db.setting_set(SETTING_LIVE_WAIT_ACTION, "play").unwrap();
    db.live_wait_insert(&wait).unwrap();
    assert!(db.live_wait_remove(vid).unwrap());

    let events = Arc::new(CaptureLiveWaitEvents::default());
    let ytapi = Arc::new(YtApi::new(None));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:9/watch".to_string(),
        "http://127.0.0.1:9/api".to_string(),
        Duration::from_millis(100),
    ));
    let poller = new_test_poller_with_events(db, ytapi, tube, events.clone());
    lock(&poller.sched).insert(vid.to_string(), WaitSchedule::default());

    poller.on_live(&wait).await;

    assert!(!lock(&poller.sched).contains_key(vid));
    assert!(lock(&events.events).is_empty());

    poller.remove_wait(&wait, "info", "ended".to_string());
    assert!(lock(&events.events).is_empty());
}

/// LW-PLAY-01: Twitch `user_login` 改名が発生した状態で `WaitAction::Play` が走った場合、
/// 存在確認・再スケジュール・削除および通知イベントは元の `wait.video_id` を使い、
/// `players.play_with_channel_hint` の第 1 引数には最新 `user_login` の `play_video_id`、
/// `HistoryChannelHint` には元 `wait` のチャンネル情報とタイトルが渡ることを固定する。
#[tokio::test]
async fn lw_play_01_twitch_login_rename_uses_new_play_id_and_original_wait_id() {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::mpv::{PlayerManager, RecordedPlayCall};
    use crate::ports::NoopMonitorProvider;
    use crate::twitch::auth::{
        now_utc_epoch_sec, TwitchAuthClient, TwitchEndpoints, SETTING_TWITCH_ACCESS_TOKEN,
        SETTING_TWITCH_CLIENT_ID, SETTING_TWITCH_REFRESH_TOKEN, SETTING_TWITCH_TOKEN_EXPIRES_AT,
        SETTING_TWITCH_USER_ID, SETTING_TWITCH_USER_LOGIN,
    };
    use crate::twitch::helix::TwitchHelixClient;
    use crate::twitch_session::TwitchHelixSession;

    let serve_live = Arc::new(AtomicBool::new(false));
    let saw_user_id_query = Arc::new(AtomicBool::new(false));
    let serve_live_bg = Arc::clone(&serve_live);
    let saw_bg = Arc::clone(&saw_user_id_query);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("");
            let body = if path.starts_with("/streams") && path.contains("user_id=37402112") {
                saw_bg.store(true, Ordering::SeqCst);
                if serve_live_bg.load(Ordering::SeqCst) {
                    serde_json::json!({
                        "data": [{
                            "id": "9011",
                            "user_id": "37402112",
                            "user_login": "newshroud",
                            "user_name": "NewShroud",
                            "type": "live",
                            "title": "Renamed live!",
                            "started_at": "2026-12-27T02:00:00Z"
                        }]
                    })
                    .to_string()
                } else {
                    serde_json::json!({ "data": [] }).to_string()
                }
            } else {
                serde_json::json!({ "data": [] }).to_string()
            };
            let wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(wire.as_bytes()).await;
        }
    });

    let db = Db::connect_in_memory().unwrap();
    let cid = format!("{}{}", "cid_", "lwplay01");
    let tok = format!("{}{}", "at_", "lwplay01");
    let rt = format!("{}{}", "rt_", "lwplay01");
    let exp = (now_utc_epoch_sec() + 3600).to_string();
    let old_vid = "tw:live:oldshroud";
    let new_vid = "tw:live:newshroud";
    let custom_format = "bv*[height<=720]+ba/b[height<=720]";
    db.settings_set_batch(&[
        (SETTING_TWITCH_CLIENT_ID, &cid),
        (SETTING_TWITCH_ACCESS_TOKEN, &tok),
        (SETTING_TWITCH_REFRESH_TOKEN, &rt),
        (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
        (SETTING_TWITCH_USER_ID, "100"),
        (SETTING_TWITCH_USER_LOGIN, "viewer"),
        (SETTING_LIVE_WAIT_ACTION, "play"),
        (crate::yt::SETTING_QUALITY_FORMAT, custom_format),
    ])
    .unwrap();
    db.live_wait_insert(&LiveWait {
        video_id: old_vid.to_string(),
        title: "Old Wait Title".to_string(),
        channel_id: Some("tw:u:37402112".to_string()),
        channel_title: Some("OldShroud".to_string()),
        thumbnail_url: None,
        scheduled_start_ms: None,
        registered_ms: epoch_ms(),
    })
    .unwrap();

    let recorded_calls: Arc<Mutex<Vec<RecordedPlayCall>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded_calls);
    let events = Arc::new(CaptureLiveWaitEvents::default());
    let http = crate::util::http::HttpClients::new().unwrap().standard;
    let players = Arc::new(
        PlayerManager::new(
            events.clone(),
            Arc::new(NoopMonitorProvider),
            db.clone(),
            PathBuf::from("."),
            crate::yt::YtDlpResolver::new(None),
            None,
            None,
            http,
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        )
        .with_play_call_recorder(move |call| {
            lock(&recorded_bg).push(call);
            Ok(1)
        }),
    );

    crate::util::http::ensure_rustls_provider();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let base = format!("http://{addr}");
    let auth_client = TwitchAuthClient::with_endpoints(
        client.clone(),
        TwitchEndpoints {
            device_url: format!("{base}/oauth2/device"),
            token_url: format!("{base}/oauth2/token"),
            validate_url: format!("{base}/oauth2/validate"),
            revoke_url: format!("{base}/oauth2/revoke"),
            allow_test_verification_uri: true,
        },
        Duration::from_secs(3),
        Duration::from_millis(20),
        Duration::from_millis(10),
    );
    let helix_client = TwitchHelixClient::with_base_url_and_config(
        client,
        base,
        Duration::from_secs(3),
        3,
        Duration::from_secs(30),
    );
    let session = TwitchHelixSession::new(db.clone(), auth_client, helix_client, events.clone());
    let ytapi = Arc::new(YtApi::with_test_base_url(
        None,
        "http://127.0.0.1:1".to_string(),
    ));
    let tube = Arc::new(InnerTube::with_test_urls(
        "http://127.0.0.1:1/watch".to_string(),
        "http://127.0.0.1:1/api".to_string(),
        Duration::from_secs(1),
    ));
    let poller = Arc::new(LiveWaitPoller {
        db: db.clone(),
        events: Some(events.clone()),
        players: Some(players),
        ytapi,
        innertube: tube,
        twitch: std::sync::OnceLock::new(),
        sched: Mutex::new(HashMap::new()),
        wake: Notify::new(),
        test_skip_network: false,
        test_fail_wait_get: std::sync::atomic::AtomicBool::new(false),
        test_fail_wait_remove: std::sync::atomic::AtomicBool::new(false),
        test_wake_count: std::sync::atomic::AtomicUsize::new(0),
        test_poll_count: std::sync::atomic::AtomicUsize::new(0),
        test_wake_now_count: std::sync::atomic::AtomicUsize::new(0),
    });
    poller.set_twitch_session(session);

    // 1 回目（オフライン）: 再スケジュールと待機行保持に元の wait.video_id を使う
    poller.poll_due().await;
    assert!(saw_user_id_query.load(Ordering::SeqCst));
    assert!(db.live_wait_get(old_vid).unwrap().is_some());
    {
        let sched = lock(&poller.sched);
        assert!(sched.contains_key(old_vid));
        assert!(!sched.contains_key(new_vid));
    }
    assert!(lock(&recorded_calls).is_empty());
    assert!(lock(&events.events).is_empty());

    // 2 回目（改名後の user_login で配信開始）: 元キー削除・通知、最新 login で自動再生
    serve_live.store(true, Ordering::SeqCst);
    lock(&poller.sched)
        .entry(old_vid.to_string())
        .or_default()
        .next_at = Some(Instant::now());
    poller.poll_due().await;

    assert!(db.live_wait_get(old_vid).unwrap().is_none());
    {
        let sched = lock(&poller.sched);
        assert!(!sched.contains_key(old_vid));
        assert!(!sched.contains_key(new_vid));
    }

    let calls = lock(&recorded_calls).clone();
    assert_eq!(
        calls,
        vec![RecordedPlayCall {
            video_id: new_vid.to_string(),
            start_sec: 0.0,
            ytdl_format: Some(custom_format.to_string()),
            channel_id: Some("tw:u:37402112".to_string()),
            channel_title: Some("OldShroud".to_string()),
            fallback_title: Some("Old Wait Title".to_string()),
        }]
    );

    let captured = lock(&events.events).clone();
    let mut changed_ids = Vec::new();
    let mut status_events = Vec::new();
    for ev in &captured {
        match ev.as_ref() {
            AppEvent::LiveWaitChanged(c) => changed_ids.push(c.video_id.clone()),
            AppEvent::LiveWaitStatus(s) => {
                status_events.push((s.video_id.clone(), s.level.clone(), s.message.clone()))
            }
            _ => {}
        }
    }
    assert_eq!(changed_ids, vec![Some(old_vid.to_string())]);
    assert_eq!(status_events.len(), 1);
    assert_eq!(status_events[0].0.as_deref(), Some(old_vid));
    assert_eq!(status_events[0].1, "info");
    assert!(status_events[0].2.contains("Old Wait Title"));
    assert!(!status_events[0].2.contains("newshroud"));

    srv.abort();
}
