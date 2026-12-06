//! お気に入り・あとで見るの共通ワークフロー（FR-7・FR-54・FR-59）。

use crate::db::Db;
use crate::metaresolve::MetaResolver;
use crate::model::{FavoriteEntry, VideoRef, WatchLaterEntry};

use super::{parse_video_id, run_db, validate_video_ref, WorkflowError, MAX_VIDEO_FIELD_LEN};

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
}
