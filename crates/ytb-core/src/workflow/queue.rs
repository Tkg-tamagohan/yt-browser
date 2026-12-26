//! キューの永続化・プレイリスト保存と拡張からのメタ補完の共通ワークフロー
//! （FR-29・FR-30・FR-47・FR-48、仕様決定 AX・AY・BX・BY）。

use crate::db::Db;
use crate::innertube::InnerTube;
use crate::metaresolve::MetaResolver;
use crate::model::{
    MediaId, Playlist, PlaylistQueueState, QueueItem, QueueSnapshot, ServiceKind, VideoRef,
};
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::ytapi::{QuotaBucket, YtApi};

use super::{parse_video_id, run_db, validate_playlist_name, validate_video_ref, WorkflowError};

/// `queue_save` / `queue_save_as_playlist` に受け付ける項目数の上限。
pub const MAX_QUEUE_ITEMS: usize = 1000;
/// キュー項目の各文字列の上限（`videos.title` の入力値と同じ扱い）。
pub const MAX_QUEUE_TEXT_LEN: usize = 1024;

/// `queue_save`（FR-30、仕様決定 AY）。一時キューの項目列と現在位置を全置換で保存する。
pub async fn queue_save(
    mut items: Vec<QueueItem>,
    current_index: i64,
    db: &Db,
) -> Result<(), WorkflowError> {
    if items.len() > MAX_QUEUE_ITEMS {
        return Err(WorkflowError::invalid_input(
            "キューの項目数が上限を超えています",
        ));
    }
    for item in items.iter_mut() {
        item.video_id = parse_video_id(&item.video_id)?;
        let too_long =
            |s: &Option<String>| s.as_deref().unwrap_or("").chars().count() > MAX_QUEUE_TEXT_LEN;
        if item.title.chars().count() > MAX_QUEUE_TEXT_LEN
            || too_long(&item.channel_title)
            || too_long(&item.thumbnail_url)
        {
            return Err(WorkflowError::invalid_input(
                "キュー項目の文字列が長すぎます",
            ));
        }
    }
    run_db(db, move |db| {
        db.queue_save(&items, current_index)?;
        Ok(())
    })
    .await
}

/// `queue_load`（FR-30、仕様決定 AY）。起動時の一時キュー復元用。
pub async fn queue_load(db: &Db) -> Result<QueueSnapshot, WorkflowError> {
    run_db(db, |db| Ok(db.queue_load()?)).await
}

/// `queue_save_as_playlist`（FR-47、仕様決定 BX）。
/// 選択中キューの項目を順序どおり新規プレイリストへ複製し、
/// 成功時は `meta_resolver.wake_now()` と `library://playlists_changed` 通知を行う。
pub async fn queue_save_as_playlist(
    name: &str,
    mut items: Vec<VideoRef>,
    db: &Db,
    meta_resolver: &MetaResolver,
    event_sink: &dyn EventSink,
) -> Result<Playlist, WorkflowError> {
    let name = validate_playlist_name(name)?;
    if items.is_empty() {
        return Err(WorkflowError::invalid_input("キューが空です"));
    }
    if items.len() > MAX_QUEUE_ITEMS {
        return Err(WorkflowError::invalid_input(
            "キューの項目数が上限を超えています",
        ));
    }
    for v in items.iter_mut() {
        v.video_id = validate_video_ref(v)?;
    }
    let playlist = run_db(db, move |db| {
        Ok(db.playlist_create_with_items(&name, items.iter().map(|v| (v, None)), None)?)
    })
    .await?;
    if playlist.item_count > 0 {
        meta_resolver.wake_now();
    }
    emit_event(
        event_sink,
        AppEvent::LibraryPlaylistsChanged(Some(playlist.clone())),
    );
    Ok(playlist)
}

/// `queue_playlist_save`（FR-48、仕様決定 BY）。プレイリストキューの現在位置を保存する。
pub async fn queue_playlist_save(
    playlist_id: i64,
    current_index: i64,
    db: &Db,
) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| {
        db.queue_playlist_save(playlist_id, current_index)?;
        Ok(())
    })
    .await
}

/// `queue_playlist_clear`（FR-48）。保存済みのプレイリストキュー行を消す（冪等）。
pub async fn queue_playlist_clear(playlist_id: i64, db: &Db) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| {
        db.queue_playlist_clear(playlist_id)?;
        Ok(())
    })
    .await
}

/// `queue_playlist_load`（FR-48）。起動時のプレイリストキュー復元用。
pub async fn queue_playlist_load(db: &Db) -> Result<Vec<PlaylistQueueState>, WorkflowError> {
    run_db(db, |db| Ok(db.queue_playlist_load()?)).await
}

/// `video_meta_lookup`（FR-29、仕様決定 AX）。`videos` 台帳 → `watch_history` の順で補完する。
pub async fn video_meta_lookup(video_id: &str, db: &Db) -> Result<Option<VideoRef>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| Ok(db.video_meta_lookup(&id)?)).await
}

/// `video_meta_resolve`（FR-29・FR-98、仕様決定 BD・ED）。
/// YouTube Data API v3 優先 → 失敗/欠落時 InnerTube `player` で遅延解決する。
pub async fn video_meta_resolve(
    video_id: &str,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<Option<VideoRef>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    fetch_video_meta(&id, ytapi, innertube).await
}

/// 遅延解決したメタを既存の `videos` 台帳行へ反映する（`playlist_items` には触れない）。
/// ロック外 `.await` 越えの整数行 ID 再書き込みや削除済み項目の復活を防ぐため、
/// 文字列主キー `video_id` の既存行のみを更新し、更新時だけ `meta_resolver.wake_now()` を呼ぶ。
pub async fn video_enrich_existing(
    mut video: VideoRef,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<bool, WorkflowError> {
    video.video_id = validate_video_ref(&video)?;
    let updated = run_db(db, move |db| Ok(db.video_enrich_existing(&video)?)).await?;
    if updated {
        meta_resolver.wake_now();
    }
    Ok(updated)
}

/// 内部実装: YtApi → InnerTube フォールバックで動画メタを解決する。
pub async fn fetch_video_meta(
    video_id: &str,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<Option<VideoRef>, WorkflowError> {
    let trimmed = video_id.trim();
    if MediaId::parse(trimmed)
        .or_else(|| MediaId::parse_url(trimmed))
        .is_some_and(|m| m.service() != ServiceKind::YouTube)
        || trimmed.starts_with("tw:")
    {
        return Ok(None);
    }
    if ytapi.can_use(QuotaBucket::Shared) {
        match ytapi.videos_list(&[video_id]).await {
            Ok(mut map) => {
                if let Some(item) = map.remove(video_id) {
                    if !item.video_ref.title.trim().is_empty() {
                        return Ok(Some(item.video_ref));
                    }
                }
            }
            Err(e) => {
                let _ = e.should_fallback();
            }
        }
    }
    Ok(innertube.video_meta(video_id).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// WFQ-01: `fetch_video_meta` が YtApi を優先し、欠落時に InnerTube へフォールバックする。
    #[tokio::test]
    async fn wfq_01_fetch_video_meta_prefers_ytapi_and_falls_back_to_innertube() {
        let yt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let yt_addr = yt_listener.local_addr().unwrap();
        let yt_srv = tokio::spawn(async move {
            let mut count = 0usize;
            while let Ok((mut stream, _)) = yt_listener.accept().await {
                count += 1;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = if count == 1 {
                    let body = r#"{"items":[{"id":"dQw4w9WgXcQ","snippet":{"title":"YtApi Title","channelId":"UCq00000000000000000001","channelTitle":"YtApi CH"}}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"items\":[]}".to_string()
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let tube_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tube_addr = tube_listener.local_addr().unwrap();
        let tube_srv = tokio::spawn(async move {
            let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
            while let Ok((mut stream, _)) = tube_listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET ") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    )
                } else {
                    let body = r#"{"videoDetails":{"videoId":"dQw4w9WgXcQ","title":"InnerTube Title","channelId":"UCtube00000000000000001","author":"Tube CH"}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let ytapi = YtApi::with_test_base_url(
            Some("AIzaSyMETA_KEY".to_string()),
            format!("http://{yt_addr}"),
        );
        let tube = InnerTube::with_test_urls(
            format!("http://{tube_addr}/watch"),
            format!("http://{tube_addr}/api"),
            Duration::from_secs(5),
        );

        let first = fetch_video_meta("dQw4w9WgXcQ", &ytapi, &tube)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.title, "YtApi Title");
        assert_eq!(first.channel_id.as_deref(), Some("UCq00000000000000000001"));

        let second = fetch_video_meta("dQw4w9WgXcQ", &ytapi, &tube)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.title, "InnerTube Title");

        yt_srv.abort();
        tube_srv.abort();
    }

    /// WFQ-02: `queue_save` / `queue_load` と `queue_playlist_*` の境界検証・往復。
    #[tokio::test]
    async fn wfq_02_queue_save_load_and_playlist_validation() {
        let db = Db::connect_in_memory().unwrap();
        let items = vec![QueueItem {
            uid: 10,
            video_id: "https://youtu.be/dQw4w9WgXcQ".into(),
            title: "Sample".into(),
            channel_title: Some("CH".into()),
            thumbnail_url: None,
        }];
        queue_save(items, 0, &db).await.unwrap();
        let snap = queue_load(&db).await.unwrap();
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.items[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(snap.items[0].uid, 10);

        // 不正 playlist_id は拒否
        assert!(matches!(
            queue_playlist_save(0, 0, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            queue_playlist_clear(-1, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }

    /// WFQ-03: `video_enrich_existing` が削除済みプレイリスト項目を復活させず、
    /// 未存在動画（インポート置換後等）も新規挿入しないことを検証する。
    #[tokio::test]
    async fn wfq_03_video_enrich_existing_updates_only_existing_video_without_resurrecting_playlist_item(
    ) {
        let db = Db::connect_in_memory().unwrap();
        let pl = db.playlist_create("PL").unwrap();
        let fallback = VideoRef {
            video_id: "dQw4w9WgXcQ".into(),
            title: "dQw4w9WgXcQ".into(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        };
        db.playlist_add(pl.id, &fallback).unwrap();
        // 遅延メタ解決完了前にユーザーがプレイリストから削除した想定
        db.playlist_remove(pl.id, "dQw4w9WgXcQ").unwrap();

        let resolved = VideoRef {
            video_id: "dQw4w9WgXcQ".into(),
            title: "Resolved Title".into(),
            channel_id: Some("UCtest000000000000000001".into()),
            channel_title: Some("Resolved CH".into()),
            thumbnail_url: None,
        };
        assert!(db.video_enrich_existing(&resolved).unwrap());
        // videos 台帳のメタは補完されるが、削除済み playlist_items は復活しない
        let meta = db.video_meta_lookup("dQw4w9WgXcQ").unwrap().unwrap();
        assert_eq!(meta.title, "Resolved Title");
        assert!(db.playlist_items(pl.id).unwrap().is_empty());

        // 存在しない動画（import_dump で別 DB へ置換された後等）は何も挿入しない
        let missing = VideoRef {
            video_id: "jNQXAC9IVRw".into(),
            title: "Should Not Insert".into(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        };
        assert!(!db.video_enrich_existing(&missing).unwrap());
        assert!(db.video_meta_lookup("jNQXAC9IVRw").unwrap().is_none());
    }

    /// A-2: `queue_save_as_playlist` が単一トランザクションで作成し、
    /// 重複項目を除いた実件数を返却することを検証する。
    #[tokio::test]
    async fn wfq_04_queue_save_as_playlist_is_atomic_and_dedupes() {
        let db = Db::connect_in_memory().unwrap();
        let meta = MetaResolver::new_test_no_net(
            db.clone(),
            Arc::new(YtApi::new(None)),
            Arc::new(InnerTube::with_test_urls(
                "http://127.0.0.1:9/watch".to_string(),
                "http://127.0.0.1:9/api".to_string(),
                std::time::Duration::from_millis(100),
            )),
        );
        let events = crate::ports::NoopEventSink;
        let items = vec![
            VideoRef {
                video_id: "dQw4w9WgXcQ".into(),
                title: "First".into(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            },
            VideoRef {
                video_id: "https://youtu.be/dQw4w9WgXcQ".into(),
                title: "Dup".into(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            },
            VideoRef {
                video_id: "jNQXAC9IVRw".into(),
                title: "Second".into(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            },
        ];
        let pl = queue_save_as_playlist("  キュー保存  ", items, &db, &meta, &events)
            .await
            .unwrap();
        assert_eq!(pl.name, "キュー保存");
        assert_eq!(pl.item_count, 2);
        let stored = db.playlist_items(pl.id).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(stored[1].video_id, "jNQXAC9IVRw");
    }

    /// WFQ-04: Twitch メディアは `video_meta_resolve` / `fetch_video_meta` で
    /// YouTube 外部呼び出しを発火せず `Ok(None)` を返す。
    #[tokio::test]
    async fn wfq_04_twitch_skips_youtube_video_meta_resolve() {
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
            assert!(video_meta_resolve(input, &ytapi, &tube)
                .await
                .unwrap()
                .is_none());
            assert!(fetch_video_meta(input, &ytapi, &tube)
                .await
                .unwrap()
                .is_none());
        }
        for raw in [
            "  tw:vod:123456789  ",
            "  https://www.twitch.tv/videos/123456789  ",
            "tw:live:BAD",
        ] {
            assert!(fetch_video_meta(raw, &ytapi, &tube)
                .await
                .unwrap()
                .is_none());
        }

        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }
}
