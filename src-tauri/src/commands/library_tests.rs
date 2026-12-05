use super::*;
use crate::commands::test_helpers::write_fake_ytdlp;

/// DB-LD-37: プレイリスト名上限 150 文字（Unicode スカラ値単位）の境界検証と、
/// `playlist_import` の `name: None` 分岐における 160 文字→150 文字単純切り詰めを
/// 検証する（FR-7・FR-10、仕様決定 R・DZ）。
#[test]
fn playlist_name_limit_150_and_import_truncation() {
    let ok_150 = "あ".repeat(150);
    let over_151 = "あ".repeat(151);
    let fetched_160 = "あ".repeat(160);

    // 明示指定: 150 文字（マルチバイト）は受理、151 文字は拒否
    assert_eq!(validate_playlist_name(&ok_150).unwrap(), ok_150);
    assert!(validate_playlist_name(&over_151).is_err());
    assert_eq!(
        resolve_imported_playlist_name(Some(&ok_150), None).unwrap(),
        ok_150
    );
    assert!(resolve_imported_playlist_name(Some(&over_151), None).is_err());

    // name: None 分岐: 160 文字の取得タイトルは省略記号なしで先頭 150 文字へ切り詰め
    let truncated = resolve_imported_playlist_name(None, Some(&fetched_160)).unwrap();
    assert_eq!(truncated.chars().count(), 150);
    assert_eq!(truncated, ok_150);

    // 前後空白のトリム後に 150 文字ちょうどなら欠損なくそのまま通る
    let padded = format!("  {ok_150}  ");
    assert_eq!(
        resolve_imported_playlist_name(None, Some(&padded)).unwrap(),
        ok_150
    );

    // 空白のみ・None は既定名へフォールバック
    assert_eq!(
        resolve_imported_playlist_name(None, Some("   ")).unwrap(),
        "取り込みプレイリスト"
    );
    assert_eq!(
        resolve_imported_playlist_name(None, None).unwrap(),
        "取り込みプレイリスト"
    );
}

/// DB-LD-43: `playlist_import`（`import_playlist_with`）で Data API v3 優先取り込み
/// （`yt-dlp` 不在でも成功、非公開除外、`videoOwnerChannelId` 抽出、`published_at` `+00:00` 保存と
/// 既存非 NULL `published_at` 保持、`name: Some` で `playlists.list` スキップ）、全件非公開/空/404 の
/// `invalid_input`（`yt-dlp` 非フォールバック）、`WL`/`HL`/`LL`/`LM`/`RD...` のバイパス、および
/// API 障害時（`500`/`403 quotaExceeded`）の `yt-dlp` フォールバックを検証する（FR-99、仕様決定 EE）。
#[tokio::test]
async fn playlist_import_prefers_ytapi_and_falls_back() {
    use std::collections::VecDeque;
    use std::sync::{Arc as StdArc, Mutex as StdMutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    assert!(is_api_unsupported_playlist_id("WL"));
    assert!(is_api_unsupported_playlist_id("hl"));
    assert!(is_api_unsupported_playlist_id("lm"));
    assert!(is_api_unsupported_playlist_id("LLxyz"));
    assert!(is_api_unsupported_playlist_id("RDMMabc"));
    assert!(!is_api_unsupported_playlist_id("PL12345"));

    let db = Db::connect_in_memory().unwrap();
    let resolver = YtDlpResolver::new(None);

    // 既存動画を 2 件投入: 1 件は非 NULL published_at あり、もう 1 件は NULL
    let seed_pl = db.playlist_create("Seed").unwrap();
    db.playlist_add_many_with_published(
        seed_pl.id,
        &[
            PlaylistImportItem {
                video: VideoRef {
                    video_id: "existPub001".to_string(),
                    title: "Existing Pub".to_string(),
                    channel_id: None,
                    channel_title: None,
                    thumbnail_url: None,
                },
                published_at: Some("2024-01-01T00:00:00+00:00".to_string()),
            },
            PlaylistImportItem {
                video: VideoRef {
                    video_id: "nullPub0002".to_string(),
                    title: "Null Pub".to_string(),
                    channel_id: None,
                    channel_title: None,
                    thumbnail_url: None,
                },
                published_at: None,
            },
        ],
    )
    .unwrap();

    let recorded: StdArc<StdMutex<Vec<String>>> = StdArc::new(StdMutex::new(Vec::new()));
    let rec_clone = StdArc::clone(&recorded);
    let replies: StdArc<StdMutex<VecDeque<(u16, String)>>> =
        StdArc::new(StdMutex::new(VecDeque::from(vec![
            // 1) name: None 取り込み: playlists.list
            (
                200,
                r#"{"items":[{"snippet":{"title":"  API Playlist  "}}]}"#.to_string(),
            ),
            // 2) playlistItems.list (existPub001 + nullPub0002 + private 1件)
            (
                200,
                r#"{"items":[
                    {"snippet":{"title":"Updated 1","channelId":"UCowner00000000000000001","videoOwnerChannelId":"UCvideo00000000000000001","videoOwnerChannelTitle":"Video CH 1","resourceId":{"videoId":"existPub001"}},"contentDetails":{"videoId":"existPub001","videoPublishedAt":"2026-05-01T00:00:00Z"},"status":{"privacyStatus":"public"}},
                    {"snippet":{"title":"Updated 2","videoOwnerChannelId":"UCvideo00000000000000002","videoOwnerChannelTitle":"Video CH 2","resourceId":{"videoId":"nullPub0002"}},"contentDetails":{"videoId":"nullPub0002","videoPublishedAt":"2026-05-02T12:00:00Z"},"status":{"privacyStatus":"unlisted"}},
                    {"snippet":{"title":"Hidden","resourceId":{"videoId":"privVid0003"}},"status":{"privacyStatus":"private"}}
                ]}"#
                    .to_string(),
            ),
            // 3) name: Some 取り込み: playlists.list スキップされ直接 playlistItems.list
            (
                200,
                r#"{"items":[{"snippet":{"title":"Named V","resourceId":{"videoId":"namedVid004"}},"contentDetails":{"videoPublishedAt":"2026-05-03T00:00:00Z"},"status":{"privacyStatus":"public"}}]}"#
                    .to_string(),
            ),
            // 4) 全件 private (name: Some) -> empty items -> invalid_input
            (
                200,
                r#"{"items":[{"snippet":{"title":"Priv","resourceId":{"videoId":"privOnly005"}},"status":{"privacyStatus":"private"}}]}"#
                    .to_string(),
            ),
            // 5) playlists.list 空 items -> NotFound -> invalid_input
            (200, r#"{"items":[]}"#.to_string()),
            // 6) playlistItems.list 404 -> NotFound -> invalid_input
            (404, r#"{"error":{"code":404}}"#.to_string()),
            // 7) 500 -> yt-dlp フォールバック
            (500, r#"{"error":{"code":500}}"#.to_string()),
            // 8) 403 quotaExceeded -> yt-dlp フォールバック
            (
                403,
                r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
            ),
        ])));
    let rep_clone = StdArc::clone(&replies);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let line = req.lines().next().unwrap_or_default().to_string();
            rec_clone.lock().unwrap().push(line);
            let (status, body) = rep_clone
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, r#"{"items":[]}"#.to_string()));
            let reason = match status {
                200 => "OK",
                403 => "Forbidden",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let ytapi =
        YtApi::with_test_base_url(Some("AIzaSyLD_43".to_string()), format!("http://{addr}"));

    // 1 & 2) yt-dlp 失敗スクリプト下でも API 経由取り込みが成功し、COALESCE が効く
    let fail_script = write_fake_ytdlp(
        "ld43_fail",
        "@echo off\r\nexit /b 1\r\n",
        "#!/bin/sh\nexit 1\n",
    );
    db.setting_set(
        ytb_core::yt::SETTING_YTDLP_PATH,
        fail_script.0.to_str().unwrap(),
    )
    .unwrap();

    let pl1 = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLapi001",
        None,
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl1.name, "API Playlist");
    assert_eq!(pl1.item_count, 2);
    let entries1 = db.playlist_items(pl1.id).unwrap();
    assert_eq!(entries1[0].video_id, "existPub001");
    assert_eq!(
        entries1[0].channel_id.as_deref(),
        Some("UCvideo00000000000000001")
    );
    // 既存の非 NULL published_at が保持されること
    assert_eq!(
        entries1[0].published_at.as_deref(),
        Some("2024-01-01T00:00:00+00:00")
    );
    // 元々 NULL だった行には API からの +00:00 が補完されること
    assert_eq!(entries1[1].video_id, "nullPub0002");
    assert_eq!(
        entries1[1].published_at.as_deref(),
        Some("2026-05-02T12:00:00+00:00")
    );

    // name: Some 指定時は playlists.list をスキップする
    let pl2 = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLapi002",
        Some("Explicit Name"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl2.name, "Explicit Name");
    assert_eq!(pl2.item_count, 1);
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].contains("/playlists?"));
        assert!(reqs[1].contains("/playlistItems?"));
        assert!(reqs[2].contains("/playlistItems?"));
    }

    // 以降の異常系・バイパス・フォールバック検証のため成功する偽 yt-dlp に差し替える
    let ok_script = write_fake_ytdlp(
        "ld43_ok",
        "@echo off\r\necho {\"title\":\"Fallback PL\",\"entries\":[{\"id\":\"fbVid000001\",\"title\":\"FB Video\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"FB CH\"}]}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"title\":\"Fallback PL\",\"entries\":[{\"id\":\"fbVid000001\",\"title\":\"FB Video\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"FB CH\"}]}'\n",
    );
    db.setting_set(
        ytb_core::yt::SETTING_YTDLP_PATH,
        ok_script.0.to_str().unwrap(),
    )
    .unwrap();

    // 全件 private / playlists.list 空 / 404 は yt-dlp へフォールバックせず invalid_input
    let e_priv = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLprivOnly",
        Some("PrivOnly"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap_err();
    assert_eq!(e_priv.code, "invalid_input");

    let e_empty = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLemptyMeta",
        None,
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap_err();
    assert_eq!(e_empty.code, "invalid_input");

    let e_404 = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLnotFound404",
        Some("NF404"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap_err();
    assert_eq!(e_404.code, "invalid_input");

    // WL / HL / LL / LM / RD... は ytapi を呼ばず yt-dlp へ直行する
    let before_bypass_reqs = recorded.lock().unwrap().len();
    let pl_wl = import_playlist_with(
        "https://www.youtube.com/playlist?list=WL",
        None,
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl_wl.name, "Fallback PL");
    let pl_rd = import_playlist_with(
        "https://www.youtube.com/watch?v=fbVid000001&list=RDfbVid000001",
        Some("Radio Mix"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl_rd.name, "Radio Mix");
    assert_eq!(recorded.lock().unwrap().len(), before_bypass_reqs);

    // 500（Cooldown 入り）で yt-dlp フォールバック
    let pl_500 = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLerr500",
        None,
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl_500.name, "Fallback PL");

    // 403 quotaExceeded（別インスタンスで検証）で yt-dlp フォールバック
    let ytapi_q =
        YtApi::with_test_base_url(Some("AIzaSyLD_43_Q".to_string()), format!("http://{addr}"));
    let pl_q = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLerrQuota",
        Some("Quota FB"),
        &ytapi_q,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(pl_q.name, "Quota FB");

    srv.abort();
}

/// DB-LD-47: `import_playlist_with` による `source_list_id` / `+00:00` `synced_at` 永続化と、
/// `sync_playlist_with` による差分追記同期（`/playlists` スキップ・新規のみ追記・`added_count` 返却・
/// `FR-11` 並びと `queue_state.current_index` 維持・手動リスト即時拒否・HTTP 404 非フォールバック・
/// HTTP 200 空 0 件非破壊更新・`WL`/`RD...` と 500/403 時 `yt-dlp` フォールバック）を検証する
/// （FR-101、仕様決定 EG）。
#[tokio::test]
async fn playlist_import_persists_sync_meta_and_playlist_sync_appends_diff() {
    use std::collections::VecDeque;
    use std::sync::{Arc as StdArc, Mutex as StdMutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let db = Db::connect_in_memory().unwrap();
    let resolver = YtDlpResolver::new(None);

    let recorded: StdArc<StdMutex<Vec<String>>> = StdArc::new(StdMutex::new(Vec::new()));
    let rec_clone = StdArc::clone(&recorded);
    let replies: StdArc<StdMutex<VecDeque<(u16, String)>>> =
        StdArc::new(StdMutex::new(VecDeque::from(vec![
            // 1) import_playlist_with (name: None): playlists.list
            (
                200,
                r#"{"items":[{"snippet":{"title":"Sync PL"}}]}"#.to_string(),
            ),
            // 2) import_playlist_with: playlistItems.list (v1, v2)
            (
                200,
                r#"{"items":[
                    {"snippet":{"title":"V1","videoOwnerChannelId":"UCsync000000000000000001","resourceId":{"videoId":"syncVid0001"}},"contentDetails":{"videoPublishedAt":"2026-05-01T00:00:00Z"},"status":{"privacyStatus":"public"}},
                    {"snippet":{"title":"V2","videoOwnerChannelId":"UCsync000000000000000002","resourceId":{"videoId":"syncVid0002"}},"contentDetails":{"videoPublishedAt":"2026-05-02T00:00:00Z"},"status":{"privacyStatus":"unlisted"}}
                ]}"#
                    .to_string(),
            ),
            // 3) sync_playlist_with #1: /playlists スキップされ /playlistItems のみ (v2 既存 + v3 新規 + private)
            (
                200,
                r#"{"items":[
                    {"snippet":{"title":"V2 Renamed","resourceId":{"videoId":"syncVid0002"}},"status":{"privacyStatus":"public"}},
                    {"snippet":{"title":"V3 New","videoOwnerChannelId":"UCsync000000000000000003","resourceId":{"videoId":"syncVid0003"}},"contentDetails":{"videoPublishedAt":"2026-05-03T00:00:00Z"},"status":{"privacyStatus":"public"}},
                    {"snippet":{"title":"Priv","resourceId":{"videoId":"syncPriv004"}},"status":{"privacyStatus":"private"}}
                ]}"#
                    .to_string(),
            ),
            // 4) sync_playlist_with #2 (HTTP 200 全件 private -> 0 件非破壊更新)
            (
                200,
                r#"{"items":[{"snippet":{"title":"Priv Only","resourceId":{"videoId":"syncPriv005"}},"status":{"privacyStatus":"private"}}]}"#
                    .to_string(),
            ),
            // 5) sync_playlist_with #3 (HTTP 404 -> invalid_input、yt-dlp 非フォールバック)
            (404, r#"{"error":{"code":404}}"#.to_string()),
            // 6) sync_playlist_with #4 (HTTP 403 playlistItemsNotAccessible -> yt-dlp フォールバック)
            (
                403,
                r#"{"error":{"errors":[{"reason":"playlistItemsNotAccessible"}]}}"#.to_string(),
            ),
            // 7) sync_playlist_with #5 (HTTP 500 -> yt-dlp フォールバック)
            (500, r#"{"error":{"code":500}}"#.to_string()),
        ])));
    let rep_clone = StdArc::clone(&replies);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let line = req.lines().next().unwrap_or_default().to_string();
            rec_clone.lock().unwrap().push(line);
            let (status, body) = rep_clone
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, r#"{"items":[]}"#.to_string()));
            let reason = match status {
                200 => "OK",
                403 => "Forbidden",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let ytapi =
        YtApi::with_test_base_url(Some("AIzaSyLD_47".to_string()), format!("http://{addr}"));
    let fail_script = write_fake_ytdlp(
        "ld47_fail",
        "@echo off\r\nexit /b 1\r\n",
        "#!/bin/sh\nexit 1\n",
    );
    db.setting_set(
        ytb_core::yt::SETTING_YTDLP_PATH,
        fail_script.0.to_str().unwrap(),
    )
    .unwrap();

    // 1) import_playlist_with が source_list_id と +00:00 synced_at を保存する
    let imported = import_playlist_with(
        "https://www.youtube.com/playlist?list=PLsyncTarget01",
        None,
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(imported.name, "Sync PL");
    assert_eq!(imported.item_count, 2);
    assert_eq!(imported.source_list_id.as_deref(), Some("PLsyncTarget01"));
    let imported_ts = imported.synced_at.as_deref().unwrap();
    assert!(imported_ts.ends_with("+00:00"), "ts={imported_ts}");
    assert!(crate::util::iso8601_ms(imported_ts).is_some());

    // 手動追加 + FR-11 並べ替え + queue_state.current_index 保存
    db.playlist_add(
        imported.id,
        &VideoRef {
            video_id: "manualVid99".to_string(),
            title: "Manual".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        },
    )
    .unwrap();
    db.playlist_reorder(
        imported.id,
        &[
            "manualVid99".to_string(),
            "syncVid0002".to_string(),
            "syncVid0001".to_string(),
        ],
    )
    .unwrap();
    db.queue_playlist_save(imported.id, 1).unwrap();

    // 2) sync_playlist_with: /playlists を呼ばず /playlistItems のみ、新規 1 件のみ末尾追加
    let reqs_before_sync = recorded.lock().unwrap().len();
    let outcome1 = sync_playlist_with(imported.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(outcome1.added_count, 1);
    assert_eq!(outcome1.playlist.item_count, 4);
    assert!(outcome1
        .playlist
        .synced_at
        .as_deref()
        .unwrap()
        .ends_with("+00:00"));
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len() - reqs_before_sync, 1);
        assert!(reqs[reqs_before_sync].contains("/playlistItems?"));
    }
    let entries = db.playlist_items(imported.id).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| e.video_id.as_str())
            .collect::<Vec<_>>(),
        ["manualVid99", "syncVid0002", "syncVid0001", "syncVid0003"]
    );
    assert_eq!(db.queue_playlist_load().unwrap()[0].current_index, 1);

    // 3) HTTP 200 有効 0 件でも非破壊・added_count=0 で成功
    let outcome_zero = sync_playlist_with(imported.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(outcome_zero.added_count, 0);
    assert_eq!(outcome_zero.playlist.item_count, 4);

    // 4) 手動作成リスト (source_list_id == None) は通信せず即座に invalid_input
    let manual_pl = db.playlist_create("Manual Only").unwrap();
    let reqs_before_manual = recorded.lock().unwrap().len();
    let err_manual = sync_playlist_with(manual_pl.id, &ytapi, &resolver, &db)
        .await
        .unwrap_err();
    assert_eq!(err_manual.code, "invalid_input");
    assert_eq!(recorded.lock().unwrap().len(), reqs_before_manual);

    // 不正 ID / 不在 ID
    let err_bad_id = sync_playlist_with(0, &ytapi, &resolver, &db)
        .await
        .unwrap_err();
    assert_eq!(err_bad_id.code, "invalid_input");
    let err_missing = sync_playlist_with(99999, &ytapi, &resolver, &db)
        .await
        .unwrap_err();
    assert_eq!(err_missing.code, "db");

    // 5) 成功する偽 yt-dlp に差し替えても 404 はフォールバックせず invalid_input
    let ok_script = write_fake_ytdlp(
        "ld47_ok",
        "@echo off\r\necho {\"title\":\"FB\",\"entries\":[{\"id\":\"fbSync00001\",\"title\":\"FB Sync\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"FB CH\"}]}\r\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"title\":\"FB\",\"entries\":[{\"id\":\"fbSync00001\",\"title\":\"FB Sync\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"FB CH\"}]}'\n",
    );
    db.setting_set(
        ytb_core::yt::SETTING_YTDLP_PATH,
        ok_script.0.to_str().unwrap(),
    )
    .unwrap();

    let err_404 = sync_playlist_with(imported.id, &ytapi, &resolver, &db)
        .await
        .unwrap_err();
    assert_eq!(err_404.code, "invalid_input");
    // 404 で yt-dlp の fbSync00001 が混入していないこと
    assert_eq!(db.playlist_items(imported.id).unwrap().len(), 4);

    // 6) 403 playlistItemsNotAccessible -> yt-dlp フォールバックで fbSync00001 を追記
    let outcome_403 = sync_playlist_with(imported.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(outcome_403.added_count, 1);
    assert_eq!(outcome_403.playlist.item_count, 5);

    // 7) 500 -> yt-dlp フォールバック（fbSync00001 は登録済みなので added_count=0）
    let outcome_500 = sync_playlist_with(imported.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(outcome_500.added_count, 0);

    // 8) WL / RD... 取り込み時は source_list_id 保存、同期時も ytapi バイパスで yt-dlp 直行
    //    動画 ID 起点の RD... は watch?v=<id>&list=RD<id> を組み立てて渡すこと
    assert_eq!(
        build_playlist_sync_url("WL"),
        "https://www.youtube.com/playlist?list=WL"
    );
    assert_eq!(
        build_playlist_sync_url("RDfbVid000001"),
        "https://www.youtube.com/watch?v=fbVid000001&list=RDfbVid000001"
    );
    assert_eq!(
        build_playlist_sync_url("RDAMVMfbVid000001"),
        "https://www.youtube.com/watch?v=fbVid000001&list=RDAMVMfbVid000001"
    );
    assert_eq!(
        build_playlist_sync_url("RDCLAK5uy_abc123"),
        "https://www.youtube.com/playlist?list=RDCLAK5uy_abc123"
    );

    let reqs_before_wl = recorded.lock().unwrap().len();
    let wl_pl = import_playlist_with(
        "https://www.youtube.com/playlist?list=WL",
        Some("Watch Later"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(wl_pl.source_list_id.as_deref(), Some("WL"));
    assert!(wl_pl.synced_at.as_deref().unwrap().ends_with("+00:00"));
    let wl_sync = sync_playlist_with(wl_pl.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(wl_sync.added_count, 0);
    assert_eq!(recorded.lock().unwrap().len(), reqs_before_wl);

    // 動画 ID を含む RD 系ミックス URL の取り込みと同期（引数 URL 検証付き偽 yt-dlp）
    let rd_script = write_fake_ytdlp(
        "ld47_rd_url",
        "@echo off\r\nif \"%~1\"==\"https://www.youtube.com/watch?v=fbVid000001&list=RDfbVid000001\" (\r\n  echo {\"title\":\"RD\",\"entries\":[{\"id\":\"rdMixVid001\",\"title\":\"RD Mix\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"RD CH\"}]}\r\n  exit /b 0\r\n)\r\nexit /b 1\r\n",
        "#!/bin/sh\nif [ \"$1\" = \"https://www.youtube.com/watch?v=fbVid000001&list=RDfbVid000001\" ]; then\n  printf '%s\\n' '{\"title\":\"RD\",\"entries\":[{\"id\":\"rdMixVid001\",\"title\":\"RD Mix\",\"channel_id\":\"UCfb00000000000000000001\",\"channel\":\"RD CH\"}]}'\n  exit 0\nfi\nexit 1\n",
    );
    db.setting_set(
        ytb_core::yt::SETTING_YTDLP_PATH,
        rd_script.0.to_str().unwrap(),
    )
    .unwrap();
    let rd_pl = import_playlist_with(
        "https://www.youtube.com/watch?v=fbVid000001&list=RDfbVid000001",
        Some("Radio Mix Sync"),
        &ytapi,
        &resolver,
        &db,
    )
    .await
    .unwrap();
    assert_eq!(rd_pl.source_list_id.as_deref(), Some("RDfbVid000001"));
    let rd_sync = sync_playlist_with(rd_pl.id, &ytapi, &resolver, &db)
        .await
        .unwrap();
    assert_eq!(rd_sync.added_count, 0);
    assert_eq!(recorded.lock().unwrap().len(), reqs_before_wl);

    srv.abort();
}
