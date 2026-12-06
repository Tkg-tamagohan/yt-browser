//! 履歴・お気に入り・プレイリスト・あとで見る・横断検索系コマンド（FR-7、FR-59、FR-60）。

use std::sync::Arc;

use crate::error::UiError;
use tauri::{AppHandle, Emitter, State};
use ytb_core::db::Db;
#[cfg(test)]
use ytb_core::db::PlaylistImportItem;
use ytb_core::model::{
    FavoriteEntry, HistoryCursor, HistoryPage, HistoryStats, LibrarySearchItem, Playlist,
    PlaylistEntry, PlaylistSyncOutcome, VideoRef, WatchHistory, WatchLaterEntry,
};
#[cfg(test)]
use ytb_core::workflow::playlist::is_api_unsupported_playlist_id;
use ytb_core::yt::YtDlpResolver;
use ytb_core::ytapi::YtApi;

/// 動画 1 件分の視聴履歴。`video_id` は `play_video` と同じ正規化を経る。
#[tauri::command]
pub async fn history_get(
    video_id: String,
    db: State<'_, Db>,
) -> Result<Option<WatchHistory>, UiError> {
    ytb_core::workflow::library::history_get(&video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `history_list`（FR-7）。新しく見た順。`limit` 省略時は 500、上限 1000。
/// `cursor` は前ページの `next_cursor` をそのまま渡すページングカーソル
/// （FR-52、仕様決定 CC）。`query` はタイトル・チャンネル名の部分一致
/// 絞り込み（FR-61、仕様決定 CL）。戻り値は `items` と `next_cursor` の
/// ページで、続きが無ければ `next_cursor` は null。
#[tauri::command]
pub async fn history_list(
    cursor: Option<HistoryCursor>,
    query: Option<String>,
    limit: Option<u32>,
    db: State<'_, Db>,
) -> Result<HistoryPage, UiError> {
    ytb_core::workflow::library::history_list(cursor, query, limit, db.inner())
        .await
        .map_err(UiError::from)
}

/// `history_remove`（FR-7、仕様決定 I の手動削除）。
/// 削除した行のスナップショットを返す（FR-54、仕様決定 CE の
/// トースト「元に戻す」→ `history_restore` の入力）。対象行が無ければ null。
#[tauri::command]
pub async fn history_remove(
    video_id: String,
    db: State<'_, Db>,
) -> Result<Option<WatchHistory>, UiError> {
    ytb_core::workflow::library::history_remove(&video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `history_restore`（FR-54、仕様決定 CE）。
/// `history_remove` が返したスナップショットをそのまま受け取り、
/// 削除前の行（最終視聴日時・再生位置・視聴済みを含む全列）を復元する。
#[tauri::command]
pub async fn history_restore(entry: WatchHistory, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::library::history_restore(entry, db.inner())
        .await
        .map_err(UiError::from)
}

/// `history_stats`（FR-65、仕様決定 CP）。`watch_history` を集計した
/// 累計視聴時間とチャンネル別・日別の内訳を返す
/// （ライブラリの統計タブが表示用にそのまま使う）。
#[tauri::command]
pub async fn history_stats(db: State<'_, Db>) -> Result<HistoryStats, UiError> {
    ytb_core::workflow::library::history_stats(db.inner())
        .await
        .map_err(UiError::from)
}

/// `favorite_add`（FR-7）。動画メタは `videos` 台帳へ登録される。
#[tauri::command]
pub async fn favorite_add(
    video: VideoRef,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    ytb_core::workflow::library::favorite_add(video, db.inner(), meta_resolver.inner())
        .await
        .map_err(UiError::from)
}

/// `favorite_remove`（FR-7）。
/// 削除した行のスナップショットを返す（FR-54、仕様決定 CE の
/// トースト「元に戻す」→ `favorite_restore` の入力）。対象行が無ければ null。
#[tauri::command]
pub async fn favorite_remove(
    video_id: String,
    db: State<'_, Db>,
) -> Result<Option<FavoriteEntry>, UiError> {
    ytb_core::workflow::library::favorite_remove(&video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `favorite_restore`（FR-54、仕様決定 CE）。
/// `favorite_remove` が返したスナップショットをそのまま受け取り、
/// 登録日時（`added_at`）も含めて削除前の行を復元する。
#[tauri::command]
pub async fn favorite_restore(
    entry: FavoriteEntry,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    ytb_core::workflow::library::favorite_restore(entry, db.inner(), meta_resolver.inner())
        .await
        .map_err(UiError::from)
}

/// `favorite_list`（FR-7）。追加が新しい順。
#[tauri::command]
pub async fn favorite_list(db: State<'_, Db>) -> Result<Vec<FavoriteEntry>, UiError> {
    ytb_core::workflow::library::favorite_list(db.inner())
        .await
        .map_err(UiError::from)
}

// 「あとで見る」の登録上限の扱いは置かない（履歴の剪定対象でもない）。

/// `watch_later_add`（FR-59、仕様決定 CJ）。
/// 動画メタは `videos` 台帳へ登録され、同一動画の再登録は追加日時を
/// 変えない（冪等）。
#[tauri::command]
pub async fn watch_later_add(
    video: VideoRef,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    ytb_core::workflow::library::watch_later_add(video, db.inner(), meta_resolver.inner())
        .await
        .map_err(UiError::from)
}

/// `watch_later_remove`（FR-59）。未登録でも正常終了（冪等）。
#[tauri::command]
pub async fn watch_later_remove(video_id: String, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::library::watch_later_remove(&video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `watch_later_list`（FR-59）。追加が新しい順。
#[tauri::command]
pub async fn watch_later_list(db: State<'_, Db>) -> Result<Vec<WatchLaterEntry>, UiError> {
    ytb_core::workflow::library::watch_later_list(db.inner())
        .await
        .map_err(UiError::from)
}

/// `library_search`（FR-60、仕様決定 CK）。
/// 履歴・お気に入り・プレイリスト項目・あとで見るをタイトルとチャンネル名の
/// 部分一致 LIKE で横断検索し、同一動画は `sources` に区分を持つ 1 件へ
/// まとめる。`query` の空・空白のみは 0 件を返す（暫定解釈）。
#[tauri::command]
pub async fn library_search(
    query: String,
    limit: Option<u32>,
    db: State<'_, Db>,
) -> Result<Vec<LibrarySearchItem>, UiError> {
    ytb_core::workflow::library::library_search(&query, limit, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_list`（FR-7）。件数集計付き。
#[tauri::command]
pub async fn playlist_list(db: State<'_, Db>) -> Result<Vec<Playlist>, UiError> {
    ytb_core::workflow::playlist::playlist_list(db.inner())
        .await
        .map_err(UiError::from)
}

/// プレイリスト名の検証（トリム・非空・長さ）。
#[cfg(test)]
pub(crate) fn validate_playlist_name(name: &str) -> Result<String, UiError> {
    ytb_core::workflow::playlist::validate_playlist_name(name).map_err(UiError::from)
}

/// `playlist_create`（FR-7）。
#[tauri::command]
pub async fn playlist_create(name: String, db: State<'_, Db>) -> Result<Playlist, UiError> {
    ytb_core::workflow::playlist::playlist_create(&name, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_rename`（FR-7）。
#[tauri::command]
pub async fn playlist_rename(
    playlist_id: i64,
    name: String,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_rename(playlist_id, &name, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_delete`（FR-7）。中身は CASCADE で消える。
#[tauri::command]
pub async fn playlist_delete(playlist_id: i64, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_delete(playlist_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_items`（FR-7）。position 昇順。
/// `after_position`・`limit` の双方省略で全件（従来動作）。
/// ページングは末尾行の position を `after_position` に渡して続きを取る
/// （FR-25、仕様決定 AR）。
#[tauri::command]
pub async fn playlist_items(
    playlist_id: i64,
    after_position: Option<i64>,
    limit: Option<u32>,
    db: State<'_, Db>,
) -> Result<Vec<PlaylistEntry>, UiError> {
    ytb_core::workflow::playlist::playlist_items_page(
        playlist_id,
        after_position,
        limit,
        db.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `playlist_add`（FR-7）。末尾への追加、重複は位置を維持して無視。
#[tauri::command]
pub async fn playlist_add(
    playlist_id: i64,
    video: VideoRef,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_add(
        playlist_id,
        video,
        db.inner(),
        meta_resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `playlist_remove`（FR-7）。
/// 削除した行のスナップショット（元の `position` 付き）を返す
/// （FR-54、仕様決定 CE のトースト「元に戻す」→ `playlist_item_restore`
/// の入力）。対象行が無ければ null。
#[tauri::command]
pub async fn playlist_remove(
    playlist_id: i64,
    video_id: String,
    db: State<'_, Db>,
) -> Result<Option<PlaylistEntry>, UiError> {
    ytb_core::workflow::playlist::playlist_remove(playlist_id, &video_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_item_restore`（FR-54、仕様決定 CE）。
/// `playlist_remove` が返したスナップショットをそのまま受け取り、
/// 元の `position` が空いていれば元位置へ、埋まっていれば末尾へ復元する。
/// 戻り値は実際に登録された行（実効 `position` 付き）。
#[tauri::command]
pub async fn playlist_item_restore(
    playlist_id: i64,
    entry: PlaylistEntry,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<PlaylistEntry, UiError> {
    ytb_core::workflow::playlist::playlist_item_restore(
        playlist_id,
        entry,
        db.inner(),
        meta_resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `playlist_import` で使用するプレイリスト名を決める（FR-10、仕様決定 R・DZ）。
#[cfg(test)]
pub(crate) fn resolve_imported_playlist_name(
    name: Option<&str>,
    fetched_title: Option<&str>,
) -> Result<String, UiError> {
    ytb_core::workflow::playlist::resolve_imported_playlist_name(name, fetched_title)
        .map_err(UiError::from)
}

/// URL のクエリパラメータ `list` からプレイリスト ID を抽出する（FR-99）。
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn extract_list_id(url: &url::Url) -> Option<String> {
    ytb_core::workflow::playlist::extract_list_id(url)
}

async fn import_playlist_with(
    url: &str,
    name: Option<&str>,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
) -> Result<Playlist, UiError> {
    ytb_core::workflow::playlist::import_playlist(url, name, ytapi, resolver, db)
        .await
        .map_err(UiError::from)
}

#[cfg(test)]
fn build_playlist_sync_url(source_list_id: &str) -> String {
    ytb_core::workflow::playlist::build_playlist_sync_url(source_list_id)
}

#[cfg(test)]
async fn sync_playlist_with(
    playlist_id: i64,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    db: &Db,
) -> Result<PlaylistSyncOutcome, UiError> {
    ytb_core::workflow::playlist::sync_playlist_with(playlist_id, ytapi, resolver, db)
        .await
        .map_err(UiError::from)
}

/// `playlist_sync`（FR-101、仕様決定 EG）。
/// 取り込み済みプレイリストの `source_list_id` を用い、Phase 94 の取得経路（`fetch_title = false`）で
/// リモート項目を再取得し、未登録の動画のみを末尾へ非破壊追記する。
/// 手動作成リスト（`source_list_id == None`）はネットワークや `yt-dlp` を呼ばずに `invalid_input` を返す。
#[tauri::command]
pub async fn playlist_sync(
    playlist_id: i64,
    ytapi: State<'_, Arc<YtApi>>,
    resolver: State<'_, YtDlpResolver>,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<PlaylistSyncOutcome, UiError> {
    ytb_core::workflow::playlist::playlist_sync(
        playlist_id,
        ytapi.inner(),
        resolver.inner(),
        db.inner(),
        meta_resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `playlist_import`（FR-10・FR-99、仕様決定 R・DZ・EE）。
/// `list` クエリがある公開/限定公開プレイリストは YouTube Data API v3 を優先し、
/// 未設定・クォータ上限・一時障害時や `WL`/`HL`/`LM`/`LL*`/`RD*` 等は
/// yt-dlp の `--flat-playlist` へフォールバックする。
/// `name` 省略時は取り込んだプレイリストのタイトルを使い、
/// それも取れないときは「取り込みプレイリスト」とする（暫定）。
/// 戻り値は作成したプレイリスト（件数集計済み）。
/// 成功時は `library://playlists_changed` で作成したプレイリストを通知し、
/// deep link など画面外からの取り込みを表示中の /library が検知できるようにする
/// （設計書 §3.2）。
#[tauri::command]
pub async fn playlist_import(
    url: String,
    name: Option<String>,
    ytapi: State<'_, Arc<YtApi>>,
    resolver: State<'_, YtDlpResolver>,
    db: State<'_, Db>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
    app: AppHandle,
) -> Result<Playlist, UiError> {
    let playlist = import_playlist_with(
        &url,
        name.as_deref(),
        ytapi.inner(),
        resolver.inner(),
        db.inner(),
    )
    .await?;
    if playlist.item_count > 0 {
        meta_resolver.wake_now();
    }
    let _ = app.emit("library://playlists_changed", &playlist);
    Ok(playlist)
}

/// `playlist_reorder`（FR-11、仕様決定 T）。
/// 項目順の一括書き換え。渡した `video_ids` は現在の項目と同一集合である
/// 必要があり、一致しない場合は変更せずエラーとする（並行編集の誤適用防止）。
#[tauri::command]
pub async fn playlist_reorder(
    playlist_id: i64,
    video_ids: Vec<String>,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_reorder(playlist_id, &video_ids, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_reorder_lists`（FR-35、仕様決定 BF）。
/// プレイリスト一覧の表示順の一括書き換え。渡した `playlist_ids` は現在の
/// プレイリスト全件と同一集合である必要があり、一致しない場合は変更せず
/// エラーとする（`playlist_reorder` と同じ並行編集の誤適用防止）。
#[tauri::command]
pub async fn playlist_reorder_lists(
    playlist_ids: Vec<i64>,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_reorder_lists(&playlist_ids, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_sort`（FR-11、仕様決定 T）。
/// 投稿日時の昇順で一括ソートする（one-shot）。`published_at` の無い項目は
/// 末尾に寄せ、同キー内は現在順を保つ。
#[tauri::command]
pub async fn playlist_sort(playlist_id: i64, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_sort(playlist_id, db.inner())
        .await
        .map_err(UiError::from)
}

/// `playlist_reverse`（FR-11、仕様決定 Z）。
/// 項目順を一括で反転する（one-shot）。YouTube が新しい順で返す
/// プレイリストを投稿日時の昇順へ変える用途に使う。
#[tauri::command]
pub async fn playlist_reverse(playlist_id: i64, db: State<'_, Db>) -> Result<(), UiError> {
    ytb_core::workflow::playlist::playlist_reverse(playlist_id, db.inner())
        .await
        .map_err(UiError::from)
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
