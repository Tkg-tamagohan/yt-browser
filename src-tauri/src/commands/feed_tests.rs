use super::{resolve_video_channel_with_timeout, BACKFILL_TABS};
use crate::commands::test_helpers::write_fake_ytdlp;
use std::time::{Duration, Instant};
use ytb_core::db::Db;
use ytb_core::innertube::InnerTube;
use ytb_core::yt::{YtDlpResolver, SETTING_YTDLP_PATH};
use ytb_core::ytapi::YtApi;

/// バックフィルの取り込み対象タブ（FR-21・FR-55、仕様決定 AN・CF）。
/// `/shorts` タブを含み、kind の対応は videos→video・streams→live・
/// shorts→short とする。並びは `channel_backfill_positions` の
/// 戻り値 (videos, streams, shorts) と同じ順でなければならない。
#[test]
fn backfill_tabs_include_shorts() {
    let tabs: Vec<(&str, &str)> = BACKFILL_TABS.to_vec();
    assert_eq!(
        tabs,
        vec![
            ("videos", "video"),
            ("streams", "live"),
            ("shorts", "short")
        ]
    );
    // positions 配列の添字対応: videos=0, streams=1, shorts=2
    assert_eq!(BACKFILL_TABS[2].0, "shorts");
}

async fn spawn_mock_innertube(
    player_status: &'static str,
    player_body: &'static str,
) -> (InnerTube, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let ytcfg_html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k1","INNERTUBE_CONTEXT_CLIENT_VERSION":"v1","VISITOR_DATA":"vd1"});</script>"#;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.starts_with("GET /watch") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    ytcfg_html.len(),
                    ytcfg_html
                )
            } else {
                format!(
                    "HTTP/1.1 {player_status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    player_body.len(),
                    player_body
                )
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let tube = InnerTube::with_test_urls(
        format!("http://{addr}/watch"),
        format!("http://{addr}/api"),
        Duration::from_secs(5),
    );
    (tube, srv)
}

#[tokio::test]
async fn resolve_video_channel_prefers_innertube_and_skips_ytdlp() {
    let db = Db::connect_in_memory().unwrap();
    // 存在しない yt-dlp パスを入れても InnerTube 成功時は到達しない
    db.setting_set(SETTING_YTDLP_PATH, "/nonexistent/yt-dlp-should-not-run")
        .unwrap();
    let (tube, srv) = spawn_mock_innertube(
        "200 OK",
        r#"{"videoDetails":{"videoId":"vid00000001","title":"動画A","channelId":"UCtube000000000000000001","author":"TubeCH"}}"#,
    )
    .await;
    let resolver = YtDlpResolver::new(None);
    let ytapi = YtApi::new(None);
    let res = resolve_video_channel_with_timeout(
        "vid00000001",
        &db,
        &ytapi,
        &tube,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(res.channel_id.as_deref(), Some("UCtube000000000000000001"));
    assert_eq!(res.input.as_deref(), Some("UCtube000000000000000001"));
    assert_eq!(res.channel_title.as_deref(), Some("TubeCH"));
    assert_eq!(res.title.as_deref(), Some("動画A"));
    srv.abort();
}

#[tokio::test]
async fn resolve_video_channel_falls_back_to_ytdlp_for_uc_and_handle() {
    // InnerTube が 500 を返したとき yt-dlp フォールバックで UC ID とチャンネル名・題名を同時取得する
    let script_uc = write_fake_ytdlp(
        "uc",
        "@echo off\r\necho {\"channel_id\":\"UCfall000000000000000001\",\"channel\":\"MountainWalk\",\"title\":\"FallbackVideo\"}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"channel_id\":\"UCfall000000000000000001\",\"channel\":\"MountainWalk\",\"title\":\"FallbackVideo\"}'\n",
    );
    let db = Db::connect_in_memory().unwrap();
    db.setting_set(SETTING_YTDLP_PATH, script_uc.0.to_str().unwrap())
        .unwrap();
    let (tube, srv) = spawn_mock_innertube("500 Internal Server Error", "{}").await;
    let resolver = YtDlpResolver::new(None);
    let ytapi = YtApi::new(None);
    let res = resolve_video_channel_with_timeout(
        "vid00000002",
        &db,
        &ytapi,
        &tube,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(res.channel_id.as_deref(), Some("UCfall000000000000000001"));
    assert_eq!(res.input.as_deref(), Some("UCfall000000000000000001"));
    assert_eq!(res.channel_title.as_deref(), Some("MountainWalk"));
    assert_eq!(res.title.as_deref(), Some("FallbackVideo"));
    srv.abort();

    // InnerTube が channelId 欠落（author/title のみ）で yt-dlp が @handle と別名返したとき、
    // input は @handle を採りつつ channel_id は非 UC で汚さず None に保ち、
    // 既に InnerTube で取れた channel_title / title は維持する
    let script_handle = write_fake_ytdlp(
        "handle",
        "@echo off\r\necho {\"uploader_id\":\"@sample_creator\",\"channel\":\"IgnoredFallback\",\"title\":\"IgnoredTitle\"}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"uploader_id\":\"@sample_creator\",\"channel\":\"IgnoredFallback\",\"title\":\"IgnoredTitle\"}'\n",
    );
    db.setting_set(SETTING_YTDLP_PATH, script_handle.0.to_str().unwrap())
        .unwrap();
    let (tube2, srv2) = spawn_mock_innertube(
        "200 OK",
        r#"{"videoDetails":{"videoId":"vid00000003","title":"動画C","author":"CreatorC"}}"#,
    )
    .await;
    let res2 = resolve_video_channel_with_timeout(
        "vid00000003",
        &db,
        &ytapi,
        &tube2,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(res2.channel_id, None);
    assert_eq!(res2.input.as_deref(), Some("@sample_creator"));
    assert_eq!(res2.channel_title.as_deref(), Some("CreatorC"));
    assert_eq!(res2.title.as_deref(), Some("動画C"));
    srv2.abort();

    // InnerTube が 500 かつ yt-dlp が参照候補なし・チャンネル名のみ返したとき、
    // channel_id / input は None のまま履歴検索用 channel_title / title を返す
    let script_name_only = write_fake_ytdlp(
        "nameonly",
        "@echo off\r\necho {\"channel\":\"NameOnlyCH\",\"title\":\"NameOnlyVideo\"}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"channel\":\"NameOnlyCH\",\"title\":\"NameOnlyVideo\"}'\n",
    );
    db.setting_set(SETTING_YTDLP_PATH, script_name_only.0.to_str().unwrap())
        .unwrap();
    let (tube3, srv3) = spawn_mock_innertube("500 Internal Server Error", "{}").await;
    let res3 = resolve_video_channel_with_timeout(
        "vid00000005",
        &db,
        &ytapi,
        &tube3,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(res3.channel_id, None);
    assert_eq!(res3.input, None);
    assert_eq!(res3.channel_title.as_deref(), Some("NameOnlyCH"));
    assert_eq!(res3.title.as_deref(), Some("NameOnlyVideo"));
    srv3.abort();
}

#[tokio::test]
async fn resolve_video_channel_enforces_fallback_timeout() {
    let script_hang = write_fake_ytdlp(
        "hang",
        "@echo off\r\nping -n 4 127.0.0.1 >nul\r\n",
        "#!/bin/sh\nexec sleep 3\n",
    );
    let db = Db::connect_in_memory().unwrap();
    db.setting_set(SETTING_YTDLP_PATH, script_hang.0.to_str().unwrap())
        .unwrap();
    let (tube, srv) = spawn_mock_innertube("500 Internal Server Error", "{}").await;
    let resolver = YtDlpResolver::new(None);
    let ytapi = YtApi::new(None);
    let started = Instant::now();
    let res = resolve_video_channel_with_timeout(
        "vid00000004",
        &db,
        &ytapi,
        &tube,
        &resolver,
        Duration::from_millis(200),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(res.channel_id.is_none());
    assert!(res.input.is_none());
    assert!(
        elapsed < Duration::from_secs(2),
        "フォールバックタイムアウトが効いていない: {elapsed:?}"
    );
    srv.abort();
}

#[tokio::test]
async fn resolve_video_channel_prefers_ytapi_and_falls_back_to_innertube() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let yt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yt_addr = yt_listener.local_addr().unwrap();
    let yt_srv = tokio::spawn(async move {
        let mut count = 0usize;
        while let Ok((mut stream, _)) = yt_listener.accept().await {
            count += 1;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = if count == 1 {
                let body = r#"{"items":[{"id":"vidyt000001","snippet":{"title":"YtApi Video","channelId":"UCytapi00000000000000001","channelTitle":"YtApi CH"}}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string()
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let (tube, tube_srv) = spawn_mock_innertube(
        "200 OK",
        r#"{"videoDetails":{"videoId":"vidyt000002","title":"Tube Video","channelId":"UCtube000000000000000002","author":"Tube CH"}}"#,
    )
    .await;

    let ytapi = YtApi::with_test_base_url(
        Some("AIzaSyCH_KEY".to_string()),
        format!("http://{yt_addr}"),
    );
    let resolver = YtDlpResolver::new(None);

    let r1 = resolve_video_channel_with_timeout(
        "vidyt000001",
        &db,
        &ytapi,
        &tube,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(r1.channel_id.as_deref(), Some("UCytapi00000000000000001"));
    assert_eq!(r1.channel_title.as_deref(), Some("YtApi CH"));
    assert_eq!(r1.title.as_deref(), Some("YtApi Video"));

    let r2 = resolve_video_channel_with_timeout(
        "vidyt000002",
        &db,
        &ytapi,
        &tube,
        &resolver,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(r2.channel_id.as_deref(), Some("UCtube000000000000000002"));
    assert_eq!(r2.channel_title.as_deref(), Some("Tube CH"));
    assert_eq!(r2.title.as_deref(), Some("Tube Video"));

    yt_srv.abort();
    tube_srv.abort();
}

/// DB-PF-14: `subscribe_channel` の `@handle` 解決（`resolve_channel_ref`）で
/// `YtApi` 成功時は `yt-dlp` 不在でも解決すること、`Ok(None)` / HTTP 404 は `yt-dlp` へ
/// フォールバックせず `feed_not_found` を返すこと、`Unset`/`KeyInvalid`/`QuotaExhausted`/`500` 時のみ
/// `yt-dlp` へフォールバックすることを検証する（FR-99、仕様決定 EE）。
#[tokio::test]
async fn subscribe_channel_handle_prefers_ytapi_and_falls_back() {
    use super::resolve_channel_ref;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use ytb_core::model::ChannelRef;

    let db = Db::connect_in_memory().unwrap();
    let resolver = YtDlpResolver::new(None);

    // yt-dlp が呼ばれたら確実に失敗するダミーパスを設定し、API 成功/NotFound 時の非呼出を保証する
    let failing_script = write_fake_ytdlp(
        "pf14_fail",
        "@echo off\r\nexit /b 1\r\n",
        "#!/bin/sh\nexit 1\n",
    );
    db.setting_set(SETTING_YTDLP_PATH, failing_script.0.to_str().unwrap())
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let mut count = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            count += 1;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let (status, body) = match count {
                1 => ("200 OK", r#"{"items":[{"id":"UCpf14ytapi0000000000001"}]}"#),
                2 => ("200 OK", r#"{"items":[]}"#),
                3 => ("404 Not Found", r#"{"error":{"code":404}}"#),
                _ => ("500 Internal Server Error", r#"{"error":{"code":500}}"#),
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let ytapi =
        YtApi::with_test_base_url(Some("AIzaSyPF_14".to_string()), format!("http://{addr}"));

    // 1) UC ID 入力は API も yt-dlp も使わずそのまま返す
    let direct = resolve_channel_ref(
        ChannelRef::Id("UCdirect0000000000000001".to_string()),
        &db,
        &ytapi,
        &resolver,
    )
    .await
    .unwrap();
    assert_eq!(direct, "UCdirect0000000000000001");

    // 2) YtApi 成功時は yt-dlp 不在相当（失敗スクリプト）でも解決する
    let resolved = resolve_channel_ref(
        ChannelRef::Handle("sample_handle".to_string()),
        &db,
        &ytapi,
        &resolver,
    )
    .await
    .unwrap();
    assert_eq!(resolved, "UCpf14ytapi0000000000001");

    // 以降のケースでフォールバック有無を見分けるため、成功する偽 yt-dlp に差し替える
    let ok_script = write_fake_ytdlp(
        "pf14_ok",
        "@echo off\r\necho {\"channel_id\":\"UCpf14ytdlp0000000000002\"}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"channel_id\":\"UCpf14ytdlp0000000000002\"}'\n",
    );
    db.setting_set(SETTING_YTDLP_PATH, ok_script.0.to_str().unwrap())
        .unwrap();

    // 3) Ok(None)（空 items）は feed_not_found を返し yt-dlp へフォールバックしない
    let err_empty = resolve_channel_ref(
        ChannelRef::Handle("unknown_handle".to_string()),
        &db,
        &ytapi,
        &resolver,
    )
    .await
    .unwrap_err();
    assert_eq!(err_empty.code, "feed_not_found");

    // 4) HTTP 404 も feed_not_found を返し yt-dlp へフォールバックしない
    let err_404 = resolve_channel_ref(
        ChannelRef::Handle("missing_404".to_string()),
        &db,
        &ytapi,
        &resolver,
    )
    .await
    .unwrap_err();
    assert_eq!(err_404.code, "feed_not_found");

    // 5) 500（および続くクールダウン状態）では yt-dlp へフォールバックする
    let fb_500 = resolve_channel_ref(
        ChannelRef::Handle("fallback_500".to_string()),
        &db,
        &ytapi,
        &resolver,
    )
    .await
    .unwrap();
    assert_eq!(fb_500, "UCpf14ytdlp0000000000002");

    // 6) Unset でも yt-dlp へフォールバックする
    let ytapi_unset = YtApi::new(None);
    let fb_unset = resolve_channel_ref(
        ChannelRef::Handle("fallback_unset".to_string()),
        &db,
        &ytapi_unset,
        &resolver,
    )
    .await
    .unwrap();
    assert_eq!(fb_unset, "UCpf14ytdlp0000000000002");

    srv.abort();
}
