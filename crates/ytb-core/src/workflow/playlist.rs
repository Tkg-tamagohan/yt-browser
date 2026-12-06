//! プレイリスト取り込みの共通ワークフロー（deep link / ライブラリ共用）。

use crate::db::{Db, PlaylistImportItem};
use crate::metaresolve::MetaResolver;
use crate::model::{
    is_playlist_source_id, Playlist, PlaylistEntry, VideoRef, MAX_PLAYLIST_NAME_LEN,
};
use crate::util;
use crate::yt::{self, YtDlpResolver};
use crate::ytapi::{YtApi, YtApiError};

pub use super::validate_playlist_name;
use super::{run_db, validate_video_ref, WorkflowError};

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
    let (title, refs) = yt::playlist_meta(&path, url, po_token.as_deref()).await?;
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
    let parsed = url::Url::parse(url)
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
    let (fetched_title, items) =
        fetch_remote_playlist(url, list_id.as_deref(), name.is_none(), ytapi, resolver, db).await?;
    if items.is_empty() {
        return Err(WorkflowError::invalid_input(
            "プレイリストから動画を取得できませんでした",
        ));
    }

    let resolved_name = resolve_imported_playlist_name(name, fetched_title.as_deref())?;
    let synced_at = list_id.as_ref().map(|_| now_utc_iso());
    run_db(db, move |db| {
        let mut playlist = db.playlist_create(&resolved_name)?;
        if let Err(e) = db.playlist_add_many_with_published(playlist.id, &items) {
            let _ = db.playlist_delete(playlist.id);
            return Err(e.into());
        }
        if let (Some(src_id), Some(ts)) = (list_id.as_deref(), synced_at.as_deref()) {
            match db.playlist_set_sync_meta(playlist.id, src_id, ts) {
                Ok(updated) => playlist = updated,
                Err(e) => {
                    let _ = db.playlist_delete(playlist.id);
                    return Err(e.into());
                }
            }
        } else {
            playlist.item_count = db.playlist_item_count(playlist.id)?;
        }
        Ok(playlist)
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

/// プレイリストの全項目を取得する（プレイリストキュー復元用）。
pub async fn playlist_items(
    playlist_id: i64,
    db: &Db,
) -> Result<Vec<PlaylistEntry>, WorkflowError> {
    if playlist_id <= 0 {
        return Err(WorkflowError::invalid_input("playlist_id が不正です"));
    }
    run_db(db, move |db| Ok(db.playlist_items(playlist_id)?)).await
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
}
