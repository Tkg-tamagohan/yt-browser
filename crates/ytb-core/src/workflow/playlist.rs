//! プレイリスト取り込みの共通ワークフロー（deep link / ライブラリ共用）。

use crate::db::{Db, DbError, PlaylistImportItem};
use crate::metaresolve::MetaResolver;
use crate::model::{
    is_playlist_source_id, is_video_id, Playlist, PlaylistEntry, PlaylistSyncOutcome, VideoRef,
    MAX_PLAYLIST_NAME_LEN,
};
use crate::util;
use crate::yt::{self, YtDlpResolver};
use crate::ytapi::{YtApi, YtApiError};

pub use super::validate_playlist_name;
use super::{parse_video_id, run_db, validate_video_ref, WorkflowError, MAX_VIDEO_FIELD_LEN};

/// `playlist_import` で使用するプレイリスト名を決める（FR-10、仕様決定 R・DZ）。
pub fn resolve_imported_playlist_name(
    name: Option<&str>,
    fetched_title: Option<&str>,
) -> Result<String, WorkflowError> {
    match name {
        Some(n) => validate_playlist_name(n),
        None => {
            let t = fetched_title.unwrap_or_default().trim();
            if t.is_empty() {
                Ok("取り込みプレイリスト".to_string())
            } else {
                let truncated: String = t.chars().take(MAX_PLAYLIST_NAME_LEN).collect();
                validate_playlist_name(&truncated)
            }
        }
    }
}

/// URL のクエリパラメータ `list` からプレイリスト ID を抽出する（FR-99）。
pub fn extract_list_id(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == "list")
        .map(|(_, v)| v.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// YouTube Data API v3 で取得できない個人用・自動生成プレイリスト ID かを判定する（FR-99）。
pub fn is_api_unsupported_playlist_id(list_id: &str) -> bool {
    let upper = list_id.trim().to_ascii_uppercase();
    upper == "WL"
        || upper == "HL"
        || upper == "LM"
        || upper.starts_with("LL")
        || upper.starts_with("RD")
}

fn now_utc_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    util::iso_utc(ms)
}

/// リモートの YouTube プレイリストを `YtApi` → `yt-dlp` の順で取得する。
pub async fn fetch_remote_playlist(
    url: &str,
    list_id: Option<&str>,
    fetch_title: bool,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
) -> Result<(Option<String>, Vec<PlaylistImportItem>), WorkflowError> {
    if let Some(id) = list_id.filter(|id| !is_api_unsupported_playlist_id(id)) {
        match ytapi.playlist_items(id, fetch_title).await {
            Ok(yt_pl) => {
                let items = yt_pl
                    .items
                    .into_iter()
                    .map(|it| PlaylistImportItem {
                        video: it.video_ref,
                        published_at: it.published_at,
                    })
                    .collect();
                return Ok((yt_pl.title, items));
            }
            Err(YtApiError::NotFound) => {
                return Err(WorkflowError::invalid_input(
                    "プレイリストが見つからないか非公開です",
                ));
            }
            Err(e) => {
                let _ = e.should_fallback();
                tracing::debug!(
                    list_id = %id,
                    error = %e,
                    "YtApi プレイリスト取得に失敗したため yt-dlp へフォールバック"
                );
            }
        }
    }

    let path = resolver.resolve(db).await.ok_or(yt::YtError::NotFound)?;
    let po_token = run_db(db, |db| Ok(yt::po_token_setting(db))).await?;
    let js_runtime = resolver.js_runtime_deno(db).await;
    let (title, refs) =
        yt::playlist_meta(&path, url, po_token.as_deref(), js_runtime.as_deref()).await?;
    let items = refs
        .into_iter()
        .map(|video| PlaylistImportItem {
            video,
            published_at: None,
        })
        .collect();
    Ok((title, items))
}

/// `import_playlist` が受理する YouTube プレイリスト URL ホストか判定する。
pub fn is_youtube_playlist_url(parsed: &url::Url) -> bool {
    matches!(parsed.scheme(), "https" | "http")
        && matches!(
            parsed.host_str(),
            Some("youtube.com")
                | Some("youtu.be")
                | Some("music.youtube.com")
                | Some("m.youtube.com")
                | Some("www.youtube.com")
        )
}

/// YouTube プレイリスト URL を検証・取得し、DB へ新規プレイリストとして取り込む。
pub async fn import_playlist(
    url: &str,
    name: Option<&str>,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
) -> Result<Playlist, WorkflowError> {
    let trimmed_url = url.trim();
    if trimmed_url.chars().any(|c| c.is_control()) {
        return Err(WorkflowError::invalid_input(
            "URL に制御文字を含めることはできません",
        ));
    }
    let parsed = url::Url::parse(trimmed_url)
        .map_err(|_| WorkflowError::invalid_input("URL を認識できませんでした"))?;
    if !is_youtube_playlist_url(&parsed) {
        return Err(WorkflowError::invalid_input(
            "YouTube のプレイリスト URL を入力してください",
        ));
    }
    if let Some(n) = name {
        validate_playlist_name(n)?;
    }

    let list_id = extract_list_id(&parsed).filter(|id| is_playlist_source_id(id));
    let (fetched_title, items) = fetch_remote_playlist(
        parsed.as_str(),
        list_id.as_deref(),
        name.is_none(),
        ytapi,
        resolver,
        db,
    )
    .await?;
    if items.is_empty() {
        return Err(WorkflowError::invalid_input(
            "プレイリストから動画を取得できませんでした",
        ));
    }

    let resolved_name = resolve_imported_playlist_name(name, fetched_title.as_deref())?;
    let synced_at = list_id.as_ref().map(|_| now_utc_iso());
    run_db(db, move |db| {
        let sync_meta = list_id.as_deref().zip(synced_at.as_deref());
        Ok(db.playlist_create_with_items(
            &resolved_name,
            items
                .iter()
                .map(|it| (&it.video, it.published_at.as_deref())),
            sync_meta,
        )?)
    })
    .await
}

/// プレイリスト一覧を取得する。
pub async fn playlist_list(db: &Db) -> Result<Vec<Playlist>, WorkflowError> {
    run_db(db, |db| Ok(db.playlist_list()?)).await
}

/// プレイリストを新規作成する（FR-7）。
pub async fn playlist_create(name: &str, db: &Db) -> Result<Playlist, WorkflowError> {
    let name = validate_playlist_name(name)?;
    run_db(db, move |db| Ok(db.playlist_create(&name)?)).await
}

/// プレイリスト新規作成と動画追加を単一トランザクションで実行する（FR-7・`[PRG-001]`）。
pub async fn playlist_create_and_add(
    name: &str,
    mut video: VideoRef,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<Playlist, WorkflowError> {
    let name = validate_playlist_name(name)?;
    let id = validate_video_ref(&video)?;
    video.video_id = id;
    let playlist = run_db(db, move |db| Ok(db.playlist_create_and_add(&name, &video)?)).await?;
    meta_resolver.wake_now();
    Ok(playlist)
}

/// プレイリストの全項目を取得する（プレイリストキュー復元・全件参照用）。
pub async fn playlist_items(
    playlist_id: i64,
    db: &Db,
) -> Result<Vec<PlaylistEntry>, WorkflowError> {
    playlist_items_page(playlist_id, None, None, db).await
}

/// プレイリストの項目一覧を `position` 昇順で取得する（カーソルページング対応）。
/// `after_position`・`limit` 双方省略で全件取得する。
pub async fn playlist_items_page(
    playlist_id: i64,
    after_position: Option<i64>,
    limit: Option<u32>,
    db: &Db,
) -> Result<Vec<PlaylistEntry>, WorkflowError> {
    playlist_items_page_for_service(playlist_id, after_position, limit, None, db).await
}

/// サービス絞り込み付きのプレイリスト項目一覧取得（#703 案 B）。
pub async fn playlist_items_page_for_service(
    playlist_id: i64,
    after_position: Option<i64>,
    limit: Option<u32>,
    service: Option<String>,
    db: &Db,
) -> Result<Vec<PlaylistEntry>, WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| {
        Ok(db.playlist_items_page_for_service(
            playlist_id,
            after_position,
            limit,
            service.as_deref(),
        )?)
    })
    .await
}

/// プレイリスト名を変更する（FR-7）。
pub async fn playlist_rename(playlist_id: i64, name: &str, db: &Db) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let name = validate_playlist_name(name)?;
    run_db(db, move |db| Ok(db.playlist_rename(playlist_id, &name)?)).await
}

/// プレイリストを削除する（FR-7）。配下の項目は CASCADE で削除される。
pub async fn playlist_delete(playlist_id: i64, db: &Db) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| Ok(db.playlist_delete(playlist_id)?)).await
}

/// `playlist_add`（FR-7）。末尾への追加、重複は位置を維持して無視。
/// 成功後に `meta_resolver.wake_now()` で未解決メタの取得を起動する。
pub async fn playlist_add(
    playlist_id: i64,
    mut video: VideoRef,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let id = validate_video_ref(&video)?;
    video.video_id = id;
    run_db(db, move |db| {
        db.playlist_add(playlist_id, &video)?;
        Ok(())
    })
    .await?;
    meta_resolver.wake_now();
    Ok(())
}

/// プレイリストから動画 1 件を削除し、Undo 復元用の削除前スナップショットを返す（FR-7・FR-54）。
pub async fn playlist_remove(
    playlist_id: i64,
    video_id: &str,
    db: &Db,
) -> Result<Option<PlaylistEntry>, WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let id = parse_video_id(video_id)?;
    run_db(db, move |db| Ok(db.playlist_remove(playlist_id, &id)?)).await
}

/// `playlist_remove` の削除前スナップショットを `import_epoch` 検証付きで復元する（FR-54）。
/// 元の `position` が空いていれば元位置へ、埋まっていれば末尾へ復元する。
pub async fn playlist_item_restore(
    playlist_id: i64,
    entry: PlaylistEntry,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<PlaylistEntry, WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    if entry.title.chars().count() > MAX_VIDEO_FIELD_LEN {
        return Err(WorkflowError::invalid_input("タイトルが長すぎます"));
    }
    let id = parse_video_id(&entry.video_id)?;
    let v = VideoRef {
        video_id: id,
        title: entry.title,
        channel_id: entry.channel_id,
        channel_title: entry.channel_title,
        thumbnail_url: entry.thumbnail_url,
    };
    let pos = entry.position;
    let import_epoch = entry.import_epoch;
    let restored = run_db(db, move |db| {
        Ok(db.playlist_item_restore_with_epoch(playlist_id, &v, pos, import_epoch)?)
    })
    .await?;
    meta_resolver.wake_now();
    Ok(restored)
}

/// 同期元 `source_list_id` からリモート取得用 URL を構築する（FR-101）。
pub fn build_playlist_sync_url(source_list_id: &str) -> String {
    let id = source_list_id.trim();
    let upper = id.to_ascii_uppercase();
    if upper.starts_with("RD") {
        // 動画 ID 起点のミックス（RD<11文字> / RDAMVM<11文字>）は /playlist?list= だと
        // 再生起点 v= が欠落するため、視聴 URL 形式で同期する
        let seed = if id.len() == 13 && is_video_id(&id[2..]) {
            Some(&id[2..])
        } else if upper.starts_with("RDAMVM") && id.len() == 17 && is_video_id(&id[6..]) {
            Some(&id[6..])
        } else {
            None
        };
        if let Some(vid) = seed {
            return format!("https://www.youtube.com/watch?v={vid}&list={id}");
        }
    }
    format!("https://www.youtube.com/playlist?list={id}")
}

/// 取り込み済みプレイリストのリモート同期本体（`import_epoch` 検証付き、メタ解決起動なし）。
pub async fn sync_playlist_with(
    playlist_id: i64,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
) -> Result<PlaylistSyncOutcome, WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let (playlist, import_epoch) =
        run_db(db, move |db| Ok(db.playlist_get_with_epoch(playlist_id)?))
            .await?
            .ok_or(DbError::NotFound)?;
    let source_list_id = playlist
        .source_list_id
        .as_deref()
        .map(str::trim)
        .filter(|id| is_playlist_source_id(id))
        .ok_or_else(|| WorkflowError::invalid_input("このプレイリストには同期元 ID がありません"))?
        .to_string();

    let url = build_playlist_sync_url(&source_list_id);
    let (_title, items) =
        fetch_remote_playlist(&url, Some(&source_list_id), false, ytapi, resolver, db).await?;

    let synced_at = now_utc_iso();
    let (updated_playlist, added_count) = run_db(db, move |db| {
        Ok(db.playlist_sync_apply(
            playlist_id,
            &source_list_id,
            import_epoch,
            &items,
            &synced_at,
        )?)
    })
    .await?;

    Ok(PlaylistSyncOutcome {
        playlist: updated_playlist,
        added_count,
    })
}

/// 取り込み済みプレイリストのリモート差分追記同期（FR-101）。
/// 追記件数が 1 件以上のとき `meta_resolver.wake_now()` を起動する。
pub async fn playlist_sync(
    playlist_id: i64,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
    meta_resolver: &MetaResolver,
) -> Result<PlaylistSyncOutcome, WorkflowError> {
    let outcome = sync_playlist_with(playlist_id, ytapi, resolver, db).await?;
    if outcome.added_count > 0 {
        meta_resolver.wake_now();
    }
    Ok(outcome)
}

/// プレイリスト項目順の一括書き換え（同一集合検証付き、FR-11）。
pub async fn playlist_reorder(
    playlist_id: i64,
    video_ids: &[String],
    db: &Db,
) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let ids: Vec<String> = video_ids
        .iter()
        .map(|v| parse_video_id(v))
        .collect::<Result<_, _>>()?;
    run_db(db, move |db| {
        db.playlist_reorder(playlist_id, &ids).map_err(|e| match e {
            DbError::MismatchedItems => WorkflowError::invalid_input(
                "並べ替え後の項目が現在のプレイリスト内容と一致しません",
            ),
            e => e.into(),
        })
    })
    .await
}

/// プレイリスト一覧順の一括書き換え（同一集合検証付き、FR-35）。
pub async fn playlist_reorder_lists(playlist_ids: &[i64], db: &Db) -> Result<(), WorkflowError> {
    if playlist_ids.iter().any(|&id| id <= 0) {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    let ids = playlist_ids.to_vec();
    run_db(db, move |db| {
        db.playlist_reorder_lists(&ids).map_err(|e| match e {
            DbError::MismatchedItems => {
                WorkflowError::invalid_input("並べ替え後のプレイリストが現在の一覧と一致しません")
            }
            e => e.into(),
        })
    })
    .await
}

/// 投稿日時昇順（`published_at == None` 末尾・安定順）でプレイリスト項目を一括ソートする（FR-11）。
pub async fn playlist_sort(playlist_id: i64, db: &Db) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| {
        let mut items = db.playlist_items(playlist_id)?;
        items.sort_by(|a, b| match (&a.published_at, &b.published_at) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        let ids: Vec<String> = items.into_iter().map(|i| i.video_id).collect();
        db.playlist_reorder(playlist_id, &ids).map_err(|e| match e {
            DbError::MismatchedItems => WorkflowError::invalid_input(
                "プレイリストが他の操作で変更されました。再度お試しください",
            ),
            e => e.into(),
        })
    })
    .await
}

/// プレイリスト項目順を単一トランザクションで反転する（FR-11）。
pub async fn playlist_reverse(playlist_id: i64, db: &Db) -> Result<(), WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| Ok(db.playlist_reverse(playlist_id)?)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PL-01: m.youtube.com を含む YouTube プレイリスト URL のホスト受理と非 YouTube 拒否。
    #[test]
    fn pl_01_youtube_playlist_url_host_validation() {
        for ok in [
            "https://www.youtube.com/playlist?list=PL123",
            "https://youtube.com/playlist?list=PL123",
            "https://m.youtube.com/playlist?list=PL123",
            "https://music.youtube.com/playlist?list=PL123",
            "https://youtu.be/jNQXAC9IVRw?list=PL123",
        ] {
            let parsed = url::Url::parse(ok).unwrap();
            assert!(is_youtube_playlist_url(&parsed), "expected ok for {ok}");
        }
        for bad in [
            "https://www.www.youtube.com/playlist?list=PL123",
            "https://example.com/playlist?list=PL123",
            "javascript:alert(1)",
        ] {
            let parsed = url::Url::parse(bad).unwrap();
            assert!(
                !is_youtube_playlist_url(&parsed),
                "expected reject for {bad}"
            );
        }
    }

    /// PL-02: `playlist_create` の空白トリム・空名拒否・上限長拒否・登録結果。
    #[tokio::test]
    async fn pl_02_playlist_create_validates_and_inserts() {
        let db = Db::connect_in_memory().unwrap();

        let created = playlist_create("  お気に入り曲  ", &db).await.unwrap();
        assert!(created.id > 0);
        assert_eq!(created.name, "お気に入り曲");
        assert_eq!(created.item_count, 0);

        let all = playlist_list(&db).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, created.id);

        assert!(matches!(
            playlist_create("   ", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        let too_long = "あ".repeat(MAX_PLAYLIST_NAME_LEN + 1);
        assert!(matches!(
            playlist_create(&too_long, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }

    /// PL-03: `playlist_create_and_add` が単一トランザクションで作成＋初回項目追加を完結させる。
    #[tokio::test]
    async fn pl_03_playlist_create_and_add_is_atomic() {
        use std::sync::Arc;
        use std::time::Duration;

        let db = Db::connect_in_memory().unwrap();
        let ytapi = Arc::new(crate::ytapi::YtApi::new(None));
        let tube = Arc::new(crate::innertube::InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        let resolver = MetaResolver::new_test_no_net(db.clone(), ytapi, tube);

        let v = VideoRef {
            video_id: "https://youtu.be/jNQXAC9IVRw".to_string(),
            title: "Me at the zoo".to_string(),
            channel_id: Some("UC1".to_string()),
            channel_title: Some("jawed".to_string()),
            thumbnail_url: None,
        };
        let pl = playlist_create_and_add("  まとめ  ", v, &db, &resolver)
            .await
            .unwrap();
        assert_eq!(pl.name, "まとめ");
        assert_eq!(pl.item_count, 1);

        let items = playlist_items(pl.id, &db).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].video_id, "jNQXAC9IVRw");

        // 不正動画 ID の場合はプレイリスト自体も作成されない
        let bad_v = VideoRef {
            video_id: "invalid".to_string(),
            title: "bad".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        };
        assert!(matches!(
            playlist_create_and_add("作成されないリスト", bad_v, &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert_eq!(playlist_list(&db).await.unwrap().len(), 1);
    }

    fn test_meta_resolver(db: &Db) -> std::sync::Arc<MetaResolver> {
        use std::sync::Arc;
        use std::time::Duration;

        let ytapi = Arc::new(crate::ytapi::YtApi::new(None));
        let tube = Arc::new(crate::innertube::InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        MetaResolver::new_test_no_net(db.clone(), ytapi, tube)
    }

    fn sample_video(video_id: &str, title: &str) -> VideoRef {
        VideoRef {
            video_id: video_id.to_string(),
            title: title.to_string(),
            channel_id: Some("UCtest000001".to_string()),
            channel_title: Some("Channel".to_string()),
            thumbnail_url: None,
        }
    }

    /// PL-04: `playlist_rename`・`playlist_delete` の入力検証・更新・削除・CASCADE。
    #[tokio::test]
    async fn pl_04_rename_and_delete_validate_and_mutate() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_meta_resolver(&db);
        let pl = playlist_create("元の名前", &db).await.unwrap();
        playlist_add(pl.id, sample_video("vid00000001", "v1"), &db, &resolver)
            .await
            .unwrap();

        assert!(matches!(
            playlist_rename(0, "新名前", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            playlist_rename(pl.id, "   ", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        playlist_rename(pl.id, "  新しい名前  ", &db).await.unwrap();
        let lists = playlist_list(&db).await.unwrap();
        assert_eq!(lists[0].name, "新しい名前");

        assert!(matches!(
            playlist_delete(0, &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        playlist_delete(pl.id, &db).await.unwrap();
        assert!(playlist_list(&db).await.unwrap().is_empty());
        assert!(playlist_items(pl.id, &db).await.unwrap().is_empty());
    }

    /// PL-05: `playlist_remove` のスナップショット返却と `playlist_item_restore` の `import_epoch` 検証付き復元。
    #[tokio::test]
    async fn pl_05_remove_and_restore_preserve_position_and_check_import_epoch() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_meta_resolver(&db);
        let pl = playlist_create("Undo テスト", &db).await.unwrap();
        playlist_add(pl.id, sample_video("vid00000001", "v1"), &db, &resolver)
            .await
            .unwrap();
        playlist_add(pl.id, sample_video("vid00000002", "v2"), &db, &resolver)
            .await
            .unwrap();
        playlist_add(pl.id, sample_video("vid00000003", "v3"), &db, &resolver)
            .await
            .unwrap();

        assert!(matches!(
            playlist_remove(0, "vid00000002", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            playlist_remove(pl.id, "invalid", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(playlist_remove(pl.id, "vid99999999", &db)
            .await
            .unwrap()
            .is_none());

        let snap = playlist_remove(pl.id, "vid00000002", &db)
            .await
            .unwrap()
            .expect("removed snapshot");
        assert_eq!(snap.video_id, "vid00000002");
        let orig_pos = snap.position;

        // import_epoch が不一致なら DbError::StaleSync で拒否される
        let mut stale_snap = snap.clone();
        stale_snap.import_epoch = Some(snap.import_epoch.unwrap_or(0) + 1);
        assert!(matches!(
            playlist_item_restore(pl.id, stale_snap, &db, &resolver).await,
            Err(WorkflowError::Db(DbError::StaleSync))
        ));

        // 正常なスナップショットは元の position へ復元される
        let restored = playlist_item_restore(pl.id, snap, &db, &resolver)
            .await
            .unwrap();
        assert_eq!(restored.video_id, "vid00000002");
        assert_eq!(restored.position, orig_pos);
        let ids: Vec<String> = playlist_items(pl.id, &db)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.video_id)
            .collect();
        assert_eq!(ids, vec!["vid00000001", "vid00000002", "vid00000003"]);
    }

    /// PL-06: `playlist_reorder`・`playlist_reorder_lists` の同一集合検証と順序書き換え。
    #[tokio::test]
    async fn pl_06_reorder_items_and_lists_validate_same_set() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_meta_resolver(&db);
        let p1 = playlist_create("P1", &db).await.unwrap();
        let p2 = playlist_create("P2", &db).await.unwrap();
        let p3 = playlist_create("P3", &db).await.unwrap();

        playlist_add(p1.id, sample_video("vid00000001", "v1"), &db, &resolver)
            .await
            .unwrap();
        playlist_add(p1.id, sample_video("vid00000002", "v2"), &db, &resolver)
            .await
            .unwrap();
        playlist_add(p1.id, sample_video("vid00000003", "v3"), &db, &resolver)
            .await
            .unwrap();

        // 集合不一致は InvalidInput で拒否され順序も変わらない
        assert!(matches!(
            playlist_reorder(p1.id, &["vid00000001".to_string()], &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        playlist_reorder(
            p1.id,
            &[
                "vid00000003".to_string(),
                "vid00000001".to_string(),
                "vid00000002".to_string(),
            ],
            &db,
        )
        .await
        .unwrap();
        let ids: Vec<String> = playlist_items(p1.id, &db)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.video_id)
            .collect();
        assert_eq!(ids, vec!["vid00000003", "vid00000001", "vid00000002"]);

        // 一覧並べ替え: 負/0 ID・集合不一致は拒否、同一集合なら順序更新
        assert!(matches!(
            playlist_reorder_lists(&[p1.id, 0], &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            playlist_reorder_lists(&[p1.id, p2.id], &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        playlist_reorder_lists(&[p3.id, p1.id, p2.id], &db)
            .await
            .unwrap();
        let list_ids: Vec<i64> = playlist_list(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(list_ids, vec![p3.id, p1.id, p2.id]);
    }

    /// PL-07: `playlist_sort`（投稿日時昇順・NULL 末尾・同値安定順）と `playlist_reverse`（単一トランザクション反転）。
    #[tokio::test]
    async fn pl_07_sort_published_asc_nulls_last_and_reverse() {
        let db = Db::connect_in_memory().unwrap();
        let pl = playlist_create("ソート反転", &db).await.unwrap();
        db.playlist_add_many_with_published(
            pl.id,
            &[
                PlaylistImportItem {
                    video: sample_video("vid00000001", "null-1"),
                    published_at: None,
                },
                PlaylistImportItem {
                    video: sample_video("vid00000002", "2024-b"),
                    published_at: Some("2024-05-01T00:00:00Z".to_string()),
                },
                PlaylistImportItem {
                    video: sample_video("vid00000003", "2023-a"),
                    published_at: Some("2023-01-01T00:00:00Z".to_string()),
                },
                PlaylistImportItem {
                    video: sample_video("vid00000004", "2024-a-same"),
                    published_at: Some("2024-05-01T00:00:00Z".to_string()),
                },
                PlaylistImportItem {
                    video: sample_video("vid00000005", "null-2"),
                    published_at: None,
                },
            ],
        )
        .unwrap();

        playlist_sort(pl.id, &db).await.unwrap();
        let sorted: Vec<String> = playlist_items(pl.id, &db)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.video_id)
            .collect();
        assert_eq!(
            sorted,
            vec![
                "vid00000003",
                "vid00000002",
                "vid00000004",
                "vid00000001",
                "vid00000005",
            ]
        );

        playlist_reverse(pl.id, &db).await.unwrap();
        let reversed: Vec<String> = playlist_items(pl.id, &db)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.video_id)
            .collect();
        assert_eq!(
            reversed,
            vec![
                "vid00000005",
                "vid00000001",
                "vid00000004",
                "vid00000002",
                "vid00000003",
            ]
        );
    }

    /// PL-08: `playlist_items_page` のカーソルページングと `build_playlist_sync_url`・`playlist_sync` 入力検証。
    #[tokio::test]
    async fn pl_08_items_page_and_sync_validation() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = test_meta_resolver(&db);
        let pl = playlist_create("ページング", &db).await.unwrap();
        for i in 1..=5 {
            playlist_add(
                pl.id,
                sample_video(&format!("vid0000000{i}"), &format!("v{i}")),
                &db,
                &resolver,
            )
            .await
            .unwrap();
        }

        let p1 = playlist_items_page(pl.id, None, Some(2), &db)
            .await
            .unwrap();
        assert_eq!(p1.len(), 2);
        let tail = p1.last().unwrap().position;
        let p2 = playlist_items_page(pl.id, Some(tail), Some(2), &db)
            .await
            .unwrap();
        assert_eq!(p2.len(), 2);
        assert_eq!(p2[0].video_id, "vid00000003");
        assert_eq!(p2[1].video_id, "vid00000004");
        let rest = playlist_items_page(pl.id, Some(p2.last().unwrap().position), None, &db)
            .await
            .unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].video_id, "vid00000005");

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

        let ytapi = crate::ytapi::YtApi::new(None);
        let yt_resolver = YtDlpResolver::new(None);
        assert!(matches!(
            playlist_sync(0, &ytapi, &yt_resolver, &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            playlist_sync(pl.id, &ytapi, &yt_resolver, &db, &resolver).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            playlist_sync(99999, &ytapi, &yt_resolver, &db, &resolver).await,
            Err(WorkflowError::Db(DbError::NotFound))
        ));
    }

    /// A-4 / A-2: `import_playlist` が制御文字入り URL を拒否し、
    /// 正規化済み URL を下流へ渡して単一トランザクションで取り込むことを検証する。
    #[tokio::test]
    async fn pl_09_import_playlist_rejects_control_chars_and_passes_normalized_url() {
        let db = Db::connect_in_memory().unwrap();
        let ytapi = crate::ytapi::YtApi::new(None);
        let yt_resolver = YtDlpResolver::new(None);

        for bad in [
            "https://www.youtube.com/playlist?\nlist=PL1234567890",
            "https://www.youtube.com/playlist?list=PL1234567890\r&x=1",
            "https://www.youtube.com/playlist?list=PL1234567890\t&x=1",
        ] {
            assert!(
                matches!(
                    import_playlist(bad, Some("NG"), &ytapi, &yt_resolver, &db).await,
                    Err(WorkflowError::InvalidInput(_))
                ),
                "expected control-char reject for {bad:?}"
            );
        }

        // 偽 yt-dlp で下流に渡る正規化 URL（小文字スキーム/ホスト）と原子取り込みを検証
        let tmp = tempfile::tempdir().unwrap();
        let captured_url_path = tmp.path().join("captured_url.txt");
        let script_path = if cfg!(windows) {
            let p = tmp.path().join("fake-ytdlp.cmd");
            let body = format!(
                "@echo off\r\n\
                echo %~1 > \"{}\"\r\n\
                echo {{\"title\":\"Remote PL\",\"entries\":[{{\"id\":\"dQw4w9WgXcQ\",\"title\":\"V1\"}}]}}\r\n",
                captured_url_path.display()
            );
            std::fs::write(&p, body).unwrap();
            p
        } else {
            let p = tmp.path().join("fake-ytdlp.sh");
            let body = format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nprintf '%s\\n' '{{\"title\":\"Remote PL\",\"entries\":[{{\"id\":\"dQw4w9WgXcQ\",\"title\":\"V1\"}}]}}'\n",
                captured_url_path.display()
            );
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };
        db.setting_set(crate::yt::SETTING_YTDLP_PATH, script_path.to_str().unwrap())
            .unwrap();

        let pl = import_playlist(
            "  HTTPS://WWW.YOUTUBE.COM/playlist?list=WL  ",
            None,
            &ytapi,
            &yt_resolver,
            &db,
        )
        .await
        .unwrap();
        assert_eq!(pl.name, "Remote PL");
        assert_eq!(pl.item_count, 1);
        let passed = std::fs::read_to_string(&captured_url_path).unwrap();
        assert_eq!(passed.trim(), "https://www.youtube.com/playlist?list=WL");
    }
}
