//! videos 台帳への登録と、favorites / playlists / playlist_items /
//! watch_later テーブル、ライブラリ横断検索。

use super::*;
use crate::model::{
    FavoriteEntry, LibrarySearchItem, LibrarySource, Playlist, PlaylistEntry, WatchLaterEntry,
};

/// プレイリスト項目 `position` の許容上限（エクスポート検証・採番で共有）。
pub(crate) const MAX_PLAYLIST_ITEM_POSITION: i64 = u32::MAX as i64;

/// `playlist_add_many_with_published` の 1 項目（FR-99）。
#[derive(Debug, Clone)]
pub struct PlaylistImportItem {
    pub video: crate::model::VideoRef,
    pub published_at: Option<String>,
}

/// `library_search` Step B の点引き SQL。`playlist_items` は v29 の `idx_playlist_items_video`、
/// `favorites` / `watch_later` は主キーの被覆索引を使って `EXISTS` を `SEARCH` 化する。
const LIBRARY_SEARCH_STEP_B_SOURCES: [(LibrarySource, &str); 3] = [
    (
        LibrarySource::Favorites,
        "SELECT v.video_id, v.title, NULLIF(v.channel_id, ''),
                v.channel_title, v.thumbnail_url
         FROM videos v
         WHERE v.video_id IN (SELECT value FROM json_each(?2))
           AND (v.title LIKE ?1 ESCAPE '\\'
                OR v.channel_title LIKE ?1 ESCAPE '\\')
           AND EXISTS (SELECT 1 FROM favorites i WHERE i.video_id = v.video_id)",
    ),
    (
        LibrarySource::Playlists,
        "SELECT v.video_id, v.title, NULLIF(v.channel_id, ''),
                v.channel_title, v.thumbnail_url
         FROM videos v
         WHERE v.video_id IN (SELECT value FROM json_each(?2))
           AND (v.title LIKE ?1 ESCAPE '\\'
                OR v.channel_title LIKE ?1 ESCAPE '\\')
           AND EXISTS (SELECT 1 FROM playlist_items i WHERE i.video_id = v.video_id)",
    ),
    (
        LibrarySource::WatchLater,
        "SELECT v.video_id, v.title, NULLIF(v.channel_id, ''),
                v.channel_title, v.thumbnail_url
         FROM videos v
         WHERE v.video_id IN (SELECT value FROM json_each(?2))
           AND (v.title LIKE ?1 ESCAPE '\\'
                OR v.channel_title LIKE ?1 ESCAPE '\\')
           AND EXISTS (SELECT 1 FROM watch_later i WHERE i.video_id = v.video_id)",
    ),
];

/// `playlist_items_page_for_service` のサービス絞り込み付き静的 SQL（#703 案 B）。
const PLAYLIST_ITEMS_PAGE_SERVICE_NO_CURSOR_SQL: &str =
    "SELECT i.position, i.video_id, v.title, NULLIF(v.channel_id, ''),
            v.channel_title, v.thumbnail_url, v.published_at
     FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
     WHERE i.playlist_id = ?1 AND v.service = ?2
     ORDER BY i.position, i.rowid
     LIMIT ?3";
const PLAYLIST_ITEMS_PAGE_SERVICE_CURSOR_SQL: &str =
    "SELECT i.position, i.video_id, v.title, NULLIF(v.channel_id, ''),
            v.channel_title, v.thumbnail_url, v.published_at
     FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
     WHERE i.playlist_id = ?1 AND i.position > ?2 AND v.service = ?3
     ORDER BY i.position, i.rowid
     LIMIT ?4";

impl Db {
    /// `videos` 台帳への登録（お気に入り・プレイリスト追加の前段）。
    /// フィード由来でない動画は channel_id を `VideoRef` の値（または空文字）で
    /// 登録する。空のチャンネル ID は `channels` に JOIN しないためフィードに
    /// 現れない。既存行は非空の値だけで上書きし、is_read は触らない。
    pub(crate) fn video_upsert(
        conn: &Connection,
        v: &crate::model::VideoRef,
    ) -> Result<(), DbError> {
        Self::video_upsert_with_published(conn, v, None)
    }

    /// 借用スライスから `videos` 台帳へ登録する（`import_dump` のクローン回避用）。
    /// 規則は `video_upsert` と同じ（既存行は非空の値だけで補強し、`is_read` と
    /// 既存の `published_at` は上書きしない）。
    pub(crate) fn video_upsert_borrowed(
        conn: &Connection,
        video_id: &str,
        title: &str,
        channel_id: Option<&str>,
        channel_title: Option<&str>,
        thumbnail_url: Option<&str>,
    ) -> Result<(), DbError> {
        Self::video_upsert_with_published_borrowed(
            conn,
            video_id,
            title,
            channel_id,
            channel_title,
            thumbnail_url,
            None,
        )
    }

    /// `published_at`（`+00:00` 正規化済み）付きの `videos` 台帳登録（FR-99）。
    /// 既存行に非 NULL の `published_at`（RSS 由来等）がある場合は上書きしない
    /// （`COALESCE(videos.published_at, excluded.published_at)`）。
    pub(crate) fn video_upsert_with_published(
        conn: &Connection,
        v: &crate::model::VideoRef,
        published_at: Option<&str>,
    ) -> Result<(), DbError> {
        Self::video_upsert_with_published_borrowed(
            conn,
            &v.video_id,
            &v.title,
            v.channel_id.as_deref(),
            v.channel_title.as_deref(),
            v.thumbnail_url.as_deref(),
            published_at,
        )
    }

    fn video_upsert_with_published_borrowed(
        conn: &Connection,
        video_id: &str,
        title: &str,
        channel_id: Option<&str>,
        channel_title: Option<&str>,
        thumbnail_url: Option<&str>,
        published_at: Option<&str>,
    ) -> Result<(), DbError> {
        let published_at = published_at
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| crate::util::iso8601_ms(s).map(crate::util::iso_utc));
        let service = crate::model::service_kind_for_media_id(video_id)
            .unwrap_or(crate::model::ServiceKind::YouTube)
            .as_str();
        let mut stmt = conn.prepare_cached(
            "INSERT INTO videos (video_id, channel_id, channel_title, title, thumbnail_url, published_at, kind, service)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'video', ?7)
             ON CONFLICT (video_id) DO UPDATE SET
               channel_id = CASE WHEN excluded.channel_id <> ''
                                 THEN excluded.channel_id ELSE videos.channel_id END,
               channel_title = COALESCE(excluded.channel_title, videos.channel_title),
               title = CASE WHEN excluded.title <> ''
                            THEN excluded.title ELSE videos.title END,
               thumbnail_url = COALESCE(excluded.thumbnail_url, videos.thumbnail_url),
               published_at = COALESCE(videos.published_at, excluded.published_at),
               service = excluded.service",
        )?;
        stmt.execute(rusqlite::params![
            video_id,
            channel_id.unwrap_or(""),
            channel_title,
            title,
            thumbnail_url,
            published_at,
            service,
        ])?;
        Ok(())
    }

    /// 既存の `videos` 台帳行のみ非空メタで補完する（新規挿入や `playlist_items` 変更は行わない）。
    /// ロック外 `.await` を跨いで整数行 ID へ再書き込みせず、文字列主キー `video_id` の
    /// 既存行だけを更新したい遅延メタ補完経路で使う。更新が行われた場合 `true` を返す。
    pub fn video_enrich_existing(&self, v: &crate::model::VideoRef) -> Result<bool, DbError> {
        let conn = self.lock()?;
        let updated = conn.execute(
            "UPDATE videos SET
               channel_id = CASE WHEN ?2 <> '' THEN ?2 ELSE channel_id END,
               channel_title = COALESCE(?3, channel_title),
               title = CASE WHEN ?4 <> '' THEN ?4 ELSE title END,
               thumbnail_url = COALESCE(?5, thumbnail_url)
             WHERE video_id = ?1",
            rusqlite::params![
                v.video_id,
                v.channel_id.as_deref().unwrap_or(""),
                v.channel_title,
                v.title,
                v.thumbnail_url,
            ],
        )?;
        Ok(updated > 0)
    }

    /// お気に入り追加。`videos` 登録と同じトランザクションで行う。
    pub fn favorite_add(&self, v: &crate::model::VideoRef) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        Self::video_upsert(&tx, v)?;
        tx.execute(
            "INSERT OR IGNORE INTO favorites (video_id) VALUES (?1)",
            [&v.video_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// お気に入り解除。戻り値は削除した行のスナップショット
    /// （FR-54、仕様決定 CE の「元に戻す」復元用）。対象行が無ければ None。
    pub fn favorite_remove(&self, video_id: &str) -> Result<Option<FavoriteEntry>, DbError> {
        let conn = self.lock()?;
        let removed = Self::favorite_get_conn(&conn, video_id)?;
        conn.execute("DELETE FROM favorites WHERE video_id = ?1", [video_id])?;
        Ok(removed)
    }

    /// `favorite_remove` で取得したスナップショットの復元
    /// （FR-54、仕様決定 CE）。`added_at` も削除前の値へ戻す。
    /// `videos` 台帳のメタは `favorite_add` と同じ規則で補強する。
    /// 既存行がある場合はスナップショットで置き換える。
    pub fn favorite_restore(&self, entry: &FavoriteEntry) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        Self::video_upsert(
            &tx,
            &crate::model::VideoRef {
                video_id: entry.video_id.clone(),
                title: entry.title.clone(),
                channel_id: entry.channel_id.clone(),
                channel_title: entry.channel_title.clone(),
                thumbnail_url: entry.thumbnail_url.clone(),
            },
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO favorites (video_id, added_at) VALUES (?1, ?2)",
            rusqlite::params![entry.video_id, entry.added_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// お気に入り 1 件分（`favorite_remove` のスナップショット取得用）。
    /// 表示メタは `favorite_list` と同じ JOIN で取る。
    fn favorite_get_conn(
        conn: &Connection,
        video_id: &str,
    ) -> Result<Option<FavoriteEntry>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT f.video_id, v.title, NULLIF(v.channel_id, ''), v.channel_title,
                    v.thumbnail_url, f.added_at
             FROM favorites f JOIN videos v ON v.video_id = f.video_id
             WHERE f.video_id = ?1",
        )?;
        let mut rows = stmt.query([video_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(FavoriteEntry {
                video_id: row.get(0)?,
                title: row.get(1)?,
                channel_id: row.get(2)?,
                channel_title: row.get(3)?,
                thumbnail_url: row.get(4)?,
                added_at: row.get(5)?,
            })),
            None => Ok(None),
        }
    }

    /// お気に入り一覧。追加が新しい順。
    pub fn favorite_list(&self) -> Result<Vec<FavoriteEntry>, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT f.video_id, v.title, NULLIF(v.channel_id, ''), v.channel_title,
                        v.thumbnail_url, f.added_at
                 FROM favorites f JOIN videos v ON v.video_id = f.video_id
                 ORDER BY f.added_at DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(FavoriteEntry {
                    video_id: row.get(0)?,
                    title: row.get(1)?,
                    channel_id: row.get(2)?,
                    channel_title: row.get(3)?,
                    thumbnail_url: row.get(4)?,
                    added_at: row.get(5)?,
                });
            }
            Ok(out)
        })
    }

    pub(super) fn favorite_video_ids_conn(conn: &Connection) -> Result<HashSet<String>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT f.video_id FROM favorites f JOIN videos v ON v.video_id = f.video_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = HashSet::new();
        while let Some(row) = rows.next()? {
            out.insert(row.get::<_, String>(0)?);
        }
        Ok(out)
    }

    pub(super) fn playlist_list_conn(conn: &Connection) -> Result<Vec<Playlist>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.name, p.sort_order, COUNT(i.video_id) AS item_count,
                    p.source_list_id, p.synced_at
             FROM playlists p LEFT JOIN playlist_items i ON i.playlist_id = p.id
             GROUP BY p.id
             ORDER BY p.sort_order, p.id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                sort_order: row.get(2)?,
                item_count: row.get(3)?,
                source_list_id: row.get(4)?,
                synced_at: row.get(5)?,
            });
        }
        Ok(out)
    }

    /// プレイリスト一覧。`item_count` は LEFT JOIN の件数集計。
    pub fn playlist_list(&self) -> Result<Vec<Playlist>, DbError> {
        self.with_read_conn(Self::playlist_list_conn)
    }

    /// プレイリスト 1 件取得（FR-101、テスト検証用）。存在しない場合は `None`。
    #[cfg(test)]
    pub fn playlist_get(&self, playlist_id: i64) -> Result<Option<Playlist>, DbError> {
        let conn = self.lock()?;
        Self::playlist_get_conn(&conn, playlist_id)
    }

    /// プレイリスト 1 件と現在の復元世代（`import_epoch`）を同一ロック内で取得する（FR-101）。
    pub fn playlist_get_with_epoch(
        &self,
        playlist_id: i64,
    ) -> Result<Option<(Playlist, u64)>, DbError> {
        let conn = self.lock()?;
        let epoch = self.import_epoch.load(Ordering::Acquire);
        Ok(Self::playlist_get_conn(&conn, playlist_id)?.map(|pl| (pl, epoch)))
    }

    fn playlist_get_conn(conn: &Connection, playlist_id: i64) -> Result<Option<Playlist>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.name, p.sort_order, COUNT(i.video_id) AS item_count,
                    p.source_list_id, p.synced_at
             FROM playlists p LEFT JOIN playlist_items i ON i.playlist_id = p.id
             WHERE p.id = ?1
             GROUP BY p.id",
        )?;
        let mut rows = stmt.query([playlist_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                sort_order: row.get(2)?,
                item_count: row.get(3)?,
                source_list_id: row.get(4)?,
                synced_at: row.get(5)?,
            })),
            None => Ok(None),
        }
    }

    /// プレイリスト作成（FR-7）。一覧の末尾に置くため `sort_order` は
    /// 既存の最大値 + 1 とする（FR-35、仕様決定 BF）。並べ替え前の全行 0 の
    /// データでも `ORDER BY sort_order, id` の作成順を崩さない。
    /// 取り込み（`playlist_import`）もこの経路で作る。
    pub fn playlist_create(&self, name: &str) -> Result<Playlist, DbError> {
        let conn = self.lock()?;
        let sort_order: i64 = conn.query_row(
            "INSERT INTO playlists (name, sort_order)
             VALUES (?1, (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM playlists))
             RETURNING sort_order",
            [name],
            |r| r.get(0),
        )?;
        Ok(Playlist {
            id: conn.last_insert_rowid(),
            name: name.to_string(),
            sort_order,
            item_count: 0,
            source_list_id: None,
            synced_at: None,
        })
    }

    /// プレイリスト作成・一括動画追加・任意同期メタ設定を単一トランザクションで原子実行する（FR-7・FR-99・FR-101）。
    /// 重複動画は位置維持で無視されるため、戻り値の `item_count` は実登録件数となる。
    pub fn playlist_create_with_items<'a>(
        &self,
        name: &str,
        items: impl IntoIterator<Item = (&'a crate::model::VideoRef, Option<&'a str>)>,
        sync_meta: Option<(&str, &str)>,
    ) -> Result<Playlist, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let (source_list_id, synced_at) = match sync_meta {
            Some((src_id, ts)) => (Some(src_id), Some(ts)),
            None => (None, None),
        };
        let sort_order: i64 = tx.query_row(
            "INSERT INTO playlists (name, sort_order, source_list_id, synced_at)
             VALUES (?1, (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM playlists), ?2, ?3)
             RETURNING sort_order",
            rusqlite::params![name, source_list_id, synced_at],
            |r| r.get(0),
        )?;
        let playlist_id = tx.last_insert_rowid();
        let added_count = Self::playlist_add_many_tx(&tx, playlist_id, items)?;
        tx.commit()?;
        Ok(Playlist {
            id: playlist_id,
            name: name.to_string(),
            sort_order,
            item_count: added_count as i64,
            source_list_id: source_list_id.map(str::to_string),
            synced_at: synced_at.map(str::to_string),
        })
    }

    /// プレイリスト作成と初回動画追加を単一トランザクションで原子実行する（FR-7・`[PRG-001]`）。
    /// DB ロック外（`.await`）をまたいで新規整数行 ID を引き回さないため `import_epoch` 競合を起こさない。
    pub fn playlist_create_and_add(
        &self,
        name: &str,
        v: &crate::model::VideoRef,
    ) -> Result<Playlist, DbError> {
        self.playlist_create_with_items(name, std::iter::once((v, None)), None)
    }

    /// プレイリストの同期メタ（`source_list_id` と `synced_at`）を設定する（FR-101、仕様決定 EG）。
    /// 対象プレイリストが存在しない場合は `DbError::NotFound`。
    pub fn playlist_set_sync_meta(
        &self,
        playlist_id: i64,
        source_list_id: &str,
        synced_at: &str,
    ) -> Result<Playlist, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE playlists SET source_list_id = ?2, synced_at = ?3 WHERE id = ?1",
            rusqlite::params![playlist_id, source_list_id, synced_at],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound);
        }
        let playlist = Self::playlist_get_conn(&tx, playlist_id)?.ok_or(DbError::NotFound)?;
        tx.commit()?;
        Ok(playlist)
    }

    /// プレイリスト一覧の並べ替え（FR-35、仕様決定 BF）。`playlist_ids` が
    /// 現在のプレイリスト全件と同一集合（順不同・重複なし）であることを
    /// このトランザクション内で検証し、一致しない場合は
    /// `DbError::MismatchedItems` で変更しない。一致すれば `sort_order` を
    /// 渡した順に 0..n-1 へ振り直す（`playlist_reorder` と同じ方針）。
    pub fn playlist_reorder_lists(&self, playlist_ids: &[i64]) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut current: Vec<i64> = Vec::new();
        {
            let mut stmt = tx.prepare_cached("SELECT id FROM playlists")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                current.push(row.get(0)?);
            }
        }
        let incoming: std::collections::HashSet<i64> = playlist_ids.iter().copied().collect();
        let same = playlist_ids.len() == current.len()
            && incoming.len() == playlist_ids.len()
            && current.iter().all(|id| incoming.contains(id));
        if !same {
            return Err(DbError::MismatchedItems);
        }
        {
            let mut stmt =
                tx.prepare_cached("UPDATE playlists SET sort_order = ?2 WHERE id = ?1")?;
            for (pos, id) in playlist_ids.iter().enumerate() {
                stmt.execute(rusqlite::params![id, pos as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 名称変更。対象が存在しなければ `DbError::NotFound`。
    pub fn playlist_rename(&self, playlist_id: i64, name: &str) -> Result<(), DbError> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE playlists SET name = ?1 WHERE id = ?2",
            rusqlite::params![name, playlist_id],
        )?;
        if n == 0 {
            return Err(DbError::NotFound);
        }
        Ok(())
    }

    /// プレイリスト削除。`playlist_items` は ON DELETE CASCADE で連動して消える。
    pub fn playlist_delete(&self, playlist_id: i64) -> Result<(), DbError> {
        let conn = self.lock()?;
        let n = conn.execute("DELETE FROM playlists WHERE id = ?1", [playlist_id])?;
        if n == 0 {
            return Err(DbError::NotFound);
        }
        Ok(())
    }

    /// プレイリストの中身。position 昇順。
    /// 書き込み直後の Read-Your-Own-Writes 件数確認用（`conn` 上で実行する）。
    pub fn playlist_item_count(&self, playlist_id: i64) -> Result<i64, DbError> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM playlist_items WHERE playlist_id = ?1",
            [playlist_id],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    pub fn playlist_items(&self, playlist_id: i64) -> Result<Vec<PlaylistEntry>, DbError> {
        self.playlist_items_page(playlist_id, None, None)
    }

    /// `playlist_items` の分割取得版（FR-25、仕様決定 AR）。
    /// `after_position` より後ろの項目を `limit` 件まで返す。
    /// どちらも None のとき全件（従来の `playlist_items` と同じ）。
    pub fn playlist_items_page(
        &self,
        playlist_id: i64,
        after_position: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<PlaylistEntry>, DbError> {
        self.playlist_items_page_for_service(playlist_id, after_position, limit, None)
    }

    /// サービス絞り込み付きのプレイリスト項目分割取得（#703 案 B）。
    /// `service` は `None`（全サービス）/ `"youtube"` / `"twitch"`（大文字小文字・前後空白無視）。
    /// 未知の非空サービス文字列は fail-closed で空配列を返す。
    pub fn playlist_items_page_for_service(
        &self,
        playlist_id: i64,
        after_position: Option<i64>,
        limit: Option<u32>,
        service: Option<&str>,
    ) -> Result<Vec<PlaylistEntry>, DbError> {
        let svc = match feed::normalized_service_filter(service) {
            None => None,
            Some(Ok(s)) => Some(s),
            Some(Err(())) => return Ok(Vec::new()),
        };
        // SQLite は LIMIT -1 で制限なしになる
        let sql_limit = limit.map(|l| l as i64).unwrap_or(-1);
        self.with_read_conn(|conn| {
            let mut stmt;
            let mut rows = match (svc, after_position) {
                (None, _) => {
                    stmt = conn.prepare_cached(
                        "SELECT i.position, i.video_id, v.title, NULLIF(v.channel_id, ''),
                                v.channel_title, v.thumbnail_url, v.published_at
                         FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
                         WHERE i.playlist_id = ?1 AND (?2 IS NULL OR i.position > ?2)
                         ORDER BY i.position, i.rowid
                         LIMIT ?3",
                    )?;
                    stmt.query(rusqlite::params![playlist_id, after_position, sql_limit])?
                }
                (Some(s), None) => {
                    stmt = conn.prepare_cached(PLAYLIST_ITEMS_PAGE_SERVICE_NO_CURSOR_SQL)?;
                    stmt.query(rusqlite::params![playlist_id, s, sql_limit])?
                }
                (Some(s), Some(pos)) => {
                    stmt = conn.prepare_cached(PLAYLIST_ITEMS_PAGE_SERVICE_CURSOR_SQL)?;
                    stmt.query(rusqlite::params![playlist_id, pos, s, sql_limit])?
                }
            };
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(PlaylistEntry {
                    position: row.get(0)?,
                    video_id: row.get(1)?,
                    title: row.get(2)?,
                    channel_id: row.get(3)?,
                    channel_title: row.get(4)?,
                    thumbnail_url: row.get(5)?,
                    published_at: row.get(6)?,
                    import_epoch: None,
                });
            }
            Ok(out)
        })
    }

    /// プレイリスト末尾への追加。`videos` 登録と同じトランザクションで行い、
    /// position は末尾 + 1。既登録の動画は重複登録しない（位置は維持）。
    /// 存在しないプレイリストには `DbError::NotFound`。
    pub fn playlist_add(
        &self,
        playlist_id: i64,
        v: &crate::model::VideoRef,
    ) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            [playlist_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DbError::NotFound);
        }
        Self::video_upsert(&tx, v)?;
        let next_pos = Self::next_playlist_position(&tx, playlist_id)?;
        tx.execute(
            "INSERT OR IGNORE INTO playlist_items (playlist_id, video_id, position)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![playlist_id, v.video_id, next_pos],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// プレイリスト末尾の次の `position` を算出する。
    /// 既存行の `position` は書き換えず（ページングカーソル・表示順の安定を維持）、
    /// `i64::MAX` 超過時のみ `DbError::Io(InvalidData)` で拒否する。
    fn next_playlist_position(tx: &Connection, playlist_id: i64) -> Result<i64, DbError> {
        let max_pos: Option<i64> = tx.query_row(
            "SELECT MAX(position) FROM playlist_items WHERE playlist_id = ?1",
            [playlist_id],
            |r| r.get(0),
        )?;
        match max_pos {
            Some(pos) => pos
                .checked_add(1)
                .ok_or_else(Self::playlist_position_overflow_err),
            None => Ok(0),
        }
    }

    fn playlist_position_overflow_err() -> DbError {
        DbError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("プレイリスト位置が許容範囲外です（0..={}）", i64::MAX),
        ))
    }

    /// 取り込みなどの一括追加。`playlist_add` の末尾追加を 1 トランザクションで
    /// まとめて行う（重複は位置を維持して無視）。
    pub fn playlist_add_many(
        &self,
        playlist_id: i64,
        items: &[crate::model::VideoRef],
    ) -> Result<(), DbError> {
        self.playlist_add_many_inner(playlist_id, items.iter().map(|v| (v, None)))
    }

    /// `published_at` 付きの取り込み用一括追加（FR-99）。
    /// `playlist_add_many` と同じ単一トランザクション・末尾追加・`INSERT OR IGNORE` 規則で登録する。
    pub fn playlist_add_many_with_published(
        &self,
        playlist_id: i64,
        items: &[PlaylistImportItem],
    ) -> Result<(), DbError> {
        self.playlist_add_many_inner(
            playlist_id,
            items
                .iter()
                .map(|it| (&it.video, it.published_at.as_deref())),
        )
    }

    fn playlist_add_many_inner<'a>(
        &self,
        playlist_id: i64,
        items: impl IntoIterator<Item = (&'a crate::model::VideoRef, Option<&'a str>)>,
    ) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        Self::playlist_add_many_tx(&tx, playlist_id, items)?;
        tx.commit()?;
        Ok(())
    }

    /// 既存プレイリストへ未登録動画のみを末尾（`MAX(position) + 1`）へ非破壊追記し、
    /// `videos` メタ（`published_at` を含む）を補強し、`synced_at` を更新する（FR-101、仕様決定 EG）。
    /// 適用直前の同一トランザクション内で復元世代（`expected_import_epoch`）と
    /// `source_list_id`（`expected_source_list_id`）の一致を検証し、同期中のバックアップ復元等で
    /// 別プレイリストへ混入することを防ぐ。
    /// 戻り値は更新後の `Playlist` と今回新規追加された件数。
    pub fn playlist_sync_apply(
        &self,
        playlist_id: i64,
        expected_source_list_id: &str,
        expected_import_epoch: u64,
        items: &[PlaylistImportItem],
        synced_at: &str,
    ) -> Result<(Playlist, usize), DbError> {
        let mut conn = self.lock()?;
        if self.import_epoch.load(Ordering::Acquire) != expected_import_epoch {
            return Err(DbError::StaleSync);
        }
        let tx = conn.transaction()?;
        let current = Self::playlist_get_conn(&tx, playlist_id)?.ok_or(DbError::NotFound)?;
        if current.source_list_id.as_deref().map(str::trim) != Some(expected_source_list_id) {
            return Err(DbError::StaleSync);
        }
        let added_count = Self::playlist_add_many_tx(
            &tx,
            playlist_id,
            items
                .iter()
                .map(|it| (&it.video, it.published_at.as_deref())),
        )?;
        tx.execute(
            "UPDATE playlists SET synced_at = ?2 WHERE id = ?1",
            rusqlite::params![playlist_id, synced_at],
        )?;
        let playlist = Self::playlist_get_conn(&tx, playlist_id)?.ok_or(DbError::NotFound)?;
        tx.commit()?;
        Ok((playlist, added_count))
    }

    fn playlist_add_many_tx<'a>(
        tx: &Connection,
        playlist_id: i64,
        items: impl IntoIterator<Item = (&'a crate::model::VideoRef, Option<&'a str>)>,
    ) -> Result<usize, DbError> {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            [playlist_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DbError::NotFound);
        }
        // ループ内の MAX(position) 再計算を避け、現在の末尾位置を 1 回だけ引いて進める
        let mut next_pos: Option<i64> = Some(Self::next_playlist_position(tx, playlist_id)?);
        let mut added_count = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO playlist_items (playlist_id, video_id, position)
                 VALUES (?1, ?2, ?3)",
            )?;
            for (v, published_at) in items {
                Self::video_upsert_with_published(tx, v, published_at)?;
                let pos = match next_pos {
                    Some(p) => p,
                    None => {
                        let already_exists: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM playlist_items
                              WHERE playlist_id = ?1 AND video_id = ?2)",
                            rusqlite::params![playlist_id, v.video_id],
                            |r| r.get(0),
                        )?;
                        if already_exists {
                            continue;
                        }
                        Self::next_playlist_position(tx, playlist_id)?
                    }
                };
                let inserted = stmt.execute(rusqlite::params![playlist_id, v.video_id, pos])?;
                if inserted > 0 {
                    next_pos = pos.checked_add(1);
                    added_count += 1;
                }
            }
        }
        Ok(added_count)
    }

    /// 項目順の一括書き換え（仕様決定 T）。`video_ids` が現項目と
    /// 同一集合（順不同・重複なし）であることをこのトランザクション内で
    /// 検証し、一致しない場合は `DbError::MismatchedItems` で変更しない
    /// （検証と更新の分離による並行編集の誤適用を防ぐ）。
    /// 存在しないプレイリストは `DbError::NotFound`。
    pub fn playlist_reorder(&self, playlist_id: i64, video_ids: &[String]) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            [playlist_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DbError::NotFound);
        }
        let mut current: Vec<String> = Vec::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT video_id FROM playlist_items WHERE playlist_id = ?1 ORDER BY position",
            )?;
            let mut rows = stmt.query([playlist_id])?;
            while let Some(row) = rows.next()? {
                current.push(row.get(0)?);
            }
        }
        // 大きなプレイリストでも線形で比較できるよう集合照合にする
        let incoming: std::collections::HashSet<&String> = video_ids.iter().collect();
        let same = video_ids.len() == current.len()
            && incoming.len() == video_ids.len()
            && current.iter().all(|id| incoming.contains(id));
        if !same {
            return Err(DbError::MismatchedItems);
        }
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE playlist_items SET position = ?3
                 WHERE playlist_id = ?1 AND video_id = ?2",
            )?;
            for (pos, vid) in video_ids.iter().enumerate() {
                stmt.execute(rusqlite::params![playlist_id, vid, pos as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 項目順の一括反転（FR-11、仕様決定 Z）。
    /// 読み出しと書き込みを同一書き込みトランザクションで行い、
    /// 並行編集の途中状態を拾わない。存在しないプレイリストは `DbError::NotFound`。
    pub fn playlist_reverse(&self, playlist_id: i64) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            [playlist_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DbError::NotFound);
        }
        let mut current: Vec<String> = Vec::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT video_id FROM playlist_items WHERE playlist_id = ?1 ORDER BY position",
            )?;
            let mut rows = stmt.query([playlist_id])?;
            while let Some(row) = rows.next()? {
                current.push(row.get(0)?);
            }
        }
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE playlist_items SET position = ?3
                 WHERE playlist_id = ?1 AND video_id = ?2",
            )?;
            for (pos, vid) in current.iter().rev().enumerate() {
                stmt.execute(rusqlite::params![playlist_id, vid, pos as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// プレイリスト項目の個別削除。戻り値は削除した行のスナップショット
    /// （FR-54、仕様決定 CE の「元に戻す」復元用）。対象行が無ければ None。
    /// 削除しても他項目の position は振り直さない（空き番は残る）。
    pub fn playlist_remove(
        &self,
        playlist_id: i64,
        video_id: &str,
    ) -> Result<Option<PlaylistEntry>, DbError> {
        let conn = self.lock()?;
        let epoch = self.import_epoch.load(Ordering::Acquire);
        let mut removed = Self::playlist_item_get_conn(&conn, playlist_id, video_id)?;
        conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![playlist_id, video_id],
        )?;
        if let Some(ref mut entry) = removed {
            entry.import_epoch = Some(epoch);
        }
        Ok(removed)
    }

    /// `playlist_remove` で取得したスナップショットの復元
    /// （FR-54、仕様決定 CE）。スナップショットの `position` が他項目に
    /// 使われていなければ元位置へ、埋まっていれば末尾（MAX(position)+1）へ
    /// 挿す（暫定: 削除と追加の間に並べ替えや末尾への追加が走った場合の
    /// 収束先）。同一動画が既に登録済みなら既存行をそのまま返す（冪等）。
    /// 存在しないプレイリストは `DbError::NotFound`。
    #[cfg(test)]
    pub fn playlist_item_restore(
        &self,
        playlist_id: i64,
        v: &crate::model::VideoRef,
        position: i64,
    ) -> Result<PlaylistEntry, DbError> {
        self.playlist_item_restore_with_epoch(playlist_id, v, position, None)
    }

    /// `playlist_item_restore` の `import_epoch` 照合付き実装。
    /// `expected_import_epoch` が指定されており復元世代が変化していれば
    /// `DbError::StaleSync` で中止し、バックアップ復元後の別リストへ書き込まない。
    pub fn playlist_item_restore_with_epoch(
        &self,
        playlist_id: i64,
        v: &crate::model::VideoRef,
        position: i64,
        expected_import_epoch: Option<u64>,
    ) -> Result<PlaylistEntry, DbError> {
        let mut conn = self.lock()?;
        if expected_import_epoch.is_some_and(|e| e != self.import_epoch.load(Ordering::Acquire)) {
            return Err(DbError::StaleSync);
        }
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            [playlist_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DbError::NotFound);
        }
        // 旧版 DB で MAX_PLAYLIST_ITEM_POSITION を超えた位置に保存された行も
        // 空きスロットであれば元位置へそのまま復元できるよう、負値のみ拒否する。
        if position < 0 {
            return Err(Self::playlist_position_overflow_err());
        }
        Self::video_upsert(&tx, v)?;
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlist_items
              WHERE playlist_id = ?1 AND position = ?2)",
            rusqlite::params![playlist_id, position],
            |r| r.get(0),
        )?;
        let target = if occupied {
            Self::next_playlist_position(&tx, playlist_id)?
        } else {
            position
        };
        tx.execute(
            "INSERT OR IGNORE INTO playlist_items (playlist_id, video_id, position)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![playlist_id, v.video_id, target],
        )?;
        let entry = Self::playlist_item_get_conn(&tx, playlist_id, &v.video_id)?
            .ok_or(DbError::NotFound)?;
        tx.commit()?;
        Ok(entry)
    }

    /// プレイリスト項目 1 件（削除スナップショットと復元結果の取得用）。
    /// 表示メタは `playlist_items_page` と同じ JOIN で取る。
    fn playlist_item_get_conn(
        conn: &Connection,
        playlist_id: i64,
        video_id: &str,
    ) -> Result<Option<PlaylistEntry>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT i.position, i.video_id, v.title, NULLIF(v.channel_id, ''),
                    v.channel_title, v.thumbnail_url, v.published_at
             FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
             WHERE i.playlist_id = ?1 AND i.video_id = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![playlist_id, video_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(PlaylistEntry {
                position: row.get(0)?,
                video_id: row.get(1)?,
                title: row.get(2)?,
                channel_id: row.get(3)?,
                channel_title: row.get(4)?,
                thumbnail_url: row.get(5)?,
                published_at: row.get(6)?,
                import_epoch: None,
            })),
            None => Ok(None),
        }
    }

    /// 「あとで見る」登録（FR-59、仕様決定 CJ）。`videos` 台帳への登録と
    /// 同じトランザクションで行う。既登録の動画は追加日時を変えない
    /// （INSERT OR IGNORE で冪等）。
    pub fn watch_later_add(&self, v: &crate::model::VideoRef) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        Self::video_upsert(&tx, v)?;
        tx.execute(
            "INSERT OR IGNORE INTO watch_later (video_id) VALUES (?1)",
            [&v.video_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 「あとで見る」解除。未登録でも正常終了（冪等）。
    pub fn watch_later_remove(&self, video_id: &str) -> Result<(), DbError> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM watch_later WHERE video_id = ?1", [video_id])?;
        Ok(())
    }

    /// 「あとで見る」一覧（FR-59）。追加が新しい順。
    /// 動画メタは `videos` 台帳から JOIN で取る（favorites と同じ規則）。
    pub fn watch_later_list(&self) -> Result<Vec<WatchLaterEntry>, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT w.video_id, v.title, NULLIF(v.channel_id, ''), v.channel_title,
                        v.thumbnail_url, w.added_at
                 FROM watch_later w JOIN videos v ON v.video_id = w.video_id
                 ORDER BY w.added_at DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(WatchLaterEntry {
                    video_id: row.get(0)?,
                    title: row.get(1)?,
                    channel_id: row.get(2)?,
                    channel_title: row.get(3)?,
                    thumbnail_url: row.get(4)?,
                    added_at: row.get(5)?,
                });
            }
            Ok(out)
        })
    }

    pub(super) fn watch_later_video_ids_conn(
        conn: &Connection,
    ) -> Result<HashSet<String>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT w.video_id FROM watch_later w JOIN videos v ON v.video_id = w.video_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = HashSet::new();
        while let Some(row) = rows.next()? {
            out.insert(row.get::<_, String>(0)?);
        }
        Ok(out)
    }

    /// ライブラリ横断検索（FR-60、仕様決定 CK）。
    /// 履歴・お気に入り・プレイリスト項目・あとで見るをタイトルと
    /// チャンネル名の部分一致 LIKE で検索し、同一動画は 1 件にまとめて
    /// ヒットした区分の列（`sources`）を返す。`query` の空・空白のみは
    /// 0 件を返す（全件列挙の用途ではない。暫定解釈）。
    /// 表示メタは区分をまたいだ先出の行を使い、空欄は後出の行で補完する。
    /// 並びは「履歴の新しい順 → お気に入りの新しい順 → プレイリストの
    /// 登録順 → あとで見るの新しい順」の先出順（暫定解釈）。
    /// `limit` は統合後の件数上限。
    pub fn library_search(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<Vec<LibrarySearchItem>, DbError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let max_items = limit as usize;
        let pattern = like_pattern(trimmed);
        // Step A: 既存先出順を維持したまま最大 `limit` 件の候補 video_id を有界取得する。
        // 境界を跨ぐ重複動画の sources 欠落と空欄メタ補完漏れは Step B の点引きで解消する。
        const STEP_A_SOURCES: [(LibrarySource, &str); 3] = [
            (
                LibrarySource::Favorites,
                "SELECT i.video_id, v.title, NULLIF(v.channel_id, ''),
                        v.channel_title, v.thumbnail_url
                 FROM favorites i JOIN videos v ON v.video_id = i.video_id
                 WHERE v.title LIKE ?1 ESCAPE '\\'
                    OR v.channel_title LIKE ?1 ESCAPE '\\'
                 ORDER BY i.added_at DESC
                 LIMIT ?2",
            ),
            (
                LibrarySource::Playlists,
                "SELECT video_id, title, channel_id, channel_title, thumbnail_url
                 FROM (
                   SELECT i.video_id, v.title, NULLIF(v.channel_id, '') AS channel_id,
                          v.channel_title, v.thumbnail_url,
                          i.playlist_id, i.position,
                          ROW_NUMBER() OVER (
                            PARTITION BY i.video_id
                            ORDER BY i.playlist_id, i.position
                          ) AS rn
                   FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
                   WHERE v.title LIKE ?1 ESCAPE '\\'
                      OR v.channel_title LIKE ?1 ESCAPE '\\'
                 )
                 WHERE rn = 1
                 ORDER BY playlist_id, position
                 LIMIT ?2",
            ),
            (
                LibrarySource::WatchLater,
                "SELECT i.video_id, v.title, NULLIF(v.channel_id, ''),
                        v.channel_title, v.thumbnail_url
                 FROM watch_later i JOIN videos v ON v.video_id = i.video_id
                 WHERE v.title LIKE ?1 ESCAPE '\\'
                    OR v.channel_title LIKE ?1 ESCAPE '\\'
                 ORDER BY i.added_at DESC
                 LIMIT ?2",
            ),
        ];
        self.with_read_tx(|conn| {
            let mut items: Vec<LibrarySearchItem> = Vec::new();
            let mut index: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            let mut exhausted = [false; 3];
            {
                // 履歴は自身の列に加えて videos 台帳のメタでも照合する
                // （履歴行の channel 列が未入力でも台帳にあれば拾う。
                // 照合は title・channel_title の部分一致で FR-61 と同じ規則）
                let mut stmt = conn.prepare_cached(
                    "SELECT w.video_id,
                            COALESCE(NULLIF(w.title, ''), v.title, ''),
                            COALESCE(NULLIF(w.channel_id, ''), NULLIF(v.channel_id, '')),
                            COALESCE(w.channel_title, v.channel_title),
                            v.thumbnail_url
                     FROM watch_history w
                     LEFT JOIN videos v ON v.video_id = w.video_id
                     WHERE w.title LIKE ?1 ESCAPE '\\'
                        OR w.channel_title LIKE ?1 ESCAPE '\\'
                        OR v.title LIKE ?1 ESCAPE '\\'
                        OR v.channel_title LIKE ?1 ESCAPE '\\'
                     ORDER BY w.last_watched_at DESC, w.rowid DESC
                     LIMIT ?2",
                )?;
                let mut rows = stmt.query(rusqlite::params![&pattern, i64::from(limit)])?;
                while let Some(row) = rows.next()? {
                    merge_search_hit_bounded(
                        &mut items,
                        &mut index,
                        LibrarySource::History,
                        row,
                        max_items,
                    )?;
                }
            }
            for (slot, &(source, sql)) in STEP_A_SOURCES.iter().enumerate() {
                if items.len() >= max_items {
                    break;
                }
                let fetch_limit = i64::from(limit).saturating_add(index.len() as i64);
                // 動画メタは videos 台帳から JOIN で取る（一覧取得と同じ規則）
                let mut stmt = conn.prepare_cached(sql)?;
                let mut rows = stmt.query(rusqlite::params![&pattern, fetch_limit])?;
                let mut row_count = 0i64;
                let mut broke_early = false;
                while let Some(row) = rows.next()? {
                    row_count += 1;
                    merge_search_hit_bounded(&mut items, &mut index, source, row, max_items)?;
                    if items.len() >= max_items {
                        broke_early = true;
                        break;
                    }
                }
                exhausted[slot] = !broke_early && row_count < fetch_limit;
            }
            // Step B: Step A で取り切っていないソースだけを対象に、採用済み video_id 集合を
            // 点引きして sources ラベルと空欄メタを補完する。
            for (slot, &(source, sql)) in LIBRARY_SEARCH_STEP_B_SOURCES.iter().enumerate() {
                if exhausted[slot] || items.is_empty() {
                    continue;
                }
                let missing_ids: Vec<&str> = items
                    .iter()
                    .filter(|it| !it.sources.contains(&source))
                    .map(|it| it.video_id.as_str())
                    .collect();
                if missing_ids.is_empty() {
                    continue;
                }
                let ids_json = serde_json::to_string(&missing_ids)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                let mut stmt = conn.prepare_cached(sql)?;
                let mut rows = stmt.query(rusqlite::params![&pattern, ids_json])?;
                while let Some(row) = rows.next()? {
                    merge_search_hit_existing(&mut items, &index, source, row)?;
                }
            }
            Ok(items)
        })
    }
}

/// `library_search` Step A の 1 行分の統合。新規挿入は `max_items` 未満のときだけ行う。
fn merge_search_hit_bounded(
    items: &mut Vec<LibrarySearchItem>,
    index: &mut std::collections::HashMap<String, usize>,
    source: LibrarySource,
    row: &rusqlite::Row<'_>,
    max_items: usize,
) -> Result<(), rusqlite::Error> {
    let video_id: String = row.get(0)?;
    if let Some(&i) = index.get(&video_id) {
        merge_search_hit_into(&mut items[i], source, row)?;
    } else if items.len() < max_items {
        index.insert(video_id.clone(), items.len());
        items.push(LibrarySearchItem {
            video_id,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            channel_id: row.get(2)?,
            channel_title: row.get(3)?,
            thumbnail_url: row.get(4)?,
            sources: vec![source],
        });
    }
    Ok(())
}

/// `library_search` Step B の 1 行分の統合。採用済みの `video_id` にだけ
/// `sources` への区分追加と空欄メタの補完を行う。
fn merge_search_hit_existing(
    items: &mut [LibrarySearchItem],
    index: &std::collections::HashMap<String, usize>,
    source: LibrarySource,
    row: &rusqlite::Row<'_>,
) -> Result<(), rusqlite::Error> {
    let video_id: String = row.get(0)?;
    if let Some(&i) = index.get(&video_id) {
        merge_search_hit_into(&mut items[i], source, row)?;
    }
    Ok(())
}

fn merge_search_hit_into(
    it: &mut LibrarySearchItem,
    source: LibrarySource,
    row: &rusqlite::Row<'_>,
) -> Result<(), rusqlite::Error> {
    if it.title.is_empty() {
        it.title = row.get::<_, Option<String>>(1)?.unwrap_or_default();
    }
    if it.channel_id.is_none() {
        it.channel_id = row.get(2)?;
    }
    if it.channel_title.is_none() {
        it.channel_title = row.get(3)?;
    }
    if it.thumbnail_url.is_none() {
        it.thumbnail_url = row.get(4)?;
    }
    if !it.sources.contains(&source) {
        it.sources.push(source);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::VideoRef;

    fn video(
        id: &str,
        title: &str,
        channel_id: Option<&str>,
        channel_title: Option<&str>,
    ) -> VideoRef {
        VideoRef {
            video_id: id.to_string(),
            title: title.to_string(),
            channel_id: channel_id.map(str::to_string),
            channel_title: channel_title.map(str::to_string),
            thumbnail_url: None,
        }
    }

    #[test]
    fn library_search_boundary_duplicates_and_order() {
        let db = Db::connect_in_memory().unwrap();
        let conn = db.lock().unwrap();
        // 履歴に v1, v2（v1 が最新）
        conn.execute(
            "INSERT INTO watch_history (video_id, title, channel_title, last_watched_at)
             VALUES ('vid_dup_001', '共通タイトル 1', 'CH', '2026-01-03 00:00:00'),
                    ('vid_dup_002', '共通タイトル 2', 'CH', '2026-01-02 00:00:00'),
                    ('vid_hist_on', '共通履歴のみ', 'CH', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
        // videos 台帳に別タイトルの vid_hist_on を置く（お気に入りにも入るが LIKE 非一致）
        Db::video_upsert_borrowed(
            &conn,
            "vid_dup_001",
            "共通タイトル 1",
            None,
            Some("CH"),
            Some("https://t/1"),
        )
        .unwrap();
        Db::video_upsert_borrowed(
            &conn,
            "vid_dup_002",
            "共通タイトル 2",
            None,
            Some("CH"),
            None,
        )
        .unwrap();
        Db::video_upsert_borrowed(&conn, "vid_hist_on", "別名動画", None, Some("別CH"), None)
            .unwrap();
        // favorites に別動画 f1..f4 をより新しい時刻で入れ、vid_dup_001/002 を limit 外へ押し出す
        conn.execute(
            "INSERT INTO favorites (video_id, added_at) VALUES
             ('vid_fav_001', '2026-02-05 00:00:00'),
             ('vid_fav_002', '2026-02-04 00:00:00'),
             ('vid_dup_001', '2026-02-01 00:00:00'),
             ('vid_dup_002', '2026-01-31 00:00:00'),
             ('vid_hist_on', '2026-01-30 00:00:00')",
            [],
        )
        .unwrap();
        Db::video_upsert_borrowed(
            &conn,
            "vid_fav_001",
            "共通お気に入り 1",
            None,
            Some("CH"),
            None,
        )
        .unwrap();
        Db::video_upsert_borrowed(
            &conn,
            "vid_fav_002",
            "共通お気に入り 2",
            None,
            Some("CH"),
            None,
        )
        .unwrap();
        // playlist 2 本で順序境界を確認: vid_pl_00a は (1,5) と (2,0)、vid_pl_00b は (1,2)
        // 先出順は vid_pl_00b -> vid_pl_00a になる必要がある。
        conn.execute(
            "INSERT INTO playlists (id, name, sort_order) VALUES (1, 'P1', 0), (2, 'P2', 1)",
            [],
        )
        .unwrap();
        Db::video_upsert_borrowed(&conn, "vid_pl_000a", "共通PL A", None, Some("CH"), None)
            .unwrap();
        Db::video_upsert_borrowed(&conn, "vid_pl_000b", "共通PL B", None, Some("CH"), None)
            .unwrap();
        conn.execute(
            "INSERT INTO playlist_items (playlist_id, video_id, position) VALUES
             (1, 'vid_pl_000b', 2),
             (1, 'vid_pl_000a', 5),
             (2, 'vid_pl_000a', 0),
             (2, 'vid_dup_001', 1),
             (2, 'vid_hist_on', 2)",
            [],
        )
        .unwrap();
        // watch_later にも vid_dup_001 を配置（limit 境界を跨ぐ重複）
        conn.execute(
            "INSERT INTO watch_later (video_id, added_at) VALUES
             ('vid_wl_0001', '2026-03-02 00:00:00'),
             ('vid_wl_0002', '2026-03-01 00:00:00'),
             ('vid_dup_001', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
        Db::video_upsert_borrowed(
            &conn,
            "vid_wl_0001",
            "共通後で見る 1",
            None,
            Some("CH"),
            None,
        )
        .unwrap();
        drop(conn);

        // limit = 0 は空
        assert!(db.library_search("共通", 0).unwrap().is_empty());

        // limit = 2: 履歴の上位 2 件 (vid_dup_001, vid_dup_002) のみだが、
        // 他ソースの limit 外重複でも sources が欠落しない
        let top2 = db.library_search("共通", 2).unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].video_id, "vid_dup_001");
        assert_eq!(
            top2[0].sources,
            vec![
                LibrarySource::History,
                LibrarySource::Favorites,
                LibrarySource::Playlists,
                LibrarySource::WatchLater,
            ]
        );
        assert_eq!(top2[0].thumbnail_url.as_deref(), Some("https://t/1"));
        assert_eq!(top2[1].video_id, "vid_dup_002");
        assert_eq!(
            top2[1].sources,
            vec![LibrarySource::History, LibrarySource::Favorites]
        );

        // limit = 3: 履歴のみ LIKE 一致の vid_hist_on は videos.title が非一致なので
        // Favorites / Playlists を誤付与しない
        let top3 = db.library_search("共通", 3).unwrap();
        assert_eq!(top3[2].video_id, "vid_hist_on");
        assert_eq!(top3[2].sources, vec![LibrarySource::History]);

        // limit = 7: playlist_items の先出順が (1,2)=vid_pl_000b -> (1,5)=vid_pl_000a
        let top7 = db.library_search("共通", 7).unwrap();
        let ids: Vec<&str> = top7.iter().map(|it| it.video_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "vid_dup_001",
                "vid_dup_002",
                "vid_hist_on",
                "vid_fav_001",
                "vid_fav_002",
                "vid_pl_000b",
                "vid_pl_000a",
            ]
        );
    }

    #[test]
    fn video_upsert_borrowed_matches_video_upsert_rules() {
        let db = Db::connect_in_memory().unwrap();
        let conn = db.lock().unwrap();
        let v = video(
            "vid_bor_001",
            "元タイトル",
            Some("UC1234567890123456789012"),
            Some("元CH"),
        );
        Db::video_upsert(&conn, &v).unwrap();
        Db::video_upsert_borrowed(&conn, "vid_bor_001", "", None, None, Some("https://t/new"))
            .unwrap();
        let (title, ch_id, ch_title, thumb): (String, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT title, channel_id, channel_title, thumbnail_url FROM videos WHERE video_id = 'vid_bor_001'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(title, "元タイトル");
        assert_eq!(ch_id, "UC1234567890123456789012");
        assert_eq!(ch_title.as_deref(), Some("元CH"));
        assert_eq!(thumb.as_deref(), Some("https://t/new"));
    }

    fn explain_plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let n = stmt.parameter_count();
        stmt.query_map(rusqlite::params_from_iter(vec!["x"; n]), |r| {
            Ok(format!(
                "{}|{}|{}|{}",
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect::<Vec<_>>()
        .join("\n")
    }

    #[test]
    fn library_search_step_b_uses_covering_indexes_without_scan() {
        let db = Db::connect_in_memory().unwrap();
        let conn = db.lock().unwrap();
        for &(source, sql) in &LIBRARY_SEARCH_STEP_B_SOURCES {
            let plan = explain_plan(&conn, sql);
            assert!(
                plan.contains("SEARCH i EXISTS USING COVERING INDEX")
                    && plan.contains("(video_id=?)"),
                "{source:?} の Step B 実行計画が video_id 索引検索になっていません:\n{plan}"
            );
            assert!(
                !plan.contains("SCAN i"),
                "{source:?} の Step B 実行計画に SCAN i が残っています:\n{plan}"
            );
            if source == LibrarySource::Playlists {
                assert!(
                    plan.contains("idx_playlist_items_video"),
                    "Playlists の Step B が idx_playlist_items_video を使っていません:\n{plan}"
                );
            }
        }
    }

    #[test]
    fn migrate_v29_adds_playlist_items_video_index() {
        let conn = Connection::open_in_memory().unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version < 29) {
            conn.execute_batch(m.sql).unwrap();
        }
        let pl_sql = LIBRARY_SEARCH_STEP_B_SOURCES
            .iter()
            .find(|&&(s, _)| s == LibrarySource::Playlists)
            .unwrap()
            .1;
        let before = explain_plan(&conn, pl_sql);
        assert!(
            before.contains("SCAN i EXISTS"),
            "v28 までは SCAN i EXISTS が発生する前提:\n{before}"
        );
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 29) {
            conn.execute_batch(m.sql).unwrap();
        }
        let after = explain_plan(&conn, pl_sql);
        assert!(
            after.contains(
                "SEARCH i EXISTS USING COVERING INDEX idx_playlist_items_video (video_id=?)"
            ),
            "v29 適用後に idx_playlist_items_video の索引検索になっていません:\n{after}"
        );
        assert!(!after.contains("SCAN i"), "{after}");
    }

    /// PL-SVC-01: `playlist_items_page_for_service` が `idx_playlist_items_pos` を用いて
    /// 混在プレイリストを DB 側でサービス絞り込み・ページングし、未知サービスは fail-closed 空配列を返す（#703）。
    #[test]
    fn pl_svc_01_playlist_items_page_for_service_uses_index_and_paginates() {
        let db = Db::connect_in_memory().unwrap();
        {
            let conn = db.lock().unwrap();
            for (name, sql) in [
                ("no_cursor", PLAYLIST_ITEMS_PAGE_SERVICE_NO_CURSOR_SQL),
                ("cursor", PLAYLIST_ITEMS_PAGE_SERVICE_CURSOR_SQL),
            ] {
                let plan = explain_plan(&conn, sql);
                assert!(
                    plan.contains("idx_playlist_items_pos"),
                    "{name} が idx_playlist_items_pos を使っていません:\n{plan}"
                );
                assert!(
                    !plan.contains("SCAN i"),
                    "{name} の実行計画に SCAN i が残っています:\n{plan}"
                );
            }
        }
        let pl = db.playlist_create("混在PL").unwrap();
        let mk = |vid: &str, title: &str| crate::model::VideoRef {
            video_id: vid.to_string(),
            title: title.to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        };
        db.playlist_add_many(
            pl.id,
            &[
                mk("aaaaaaaaaa1", "YT1"),
                mk("bbbbbbbbbb2", "YT2"),
                mk("tw:vod:1001", "TW1"),
                mk("cccccccccc3", "YT3"),
                mk("tw:live:foo", "TW2"),
            ],
        )
        .unwrap();
        fn ids(rows: &[PlaylistEntry]) -> Vec<&str> {
            rows.iter().map(|r| r.video_id.as_str()).collect()
        }

        // 先頭ページから Twitch 行だけを取得
        let tw1 = db
            .playlist_items_page_for_service(pl.id, None, Some(1), Some(" Twitch "))
            .unwrap();
        assert_eq!(ids(&tw1), vec!["tw:vod:1001"]);
        assert_eq!(tw1[0].position, 2);
        let tw2 = db
            .playlist_items_page_for_service(pl.id, Some(tw1[0].position), Some(1), Some("twitch"))
            .unwrap();
        assert_eq!(ids(&tw2), vec!["tw:live:foo"]);
        assert_eq!(tw2[0].position, 4);
        let tw3 = db
            .playlist_items_page_for_service(pl.id, Some(tw2[0].position), Some(1), Some("twitch"))
            .unwrap();
        assert!(tw3.is_empty());

        // YouTube のみ
        let yt = db
            .playlist_items_page_for_service(pl.id, None, Some(10), Some("youtube"))
            .unwrap();
        assert_eq!(ids(&yt), vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"]);

        // 未知サービスは fail-closed で空
        assert!(db
            .playlist_items_page_for_service(pl.id, None, Some(10), Some("vimeo"))
            .unwrap()
            .is_empty());
    }
}
