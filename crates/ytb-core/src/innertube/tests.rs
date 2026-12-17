use super::*;
use crate::model::classify_broadcast_meta;

#[test]
fn extract_cfg_finds_keys() {
    let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"AIzaSyDUMMY","INNERTUBE_CONTEXT_CLIENT_VERSION":"2.20260101.00.00","VISITOR_DATA":"CgsxMjM0NTY3ODkwIw%3D%3D"});</script>"#;
    let cfg = InnerTube::extract_cfg(html).unwrap();
    assert_eq!(cfg.api_key, "AIzaSyDUMMY");
    assert_eq!(cfg.client_version, "2.20260101.00.00");
    assert_eq!(cfg.visitor_data, "CgsxMjM0NTY3ODkwIw%3D%3D");
}

#[test]
fn extract_cfg_missing_key_is_error() {
    let err = InnerTube::extract_cfg("<html></html>").unwrap_err();
    assert!(matches!(
        err,
        InnerTubeError::CfgMissing("INNERTUBE_API_KEY")
    ));
}

#[test]
fn parse_related_extracts_compact_video_renderer() {
    let v = serde_json::json!({
        "contents": {
            "twoColumnWatchNextResults": {
                "secondaryResults": {
                    "secondaryResults": {
                        "results": [
                            {
                                "compactVideoRenderer": {
                                    "videoId": "rel123abcde",
                                    "title": {"simpleText": "関連動画A"},
                                    "lengthText": {"simpleText": "10:30"},
                                    "viewCountText": {"simpleText": "123,456 回視聴"},
                                    "shortBylineText": {"runs": [{
                                        "text": "チャンネルA",
                                        "navigationEndpoint": {
                                            "browseEndpoint": {"browseId": "UCchannel0000000000001"}
                                        }
                                    }]},
                                    "thumbnail": {"thumbnails": [
                                        {"url": "https://i.ytimg.com/vi/rel123abcde/default.jpg"},
                                        {"url": "https://i.ytimg.com/vi/rel123abcde/hqdefault.jpg"}
                                    ]}
                                }
                            },
                            {"compactPlaylistRenderer": {"playlistId": "PLxxx"}}
                        ]
                    }
                }
            }
        }
    });
    let out = parse_related(&v);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].video_id, "rel123abcde");
    assert_eq!(out[0].title, "関連動画A");
    assert_eq!(out[0].duration_sec, Some(630));
    assert_eq!(out[0].view_count, Some(123456));
    assert_eq!(out[0].channel_id.as_deref(), Some("UCchannel0000000000001"));
    assert_eq!(
        out[0].thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/rel123abcde/hqdefault.jpg")
    );
}

/// golden fixture: 実際に取得した `/youtubei/v1/next` 応答（技術方針 O）。
/// 2026-10 時点の WEB クライアント応答は `lockupViewModel` 形式で、
/// `LOCKUP_CONTENT_TYPE_PLAYLIST`（Mix 等）は除外する。
#[test]
fn parse_related_golden_fixture() {
    let v: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/youtube_next_related.json"
    ))
    .unwrap();
    let out = parse_related(&v);
    assert_eq!(out.len(), 2);
    let first = &out[0];
    assert_eq!(first.video_id, "j4Rj2-bvnQM");
    assert!(first.title.starts_with("80s Greatest Hits"));
    assert_eq!(first.channel_title.as_deref(), Some("Pure 80s Retro"));
    assert_eq!(
        first.channel_id.as_deref(),
        Some("UC_zEaYJqYB67M8DGHk5Xo8A")
    );
    assert_eq!(first.duration_sec, Some(3690)); // "1:01:30"
    assert_eq!(first.view_count, Some(32000)); // "32K"
    assert!(first
        .thumbnail_url
        .as_deref()
        .unwrap_or("")
        .contains("i.ytimg.com/vi/j4Rj2-bvnQM"));
    let second = &out[1];
    assert_eq!(second.video_id, "pLvKkPyDl7M");
    assert_eq!(
        second.channel_id.as_deref(),
        Some("UCSu7x-J8ESHojsq8mCvFOZw")
    );
    assert_eq!(second.duration_sec, Some(848)); // "14:08"
    assert_eq!(second.view_count, Some(156000)); // "156K"
}

/// golden fixture: 実際に取得した `/youtubei/v1/player` 応答（技術方針 O、FR-33）。
/// 2026-10 時点の WEB クライアント応答。fixture の動画（Lofi Girl の mix）の
/// 概要欄はトラックリストの `[mm:ss]` 表記と URL を含む。
#[test]
fn parse_description_golden_fixture() {
    let v: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/youtube_player.json")).unwrap();
    let d = parse_description(&v);
    assert!(d.contains("Tracklist"));
    assert!(d.contains("https://fanlink.tv/lofigirl-music"));
    assert!(d.contains("[03:25] Fatb - Cotton Cloud"));
    assert!(d.lines().count() > 10); // 改行はそのまま保持される
}

/// 概要欄が欠落・非文字列の応答は空文字列へ潰す（FR-33）。
#[test]
fn parse_description_missing_is_empty() {
    assert_eq!(parse_description(&serde_json::json!({})), "");
    assert_eq!(
        parse_description(&serde_json::json!({"videoDetails": {}})),
        ""
    );
    assert_eq!(
        parse_description(&serde_json::json!({"videoDetails": {"shortDescription": null}})),
        ""
    );
    assert_eq!(
        parse_description(&serde_json::json!({"videoDetails": {"shortDescription": "本文"}})),
        "本文"
    );
}

/// golden fixture: `youtube_player.json` の `videoDetails` から
/// タイトル・チャンネル・サムネイルを取る（FR-29、仕様決定 BD）
#[test]
fn parse_video_meta_golden_fixture() {
    let v: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/youtube_player.json")).unwrap();
    let m = parse_video_meta(&v).unwrap();
    assert_eq!(m.video_id, "lTRiuFIWV54");
    assert_eq!(m.title, "1 A.M Study Session 📚 [lofi hip hop]");
    assert_eq!(m.channel_id.as_deref(), Some("UCSJ4gkVC6NrvII8umztf0Ow"));
    assert_eq!(m.channel_title.as_deref(), Some("Lofi Girl"));
    assert!(m
        .thumbnail_url
        .as_deref()
        .unwrap_or("")
        .contains("i.ytimg.com/vi/lTRiuFIWV54"));
}

/// タイトルの欠落・空文字・`videoDetails` 自体の欠落は None。
/// サムネイル列挙が無い応答は `hqdefault.jpg` へ倒す
#[test]
fn parse_video_meta_missing_title_is_none() {
    assert!(parse_video_meta(&serde_json::json!({})).is_none());
    assert!(parse_video_meta(&serde_json::json!({"videoDetails": {}})).is_none());
    assert!(parse_video_meta(&serde_json::json!({"videoDetails": {"title": ""}})).is_none());
    assert!(parse_video_meta(&serde_json::json!({"videoDetails": {"title": "   "}})).is_none());
}

#[test]
fn parse_video_meta_missing_thumbnail_fallback() {
    let m = parse_video_meta(&serde_json::json!({
        "videoDetails": {"videoId": "abc12345678", "title": "タイトル"}
    }))
    .unwrap();
    assert_eq!(
        m.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/abc12345678/hqdefault.jpg")
    );
}

#[test]
fn parse_compact_count_variants() {
    assert_eq!(parse_compact_count("32K"), Some(32000));
    assert_eq!(parse_compact_count("1.2M"), Some(1200000));
    assert_eq!(parse_compact_count("3B"), Some(3000000000));
    assert_eq!(parse_compact_count("1,234"), Some(1234));
    assert_eq!(parse_compact_count("views"), None);
    assert_eq!(parse_compact_count(""), None);
}

#[test]
fn parse_length_text_variants() {
    assert_eq!(parse_length_text("3:05"), Some(185));
    assert_eq!(parse_length_text("1:02:03"), Some(3723));
    assert_eq!(parse_length_text(""), None);
    assert_eq!(parse_length_text("LIVE"), None);
}

/// FR-24/AQ: 継続トークンの種別判定。`liveChatReplayContinuationData`
/// はリプレイ、その他（timed/invalidation/reload）はライブ。
/// 混在時はリプレイを優先する。
#[test]
fn next_continuation_detects_kind() {
    let live = serde_json::json!({"continuations": [
        {"timedContinuationData": {"continuation": "LIVETOKEN", "timeoutMs": 8000}}
    ]});
    let (t, ms, k) = next_continuation(&live).unwrap();
    assert_eq!(
        (t.as_str(), ms, k),
        ("LIVETOKEN", 8000, ContinuationKind::Live)
    );

    let replay = serde_json::json!({"continuations": [
        {"liveChatReplayContinuationData": {"continuation": "REPLAYTOKEN"}}
    ]});
    let (t, _, k) = next_continuation(&replay).unwrap();
    assert_eq!((t.as_str(), k), ("REPLAYTOKEN", ContinuationKind::Replay));

    // 混在（終了直後の切替期）はリプレイ優先
    let mixed = serde_json::json!({"continuations": [
        {"timedContinuationData": {"continuation": "LIVE2", "timeoutMs": 500}},
        {"liveChatReplayContinuationData": {"continuation": "REPLAY2"}}
    ]});
    let (t, _, k) = next_continuation(&mixed).unwrap();
    assert_eq!((t.as_str(), k), ("REPLAY2", ContinuationKind::Replay));

    assert!(next_continuation(&serde_json::json!({})).is_none());
    assert!(next_continuation(&serde_json::json!({"continuations": []})).is_none());
}

/// FR-24/AQ: liveBroadcastDetails タイムスタンプの ISO8601 パース。
#[test]
fn iso8601_ms_parses_timestamps() {
    // Z 終端
    assert_eq!(iso8601_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(iso8601_ms("2026-05-01T12:00:00Z"), Some(1_777_636_800_000));
    // 小数秒とオフセット
    assert_eq!(iso8601_ms("1970-01-01T00:00:00.500Z"), Some(500));
    assert_eq!(iso8601_ms("1970-01-01T09:00:00+09:00"), Some(0));
    // 負オフセットは UTC 側へ進める（00:30 - (-00:30) = 01:00Z）
    assert_eq!(iso8601_ms("1970-01-01T00:30:00-00:30"), Some(3_600_000));
    // 非ゼロオフセットの実例（+09:00 は 9 時間前）
    assert_eq!(
        iso8601_ms("2026-05-01T21:00:00+09:00"),
        iso8601_ms("2026-05-01T12:00:00Z")
    );
    // 不正形は None
    assert_eq!(iso8601_ms("2026/05/01"), None);
    assert_eq!(iso8601_ms(""), None);
    assert_eq!(iso8601_ms("not a date"), None);
    assert_eq!(iso8601_ms("2026-05-01T99:00:00Z"), None);
    assert_eq!(iso8601_ms("2026-05-01T12:00:00Z_junk"), None);
    assert_eq!(iso8601_ms("2026-05-01T12:00:00+09:00_junk"), None);
    assert_eq!(iso8601_ms("2026-05-01T12:00:00+99:00"), None);
}

/// FR-24/AQ: ytInitialPlayerResponse から放送窓を取る。
#[test]
fn extract_broadcast_window_from_player_response() {
    let html = r#"window["ytInitialPlayerResponse"] = {"videoDetails":{"lengthSeconds":"600"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"startTimestamp":"2026-05-01T12:00:00Z","endTimestamp":"2026-05-01T12:15:00Z","isLiveNow":false}}}};"#;
    let w = extract_broadcast_window(html);
    assert_eq!(w.start_ms, Some(1_777_636_800_000));
    assert_eq!(w.end_ms, Some(1_777_637_700_000));
    assert_eq!(w.length_secs, Some(600));
    assert_eq!(w.is_live_now, Some(false));

    // 情報の無い HTML は全て None
    let w = extract_broadcast_window("<html>no data</html>");
    assert!(w.start_ms.is_none() && w.end_ms.is_none() && w.length_secs.is_none());
    assert!(w.is_live_now.is_none());
}

/// FR-24/AQ: 終了済み判定（リプレイ経路のルーティング）。
/// `isLiveNow` が優先、欠落時は `endTimestamp` の有無で判断する。
#[test]
fn broadcast_window_is_ended() {
    let w = |is_live_now: Option<bool>, end_ms: Option<i64>| BroadcastWindow {
        is_live_now,
        end_ms,
        ..Default::default()
    };
    // 実機確認値: 終了済みは isLiveNow:false + endTimestamp あり
    assert!(w(Some(false), Some(1)).is_ended());
    assert!(!w(Some(true), None).is_ended());
    // 予約配信のロビーは isLiveNow:false でも endTimestamp が無い
    assert!(!w(Some(false), None).is_ended());
    // isLiveNow 欠落時は endTimestamp の有無で判断
    assert!(w(None, Some(1)).is_ended());
    assert!(!w(None, None).is_ended());
    // isLiveNow:true だが end がある矛盾形は「放送中」を優先
    assert!(!w(Some(true), Some(1)).is_ended());
}

/// FR-44/BT: `player` 応答から放送状態を取る。
/// 予約配信の実応答（isLiveNow:false＋startTimestamp＋isUpcoming）を再現する。
#[test]
fn parse_broadcast_status_upcoming() {
    // 2026-11 実機観測の形: playabilityStatus は分類に使わない
    let v = serde_json::json!({
        "playabilityStatus": {"status": "LIVE_STREAM_OFFLINE"},
        "videoDetails": {"videoId": "abc12345678", "isUpcoming": true,
                         "isLiveContent": true},
        "microformat": {"playerMicroformatRenderer": {
            "liveBroadcastDetails": {
                "isLiveNow": false,
                "startTimestamp": "2028-03-21T15:00:00+00:00"
            }
        }}
    });
    let s = parse_broadcast_status(&v);
    assert_eq!(s.is_live_now, Some(false));
    assert_eq!(s.start_ms, Some(1_837_263_600_000));
    assert!(s.end_ms.is_none());
    assert!(s.scheduled_start_ms.is_none());
    assert!(s.has_details);
    assert!(s.is_upcoming);
}

/// FR-44/BT: 放送中と終了済みの分類材料。`scheduledStartTimestamp` が
/// あれば startTimestamp より優先して予定時刻へ入れる（未観測フィールド）。
#[test]
fn parse_broadcast_status_live_ended_scheduled() {
    let live = serde_json::json!({
        "videoDetails": {"videoId": "a"},
        "microformat": {"playerMicroformatRenderer": {
            "liveBroadcastDetails": {
                "isLiveNow": true,
                "startTimestamp": "2026-11-03T18:00:39+00:00"
            }
        }}
    });
    let s = parse_broadcast_status(&live);
    assert_eq!(s.is_live_now, Some(true));
    assert!(s.has_details && !s.is_upcoming);

    let ended = serde_json::json!({
        "videoDetails": {"videoId": "b"},
        "microformat": {"playerMicroformatRenderer": {
            "liveBroadcastDetails": {
                "isLiveNow": false,
                "startTimestamp": "2026-05-01T12:00:00Z",
                "endTimestamp": "2026-05-01T13:00:00Z"
            }
        }}
    });
    let s = parse_broadcast_status(&ended);
    assert_eq!(s.is_live_now, Some(false));
    assert_eq!(s.end_ms, Some(1_777_640_400_000));

    let scheduled = serde_json::json!({
        "videoDetails": {"videoId": "c"},
        "microformat": {"playerMicroformatRenderer": {
            "liveBroadcastDetails": {
                "isLiveNow": false,
                "startTimestamp": "2028-03-21T15:00:00+00:00",
                "scheduledStartTimestamp": "2028-03-21T16:00:00+00:00"
            }
        }}
    });
    let s = parse_broadcast_status(&scheduled);
    assert_eq!(s.scheduled_start_ms, Some(1_837_267_200_000));

    // 通常動画は liveBroadcastDetails を持たない
    let vod = serde_json::json!({"videoDetails": {"videoId": "dQw4w9WgXcQ"}});
    let s = parse_broadcast_status(&vod);
    assert!(!s.has_details && !s.is_upcoming && s.is_live_now.is_none());
}

/// FR-53/CD・FR-56/CG: epoch ミリ秒 → UTC の ISO 表記。
/// `iso8601_ms` の逆変換として往復で確認する。
#[test]
fn iso_utc_roundtrip() {
    assert_eq!(iso_utc(0), "1970-01-01T00:00:00+00:00");
    assert_eq!(iso_utc(1_777_636_800_000), "2026-05-01T12:00:00+00:00");
    // 負側も div_euclid で日付へ落ちる（epoch 未満）
    assert_eq!(iso_utc(-86_400_000), "1969-12-31T00:00:00+00:00");
    // ミリ秒未満は切り捨て（表記精度は秒まで）
    assert_eq!(iso_utc(999), "1970-01-01T00:00:00+00:00");
    for s in [
        "1970-01-01T00:00:00Z",
        "2026-05-01T12:00:00Z",
        "2019-12-08T14:02:06-08:00",
    ] {
        let ms = iso8601_ms(s).unwrap();
        assert_eq!(iso8601_ms(&iso_utc(ms)), Some(ms));
    }
}

/// FR-53/CD・FR-56/CG: golden fixture（実取得のプレミア応答）から
/// メタ一式を切り出す。publishDate は -08:00 付きなので
/// 保存形式の "+00:00" へ正規化される。isLiveContent=false +
/// liveBroadcastDetails の組み合わせはプレミア判定の材料になる。
#[test]
fn parse_meta_snapshot_golden_fixture() {
    let v: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/youtube_player.json")).unwrap();
    let s = parse_meta_snapshot(&v);
    assert_eq!(s.published_at.as_deref(), Some("2019-12-08T22:02:06+00:00"));
    assert_eq!(s.is_live_content, Some(false));
    assert_eq!(s.playability.as_deref(), Some("UNPLAYABLE"));
    assert!(s.broadcast.has_details);
    assert_eq!(s.broadcast.is_live_now, Some(false));
    assert!(s.broadcast.start_ms.is_some() && s.broadcast.end_ms.is_some());
    // FR-85/DJ: 実応答の shortDescription が切り出せる
    assert!(s.description.contains("https://fanlink.tv/lofigirl-music"));
}

/// FR-53/CD: publishDate 優先・uploadDate フォールバック・欠落は None。
/// 解釈不能な文字列は保持せず None へ倒す。
#[test]
fn parse_meta_snapshot_published_at_variants() {
    let wrap = |micro: serde_json::Value| serde_json::json!({"microformat": {"playerMicroformatRenderer": micro}});
    // publishDate 優先
    let s = parse_meta_snapshot(&wrap(serde_json::json!({
        "publishDate": "2026-01-02T03:04:05+00:00",
        "uploadDate": "2020-01-01T00:00:00+00:00"
    })));
    assert_eq!(s.published_at.as_deref(), Some("2026-01-02T03:04:05+00:00"));
    // publishDate 欠落は uploadDate
    let s = parse_meta_snapshot(&wrap(serde_json::json!({
        "uploadDate": "2020-01-01T00:00:00+00:00"
    })));
    assert_eq!(s.published_at.as_deref(), Some("2020-01-01T00:00:00+00:00"));
    // 解釈不能・欠落は None
    assert!(parse_meta_snapshot(&wrap(serde_json::json!({
        "publishDate": "not a date"
    })))
    .published_at
    .is_none());
    assert!(parse_meta_snapshot(&serde_json::json!({}))
        .published_at
        .is_none());
}

/// FR-56/CG: 再生状態と isLiveContent の切り出し。
/// 欠落時は None のまま（判定側で欠落扱いにする）。
#[test]
fn parse_meta_snapshot_state_fields() {
    let s = parse_meta_snapshot(&serde_json::json!({
        "playabilityStatus": {"status": "LIVE_STREAM_OFFLINE"},
        "videoDetails": {"videoId": "a", "isLiveContent": true}
    }));
    assert_eq!(s.playability.as_deref(), Some("LIVE_STREAM_OFFLINE"));
    assert_eq!(s.is_live_content, Some(true));
    let s = parse_meta_snapshot(&serde_json::json!({"videoDetails": {"videoId": "b"}}));
    assert!(s.playability.is_none() && s.is_live_content.is_none());
    // FR-85/DJ: shortDescription の欠落は空文字列に潰す
    // （解決済み・説明なしの区別は呼び出し側が空文字の書き込みで行う）
    assert_eq!(s.description, "");
    let s = parse_meta_snapshot(&serde_json::json!({
        "videoDetails": {"videoId": "c", "shortDescription": "概要\n2 行目"}
    }));
    assert_eq!(s.description, "概要\n2 行目");
}

#[tokio::test]
async fn cfg_single_flight_and_poison_recovery() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{oneshot, watch};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (arrived_tx, mut arrived_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = watch::channel(false);
    let srv = tokio::spawn(async move {
        let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"v1","VISITOR_DATA":"vd1"});</script>"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let mut arrived_tx = Some(arrived_tx);
        while let Ok((mut stream, _)) = listener.accept().await {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            // 1 本目の到着を通知し、他の呼び出しが cfg_fetch 待機に入った後に応答を解放する
            if let Some(tx) = arrived_tx.take() {
                let _ = tx.send(());
            }
            let mut rx = release_rx.clone();
            let _ = rx.wait_for(|&released| released).await;
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let tube = Arc::new(InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_secs(5),
    ));

    // 毒化された Mutex からもパニックせず取得へ進めることを検証する
    let tube_poison = Arc::clone(&tube);
    let _ = std::thread::spawn(move || {
        let _g = tube_poison.cfg.lock().unwrap();
        panic!("intentional cfg mutex poison");
    })
    .join();

    let mut t1 = tokio::spawn({
        let tube = Arc::clone(&tube);
        async move { tube.cfg().await }
    });
    tokio::select! {
        _ = &mut arrived_rx => {}
        first_done = &mut t1 => {
            panic!("初回 cfg 取得がモック到着前に終了しました: {first_done:?}");
        }
    }

    let (t2_started_tx, t2_started_rx) = oneshot::channel();
    let t2 = tokio::spawn({
        let tube = Arc::clone(&tube);
        async move {
            let _ = t2_started_tx.send(());
            tube.cfg().await
        }
    });
    let (t3_started_tx, t3_started_rx) = oneshot::channel();
    let t3 = tokio::spawn({
        let tube = Arc::clone(&tube);
        async move {
            let _ = t3_started_tx.send(());
            tube.cfg().await
        }
    });
    t2_started_rx.await.unwrap();
    t3_started_rx.await.unwrap();
    // 2・3 本目が cfg_fetch.lock().await で待機へ入った後に応答を返す
    tokio::task::yield_now().await;
    assert!(!t1.is_finished() && !t2.is_finished() && !t3.is_finished());

    let _ = release_tx.send(true);
    let (r1, r2, r3) = tokio::try_join!(t1, t2, t3).unwrap();
    assert_eq!(r1.unwrap().api_key, "k1");
    assert_eq!(r2.unwrap().api_key, "k1");
    assert_eq!(r3.unwrap().api_key, "k1");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    srv.abort();
}

#[tokio::test]
async fn cfg_request_times_out_when_server_stalls() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            // 応答を返さず接続を保持し続ける（srv.abort() で回収される）
            std::future::pending::<()>().await;
        }
    });

    let tube = InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_millis(80),
    );
    let err = tokio::time::timeout(Duration::from_secs(2), tube.cfg())
        .await
        .expect("cfg の timeout 回帰で試験が停止しました")
        .unwrap_err();
    match err {
        InnerTubeError::Http(e) => assert!(e.is_timeout()),
        other => panic!("expected Http timeout, got {other:?}"),
    }

    srv.abort();
}

/// DB-IT-01: FR-96/EB — `classify_broadcast_meta` の全状態マトリクスと
/// `<= 0` 開始時刻の None 正規化を検証する。
#[test]
fn classify_broadcast_meta_matrix() {
    let mk = |is_live_now: Option<bool>,
              has_details: bool,
              start_ms: Option<i64>,
              end_ms: Option<i64>,
              scheduled_start_ms: Option<i64>,
              is_upcoming: bool,
              is_live_content: Option<bool>,
              playability: Option<&str>| MetaSnapshot {
        published_at: None,
        broadcast: BroadcastStatus {
            is_live_now,
            start_ms,
            end_ms,
            scheduled_start_ms,
            has_details,
            is_upcoming,
        },
        is_live_content,
        playability: playability.map(str::to_string),
        description: String::new(),
    };

    // 放送中ライブ（start_ms 優先、<=0 は除外して scheduled へフォールバック）
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(true),
            true,
            Some(1_700_000_000_000),
            None,
            Some(1_699_999_000_000),
            false,
            Some(true),
            Some("OK")
        )),
        (Some("live"), Some(1_700_000_000_000))
    );
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(true),
            true,
            Some(0),
            None,
            Some(1_700_000_000_000),
            false,
            Some(false), // 公開中プレミアも "live" 扱い・実開始時刻欠落時は予定時刻を流用しない
            Some("OK")
        )),
        (Some("live"), None)
    );
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(true),
            true,
            Some(-1),
            None,
            Some(0),
            false,
            None,
            None
        )),
        (Some("live"), None)
    );

    // 終了済み（ライブアーカイブ・終了プレミア・details なしアーカイブ）
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(false),
            true,
            Some(1_000),
            Some(2_000),
            None,
            false,
            Some(true),
            Some("OK")
        )),
        (Some("ended"), Some(1_000))
    );
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(false),
            true,
            Some(1_000),
            Some(2_000),
            None,
            false,
            Some(false),
            Some("OK")
        )),
        (Some("ended"), Some(1_000))
    );
    assert_eq!(
        classify_broadcast_meta(&mk(
            None,
            false,
            None,
            None,
            None,
            false,
            Some(true),
            Some("OK")
        )),
        (Some("ended"), None)
    );

    // 配信予定・プレミア予定（scheduled_start_ms 優先、無ければ start_ms）
    assert_eq!(
        classify_broadcast_meta(&mk(
            Some(false),
            true,
            Some(1_000),
            None,
            Some(2_000),
            true,
            None,
            Some("LIVE_STREAM_OFFLINE")
        )),
        (Some("upcoming"), Some(2_000))
    );
    assert_eq!(
        classify_broadcast_meta(&mk(
            None,
            false,
            None,
            None,
            None,
            false,
            None,
            Some("LIVE_STREAM_OFFLINE")
        )),
        (Some("upcoming"), None)
    );

    // 通常動画
    assert_eq!(
        classify_broadcast_meta(&mk(
            None,
            false,
            None,
            None,
            None,
            false,
            Some(false),
            Some("OK")
        )),
        (None, None)
    );
}

/// DB-IT-02: FR-96/EB — ボット応答保護判定と HTTP 429 判定ヘルパを検証する。
#[test]
fn transient_blocked_and_rate_limit_helpers() {
    let mut s = MetaSnapshot {
        playability: Some("LOGIN_REQUIRED".to_string()),
        ..Default::default()
    };
    assert!(is_transient_or_blocked_playability(&s));

    s.playability = Some("ERROR".to_string());
    assert!(is_transient_or_blocked_playability(&s));

    // 放送詳細または is_upcoming が立っていればボット判定とみなさない
    s.broadcast.has_details = true;
    assert!(!is_transient_or_blocked_playability(&s));

    s.broadcast.has_details = false;
    s.playability = Some("UNPLAYABLE".to_string());
    assert!(!is_transient_or_blocked_playability(&s));

    assert!(InnerTubeError::Status(reqwest::StatusCode::TOO_MANY_REQUESTS).is_rate_limited());
    assert!(!InnerTubeError::Status(reqwest::StatusCode::FORBIDDEN).is_rate_limited());
}

/// B-7 / B-3 回帰テスト: `cfg()` / `watch_html` が非 2xx 応答で `InnerTubeError::Status` を返し、
/// ボディ読取上限（HTML 16 MiB / JSON 8 MiB）超過時に `ResponseTooLarge` を返すことを検証する。
#[tokio::test]
async fn cfg_and_watch_html_check_status_and_size_limit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        for idx in 0..4 {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = match idx {
                    // 0) cfg() へ 429 を返す（16 MiB 超のヘッダ偽装があっても先に Status(429) になる）
                    0 => "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n",
                    // 1) fetch_watch_html_url() へ 503 を返す
                    1 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 5\r\nConnection: close\r\n\r\nretry",
                    // 2) cfg() へ 200 かつ Content-Length > 16 MiB を返す
                    2 => "HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n",
                    // 3) post_json() 用の正常 cfg
                    _ => {
                        let html = r#"<html>"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"1.0","VISITOR_DATA":"v1"</html>"#;
                        let body = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(body.as_bytes()).await;
                        continue;
                    }
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        }
        // 4) post_json() へ 200 かつ Content-Length > 8 MiB を返す
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8388609\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });

    let tube = InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_secs(5),
    );

    let err_429 = tube.cfg().await.unwrap_err();
    assert!(matches!(
        err_429,
        InnerTubeError::Status(reqwest::StatusCode::TOO_MANY_REQUESTS)
    ));
    assert!(err_429.is_rate_limited());

    let err_503 = tube
        .fetch_watch_html_url(&format!("http://{addr}/watch?v=abc"))
        .await
        .unwrap_err();
    assert!(matches!(
        err_503,
        InnerTubeError::Status(reqwest::StatusCode::SERVICE_UNAVAILABLE)
    ));

    let err_html_big = tube.cfg().await.unwrap_err();
    assert!(matches!(
        err_html_big,
        InnerTubeError::ResponseTooLarge {
            limit: super::MAX_HTML_BODY_BYTES
        }
    ));

    // cfg を正常取得させた後、post_json の 8 MiB 上限超過を検証
    let err_json_big = tube.description("vid1").await.unwrap_err();
    assert!(matches!(
        err_json_big,
        InnerTubeError::ResponseTooLarge {
            limit: super::MAX_JSON_BODY_BYTES
        }
    ));

    srv.abort();
}

/// B-9 回帰テスト: `parse_length_text` が負数および `i64` オーバーフローを拒否することを検証する。
#[test]
fn parse_length_text_rejects_negative_and_overflow() {
    assert_eq!(super::parse_length_text("12:34"), Some(754));
    assert_eq!(super::parse_length_text("1:02:03"), Some(3723));
    assert_eq!(super::parse_length_text("-1:00"), None);
    assert_eq!(super::parse_length_text("1:-30"), None);
    assert_eq!(super::parse_length_text("9223372036854775807:00"), None);
    assert_eq!(super::parse_length_text("153722867280912930:10"), None);
}

/// CORE-OPT-07: InnerTube `/player` の寛容型付き `Deserialize` が、不正型フィールドを
/// `None` / 既定値へ倒して正常フィールドを保持し、かつ構文不正 JSON ではエラーを返すことを検証する。
#[tokio::test]
async fn player_lossy_deserialize_tolerates_mismatched_types_and_rejects_broken_json() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // 1) バイト列からの直接デシリアライズで全フィールドの型揺れを検証
    let malformed = br#"{
        "playabilityStatus": { "status": 123 },
        "videoDetails": {
            "videoId": "abc12345678",
            "title": "Valid Title",
            "channelId": ["not_str"],
            "author": 999,
            "shortDescription": ["bad"],
            "isLiveContent": "true",
            "isUpcoming": 1,
            "thumbnail": { "thumbnails": ["stray", { "url": 42 }, { "url": "https://img/ok.jpg" }] }
        },
        "microformat": {
            "playerMicroformatRenderer": {
                "publishDate": 20261127,
                "uploadDate": "2026-11-27T10:00:00Z",
                "liveBroadcastDetails": {
                    "isLiveNow": "yes",
                    "startTimestamp": 123456,
                    "endTimestamp": false,
                    "scheduledStartTimestamp": ["bad"]
                }
            }
        }
    }"#;
    let LossyRoot(raw) = serde_json::from_slice::<LossyRoot<RawPlayerResponse>>(malformed).unwrap();
    let snap = parse_meta_snapshot_typed(&raw);
    assert_eq!(snap.playability, None);
    assert_eq!(snap.is_live_content, None);
    assert_eq!(snap.description, "");
    assert_eq!(
        snap.published_at.as_deref(),
        Some("2026-11-27T10:00:00+00:00")
    );
    assert!(snap.broadcast.has_details);
    assert_eq!(snap.broadcast.is_live_now, None);
    assert_eq!(snap.broadcast.start_ms, None);
    assert_eq!(snap.broadcast.end_ms, None);
    assert_eq!(snap.broadcast.scheduled_start_ms, None);
    assert!(!snap.broadcast.is_upcoming);

    let meta = parse_video_meta_typed(&raw).unwrap();
    assert_eq!(meta.video_id, "abc12345678");
    assert_eq!(meta.title, "Valid Title");
    assert_eq!(meta.channel_id, None);
    assert_eq!(meta.channel_title, None);
    assert_eq!(meta.thumbnail_url.as_deref(), Some("https://img/ok.jpg"));

    // 非オブジェクト liveBroadcastDetails は has_details == false
    let non_obj_details = br#"{
        "microformat": { "playerMicroformatRenderer": { "liveBroadcastDetails": "not_obj" } }
    }"#;
    let LossyRoot(raw_non_obj) =
        serde_json::from_slice::<LossyRoot<RawPlayerResponse>>(non_obj_details).unwrap();
    assert!(
        !parse_meta_snapshot_typed(&raw_non_obj)
            .broadcast
            .has_details
    );

    // 2) HTTP 経由の meta_snapshot で型揺れ許容・構文不正拒否を確認
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        for idx in 0..3 {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = match idx {
                    0 => {
                        r#"<html>"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"1.0","VISITOR_DATA":"v1"</html>"#
                    }
                    1 => {
                        r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"isLiveContent":"bad","shortDescription":123},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-11-27T10:00:00Z","liveBroadcastDetails":{"isLiveNow":true,"startTimestamp":999}}}}"#
                    }
                    _ => "{broken",
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        }
    });

    let tube = InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_secs(5),
    );
    let snap = tube.meta_snapshot("abc12345678").await.unwrap();
    assert_eq!(snap.playability.as_deref(), Some("OK"));
    assert_eq!(snap.is_live_content, None);
    assert_eq!(snap.description, "");
    assert_eq!(
        snap.published_at.as_deref(),
        Some("2026-11-27T10:00:00+00:00")
    );
    assert!(snap.broadcast.has_details);
    assert_eq!(snap.broadcast.is_live_now, Some(true));
    assert_eq!(snap.broadcast.start_ms, None);

    let err = tube.meta_snapshot("abc12345678").await.unwrap_err();
    assert!(matches!(err, InnerTubeError::Json(_)));

    srv.abort();
}

/// CORE-OPT-07: watch HTML パースの `tokio::task::spawn_blocking` ヘルパが
/// 放送窓とチャット初期継続トークンを正しく抽出することを検証する。
#[tokio::test]
async fn extract_watch_chat_bootstrap_parses_html_on_blocking_pool() {
    let html = concat!(
        r#"window["ytInitialPlayerResponse"] = {"videoDetails":{"lengthSeconds":"600"},"#,
        r#""microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"#,
        r#""startTimestamp":"2026-05-01T12:00:00Z","endTimestamp":"2026-05-01T12:15:00Z","isLiveNow":false}}}}; "#,
        r#"var ytInitialData = {"contents":{"liveChatRenderer":{"continuations":[{"#,
        r#""liveChatReplayContinuationData":{"continuation":"tok_replay_1"}}]}}};"#
    )
    .to_string();
    let (window, cont) = extract_watch_chat_bootstrap(html).await.unwrap();
    assert!(window.is_ended());
    assert_eq!(window.length_secs, Some(600));
    assert_eq!(
        cont,
        Some(("tok_replay_1".to_string(), ContinuationKind::Replay))
    );
}
