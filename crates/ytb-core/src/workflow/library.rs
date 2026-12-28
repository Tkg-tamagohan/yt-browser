//! 履歴・お気に入り・あとで見る・統計・横断検索の共通ワークフロー（FR-7・FR-52・FR-54・FR-59・FR-60・FR-61・FR-65）。

use crate::db::Db;
use crate::metaresolve::MetaResolver;
use crate::model::{
    FavoriteEntry, HistoryCursor, HistoryPage, HistoryStats, LibrarySearchItem, VideoRef,
    WatchHistory, WatchLaterEntry,
};

use super::{parse_video_id, run_db, validate_video_ref, WorkflowError, MAX_VIDEO_FIELD_LEN};

/// 履歴一覧の既定件数（上限 1000）。
pub const HISTORY_LIST_LIMIT: u32 = 500;
/// 履歴一覧・横断検索の上限件数。
pub const LIBRARY_MAX_LIMIT: u32 = 1000;
/// 横断検索の既定件数（上限 1000）。
pub const LIBRARY_SEARCH_LIMIT: u32 = 200;

/// 動画 1 件分の視聴履歴を取得する。`video_id` は 11 文字 ID へ正規化する。
pub async fn history_get(video_id: &str, db: &Db) -> Result<Option<WatchHistory>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| Ok(db.history_get(&id)?)).await
}

/// `history_list`（FR-7・FR-52・FR-61）。新しく見た順のページング＋部分一致絞り込み。
/// `limit` 省略時は `HISTORY_LIST_LIMIT`（500）、上限 `LIBRARY_MAX_LIMIT`（1000）。
pub async fn history_list(
    cursor: Option<HistoryCursor>,
    query: Option<String>,
    limit: Option<u32>,
    db: &Db,
) -> Result<HistoryPage, WorkflowError> {
    history_list_for_service(cursor, query, None, limit, db).await
}

/// サービス絞り込み付きの `history_list`（#703 案 B）。
/// `limit` 省略時は `HISTORY_LIST_LIMIT`（500）、上限 `LIBRARY_MAX_LIMIT`（1000）。
pub async fn history_list_for_service(
    cursor: Option<HistoryCursor>,
    query: Option<String>,
    service: Option<String>,
    limit: Option<u32>,
    db: &Db,
) -> Result<HistoryPage, WorkflowError> {
    let limit = limit.unwrap_or(HISTORY_LIST_LIMIT).min(LIBRARY_MAX_LIMIT);
    run_db(db, move |db| {
        Ok(db.history_list_for_service(
            cursor.as_ref(),
            query.as_deref(),
            service.as_deref(),
            limit,
        )?)
    })
    .await
}

/// `history_remove`（FR-7・FR-54）。
/// 削除した行のスナップショットを返す（トースト「元に戻す」→ `history_restore` の入力）。
/// 対象行が無ければ `Ok(None)`。
pub async fn history_remove(
    video_id: &str,
    db: &Db,
) -> Result<Option<WatchHistory>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| Ok(db.history_remove(&id)?)).await
}

/// `history_restore`（FR-54）。
/// `history_remove` が返したスナップショットをそのまま受け取り、
/// 削除前の行（最終視聴日時・再生位置・視聴済みを含む全列）を復元する。
pub async fn history_restore(mut entry: WatchHistory, db: &Db) -> Result<(), WorkflowError> {
    if entry.title.chars().count() > MAX_VIDEO_FIELD_LEN {
        return Err(WorkflowError::invalid_input("タイトルが長すぎます"));
    }
    let id = parse_video_id(&entry.video_id)?;
    entry.video_id = id;
    run_db(db, move |db| {
        db.history_restore(&entry)?;
        Ok(())
    })
    .await
}

/// `history_stats`（FR-65）。`watch_history` を集計した累計視聴時間とチャンネル別・日別の内訳を返す。
pub async fn history_stats(db: &Db) -> Result<HistoryStats, WorkflowError> {
    run_db(db, |db| Ok(db.history_stats()?)).await
}

/// `library_search`（FR-60）。
/// 履歴・お気に入り・プレイリスト項目・あとで見るをタイトルとチャンネル名の部分一致で横断検索し、
/// 同一動画は `sources` に区分を持つ 1 件へまとめる。空・空白のみは 0 件を返す。
pub async fn library_search(
    query: &str,
    limit: Option<u32>,
    db: &Db,
) -> Result<Vec<LibrarySearchItem>, WorkflowError> {
    let limit = limit.unwrap_or(LIBRARY_SEARCH_LIMIT).min(LIBRARY_MAX_LIMIT);
    let query = query.to_string();
    run_db(db, move |db| Ok(db.library_search(&query, limit)?)).await
}

/// `favorite_add`（FR-7）。動画メタは `videos` 台帳へ登録される。
/// 成功後に `meta_resolver.wake_now()` で未解決メタの取得を起動する。
pub async fn favorite_add(
    mut video: VideoRef,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<(), WorkflowError> {
    let id = validate_video_ref(&video)?;
    video.video_id = id;
    run_db(db, move |db| {
        db.favorite_add(&video)?;
        Ok(())
    })
    .await?;
    meta_resolver.wake_now();
    Ok(())
}

/// `favorite_remove`（FR-7・FR-54）。
/// 削除した行のスナップショットを返す（トースト「元に戻す」→ `favorite_restore` の入力）。
/// 対象行が無ければ `Ok(None)`。
pub async fn favorite_remove(
    video_id: &str,
    db: &Db,
) -> Result<Option<FavoriteEntry>, WorkflowError> {
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| Ok(db.favorite_remove(&id)?)).await
}

/// `favorite_restore`（FR-54）。
/// `favorite_remove` が返したスナップショットをそのまま受け取り、
/// 登録日時（`added_at`）も含めて削除前の行を復元する。
pub async fn favorite_restore(
    mut entry: FavoriteEntry,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<(), WorkflowError> {
    if entry.title.chars().count() > MAX_VIDEO_FIELD_LEN {
        return Err(WorkflowError::invalid_input("タイトルが長すぎます"));
    }
    let id = parse_video_id(&entry.video_id)?;
    entry.video_id = id;
    run_db(db, move |db| {
        db.favorite_restore(&entry)?;
        Ok(())
    })
    .await?;
    meta_resolver.wake_now();
    Ok(())
}

/// `favorite_list`（FR-7）。追加が新しい順。
pub async fn favorite_list(db: &Db) -> Result<Vec<FavoriteEntry>, WorkflowError> {
    run_db(db, |db| Ok(db.favorite_list()?)).await
}

/// `watch_later_add`（FR-59）。
/// 動画メタは `videos` 台帳へ登録され、同一動画の再登録は追加日時を変えない（冪等）。
pub async fn watch_later_add(
    mut video: VideoRef,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<(), WorkflowError> {
    let id = validate_video_ref(&video)?;
    video.video_id = id;
    run_db(db, move |db| {
        db.watch_later_add(&video)?;
        Ok(())
    })
    .await?;
    meta_resolver.wake_now();
    Ok(())
}

/// `watch_later_remove`（FR-59）。未登録でも正常終了（冪等）。
pub async fn watch_later_remove(video_id: &str, db: &Db) -> Result<(), WorkflowError> {
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| {
        db.watch_later_remove(&id)?;
        Ok(())
    })
    .await
}

/// `watch_later_list`（FR-59）。追加が新しい順。
pub async fn watch_later_list(db: &Db) -> Result<Vec<WatchLaterEntry>, WorkflowError> {
    run_db(db, |db| Ok(db.watch_later_list()?)).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::innertube::InnerTube;
    use crate::ytapi::YtApi;

    use super::*;

    fn test_resolver(db: &Db) -> Arc<MetaResolver> {
        let ytapi = Arc::new(YtApi::new(None));
        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        MetaResolver::new_test_no_net(db.clone(), ytapi, tube)
    }

    fn sample_ref(video_id: &str, title: &str) -> VideoRef {
        VideoRef {
            video_id: video_id.to_string(),
            title: title.to_string(),
            channel_id: Some("UCtest001".to_string()),
            channel_title: Some("テストチャンネル".to_string()),
            thumbnail_url: Some("https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg".to_string()),
        }
    }

    /// WFL-01: お気に入り追加・一覧・削除（スナップショット返却）・元に戻す復元の往復。
    #[tokio::test]
    async fn wfl_01_favorite_add_remove_and_restore_roundtrip() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_resolver(&db);

        // URL 入力も 11 文字動画 ID へ正規化されて登録される
        let v = sample_ref("https://youtu.be/jNQXAC9IVRw", "Me at the zoo");
        favorite_add(v, &db, &resolver).await.unwrap();

        let list = favorite_list(&db).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].video_id, "jNQXAC9IVRw");
        assert_eq!(list[0].title, "Me at the zoo");
        let original_added_at = list[0].added_at.clone();

        // 削除時にスナップショットが返り、再削除は None
        let removed = favorite_remove("jNQXAC9IVRw", &db)
            .await
            .unwrap()
            .expect("removed snapshot");
        assert_eq!(removed.video_id, "jNQXAC9IVRw");
        assert_eq!(removed.added_at, original_added_at);
        assert!(favorite_list(&db).await.unwrap().is_empty());
        assert!(favorite_remove("jNQXAC9IVRw", &db).await.unwrap().is_none());

        // スナップショット復元で登録日時まで戻る
        favorite_restore(removed, &db, &resolver).await.unwrap();
        let restored = favorite_list(&db).await.unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].video_id, "jNQXAC9IVRw");
        assert_eq!(restored[0].added_at, original_added_at);
    }

    /// WFL-02: あとで見る追加・再登録冪等性・一覧・削除冪等性。
    #[tokio::test]
    async fn wfl_02_watch_later_add_list_and_remove() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_resolver(&db);

        let v = sample_ref("dQw4w9WgXcQ", "Watch Later Video");
        watch_later_add(v.clone(), &db, &resolver).await.unwrap();
        let first = watch_later_list(&db).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].video_id, "dQw4w9WgXcQ");

        // 同一動画の再登録は冪等
        watch_later_add(v, &db, &resolver).await.unwrap();
        let second = watch_later_list(&db).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].added_at, first[0].added_at);

        // 削除と未登録削除の冪等性
        watch_later_remove("dQw4w9WgXcQ", &db).await.unwrap();
        watch_later_remove("dQw4w9WgXcQ", &db).await.unwrap();
        assert!(watch_later_list(&db).await.unwrap().is_empty());
    }

    /// WFL-03: 不正動画 ID や上限超えタイトルを拒否する。
    #[tokio::test]
    async fn wfl_03_rejects_invalid_inputs() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_resolver(&db);

        let bad_id = sample_ref("invalid", "ok");
        assert!(matches!(
            favorite_add(bad_id.clone(), &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            watch_later_add(bad_id, &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            favorite_remove("bad", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            watch_later_remove("bad", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));

        let long_title = "a".repeat(MAX_VIDEO_FIELD_LEN + 1);
        let too_long_entry = FavoriteEntry {
            video_id: "jNQXAC9IVRw".to_string(),
            title: long_title,
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            added_at: "2026-01-01T00:00:00Z".to_string(),
        };
        assert!(matches!(
            favorite_restore(too_long_entry, &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }

    /// WFL-04: 視聴履歴の取得・ページング・検索・削除（スナップショット返却）・復元往復。
    #[tokio::test]
    async fn wfl_04_history_get_list_remove_and_restore_roundtrip() {
        let db = Db::connect_in_memory().unwrap();

        let h1 = WatchHistory {
            video_id: "jNQXAC9IVRw".to_string(),
            title: "Me at the zoo".to_string(),
            channel_id: Some("UC4QobU6STFB0P71PMvOGN5A".to_string()),
            channel_title: Some("jawed".to_string()),
            position_sec: 12,
            duration_sec: Some(19),
            last_watched_at: "2026-04-01T10:00:00Z".to_string(),
            completed: false,
        };
        let h2 = WatchHistory {
            video_id: "dQw4w9WgXcQ".to_string(),
            title: "Never Gonna Give You Up".to_string(),
            channel_id: Some("UCuAXFkgsw1L7xaCfnd5JJOw".to_string()),
            channel_title: Some("Rick Astley".to_string()),
            position_sec: 213,
            duration_sec: Some(213),
            last_watched_at: "2026-04-02T10:00:00Z".to_string(),
            completed: true,
        };
        history_restore(h1.clone(), &db).await.unwrap();
        history_restore(h2.clone(), &db).await.unwrap();

        // URL 正規化付き history_get
        let got = history_get("https://youtu.be/jNQXAC9IVRw", &db)
            .await
            .unwrap()
            .expect("history row");
        assert_eq!(got, h1);

        // 1 件ずつカーソルページング（新しい順: h2 → h1）
        let page1 = history_list(None, None, Some(1), &db).await.unwrap();
        assert_eq!(page1.items.len(), 1);
        assert_eq!(page1.items[0].video_id, "dQw4w9WgXcQ");
        let cur = page1.next_cursor.expect("next cursor");

        let page2 = history_list(Some(cur), None, Some(1), &db).await.unwrap();
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].video_id, "jNQXAC9IVRw");

        // 部分一致検索（チャンネル名）
        let filtered = history_list(None, Some("jawed".to_string()), Some(10), &db)
            .await
            .unwrap();
        assert_eq!(filtered.items.len(), 1);
        assert_eq!(filtered.items[0].video_id, "jNQXAC9IVRw");

        // 削除時にスナップショット返却・再削除は None
        let removed = history_remove("jNQXAC9IVRw", &db)
            .await
            .unwrap()
            .expect("removed snapshot");
        assert_eq!(removed, h1);
        assert!(history_get("jNQXAC9IVRw", &db).await.unwrap().is_none());
        assert!(history_remove("jNQXAC9IVRw", &db).await.unwrap().is_none());

        // 復元すると全列が元に戻る
        history_restore(removed, &db).await.unwrap();
        let restored = history_get("jNQXAC9IVRw", &db)
            .await
            .unwrap()
            .expect("restored row");
        assert_eq!(restored, h1);
    }

    /// WFL-05: 視聴統計（累計視聴時間・件数・チャンネル別・日別）の集計。
    #[tokio::test]
    async fn wfl_05_history_stats_aggregates_entries() {
        let db = Db::connect_in_memory().unwrap();

        let empty = history_stats(&db).await.unwrap();
        assert_eq!(empty.total_sec, 0);
        assert_eq!(empty.entry_count, 0);
        assert!(empty.by_channel.is_empty());
        assert!(empty.by_day.is_empty());

        history_restore(
            WatchHistory {
                video_id: "jNQXAC9IVRw".to_string(),
                title: "A".to_string(),
                channel_id: Some("UCchA".to_string()),
                channel_title: Some("Ch A".to_string()),
                position_sec: 45,
                duration_sec: Some(120),
                last_watched_at: "2026-04-01T10:00:00Z".to_string(),
                completed: false,
            },
            &db,
        )
        .await
        .unwrap();
        history_restore(
            WatchHistory {
                video_id: "dQw4w9WgXcQ".to_string(),
                title: "B".to_string(),
                channel_id: Some("UCchA".to_string()),
                channel_title: Some("Ch A".to_string()),
                position_sec: 100,
                duration_sec: Some(300),
                last_watched_at: "2026-04-02T10:00:00Z".to_string(),
                completed: true,
            },
            &db,
        )
        .await
        .unwrap();

        let stats = history_stats(&db).await.unwrap();
        assert_eq!(stats.entry_count, 2);
        // completed=false は position_sec(45)、completed=true は duration_sec(300)
        assert_eq!(stats.total_sec, 345);
        assert_eq!(stats.by_channel.len(), 1);
        assert_eq!(stats.by_channel[0].total_sec, 345);
        assert_eq!(stats.by_day.len(), 2);
        assert_eq!(stats.by_day[0].day, "2026-04-02");
        assert_eq!(stats.by_day[1].day, "2026-04-01");
    }

    /// WFL-06: ライブラリ横断検索（複数区分の集約・空クエリ 0 件・不正入力拒否）。
    #[tokio::test]
    async fn wfl_06_library_search_and_history_invalid_inputs() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_resolver(&db);

        let v = sample_ref("jNQXAC9IVRw", "Cross Search Target");
        favorite_add(v.clone(), &db, &resolver).await.unwrap();
        watch_later_add(v, &db, &resolver).await.unwrap();
        history_restore(
            WatchHistory {
                video_id: "jNQXAC9IVRw".to_string(),
                title: "Cross Search Target".to_string(),
                channel_id: Some("UCtest001".to_string()),
                channel_title: Some("テストチャンネル".to_string()),
                position_sec: 30,
                duration_sec: Some(60),
                last_watched_at: "2026-04-03T10:00:00Z".to_string(),
                completed: false,
            },
            &db,
        )
        .await
        .unwrap();

        // 空・空白のみは 0 件
        assert!(library_search("   ", None, &db).await.unwrap().is_empty());

        // 複数区分が 1 行に集約され正準順で返る
        let hits = library_search("Cross Search", None, &db).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].video_id, "jNQXAC9IVRw");
        assert_eq!(
            hits[0].sources,
            vec![
                crate::model::LibrarySource::History,
                crate::model::LibrarySource::Favorites,
                crate::model::LibrarySource::WatchLater,
            ]
        );

        // 不正入力拒否
        assert!(matches!(
            history_get("bad", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            history_remove("bad", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        let bad_restore = WatchHistory {
            video_id: "bad".to_string(),
            title: "ok".to_string(),
            channel_id: None,
            channel_title: None,
            position_sec: 0,
            duration_sec: None,
            last_watched_at: "2026-04-03T10:00:00Z".to_string(),
            completed: false,
        };
        assert!(matches!(
            history_restore(bad_restore, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        let too_long_restore = WatchHistory {
            video_id: "jNQXAC9IVRw".to_string(),
            title: "a".repeat(MAX_VIDEO_FIELD_LEN + 1),
            channel_id: None,
            channel_title: None,
            position_sec: 0,
            duration_sec: None,
            last_watched_at: "2026-04-03T10:00:00Z".to_string(),
            completed: false,
        };
        assert!(matches!(
            history_restore(too_long_restore, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }
}
