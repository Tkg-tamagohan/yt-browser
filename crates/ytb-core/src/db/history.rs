//! watch_history テーブルと、手動削除による保存抑止。

use super::*;
use crate::model::{
    HistoryChannelStat, HistoryCursor, HistoryDayStat, HistoryPage, HistoryStats, WatchHistory,
};
use std::collections::{BTreeMap, HashMap};

/// `watch_history` の保持上限（仕様決定 AV）。
/// 超過分は起動時剪定で最古から消す。一覧表示の limit とは別枠。
const HISTORY_RETENTION_MAX: i64 = 10_000;

/// `history_stats` のチャンネル別内訳の上限件数（暫定値）。
/// 購読外チャンネルを含めて全件返すと統計タブが読みづらいため上位に絞る。
const HISTORY_STATS_MAX_CHANNELS: i64 = 50;

/// `history_list` の静的 SQL 4 分岐（CORE-NEW-04）。
/// `?1 IS NULL OR ...` 分岐を除去して row-value 比較 `(last_watched_at, rowid) < (?1, ?2)`
/// を使い、v29 の昇順索引 `idx_history_recent` の逆方向走査で TEMP B-TREE を解消する。
const HISTORY_LIST_SQL_NO_CURSOR_NO_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?1";
const HISTORY_LIST_SQL_CURSOR_NO_QUERY: &str = "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?3";
const HISTORY_LIST_SQL_NO_CURSOR_QUERY: &str = "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE title LIKE ?1 ESCAPE '\\'
        OR channel_title LIKE ?1 ESCAPE '\\'
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?2";
const HISTORY_LIST_SQL_CURSOR_QUERY: &str = "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
       AND (title LIKE ?3 ESCAPE '\\'
            OR channel_title LIKE ?3 ESCAPE '\\')
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?4";

// #703 案 B: DB クエリ側サービス絞り込み用の静的 SQL。
// `yt_*` は `idx_history_recent` 逆方向走査を維持し `USE TEMP B-TREE` を発生させない。
// `tw_*` は主キー接頭辞レンジ検索（`sqlite_autoindex_watch_history_1`）と
// `USE TEMP B-TREE FOR ORDER BY`（または `idx_history_recent`）となり、索引なし全表走査を回避する。
const HISTORY_LIST_SQL_YT_NO_CURSOR_NO_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE video_id NOT GLOB 'tw:*'
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?1";
const HISTORY_LIST_SQL_YT_CURSOR_NO_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
       AND video_id NOT GLOB 'tw:*'
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?3";
const HISTORY_LIST_SQL_YT_NO_CURSOR_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE video_id NOT GLOB 'tw:*'
       AND (title LIKE ?1 ESCAPE '\\'
            OR channel_title LIKE ?1 ESCAPE '\\')
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?2";
const HISTORY_LIST_SQL_YT_CURSOR_QUERY: &str = "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
       AND video_id NOT GLOB 'tw:*'
       AND (title LIKE ?3 ESCAPE '\\'
            OR channel_title LIKE ?3 ESCAPE '\\')
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?4";

const HISTORY_LIST_SQL_TW_NO_CURSOR_NO_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE video_id GLOB 'tw:*'
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?1";
const HISTORY_LIST_SQL_TW_CURSOR_NO_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
       AND video_id GLOB 'tw:*'
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?3";
const HISTORY_LIST_SQL_TW_NO_CURSOR_QUERY: &str =
    "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE video_id GLOB 'tw:*'
       AND (title LIKE ?1 ESCAPE '\\'
            OR channel_title LIKE ?1 ESCAPE '\\')
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?2";
const HISTORY_LIST_SQL_TW_CURSOR_QUERY: &str = "SELECT video_id, title, channel_id, channel_title,
            position_sec, duration_sec, last_watched_at, completed, rowid
     FROM watch_history
     WHERE (last_watched_at, rowid) < (?1, ?2)
       AND video_id GLOB 'tw:*'
       AND (title LIKE ?3 ESCAPE '\\'
            OR channel_title LIKE ?3 ESCAPE '\\')
     ORDER BY last_watched_at DESC, rowid DESC
     LIMIT ?4";

impl Db {
    /// 再生開始時に履歴行を確保する。既存行は位置や完了状態を壊さない。
    /// 明示的な再生開始なので、手動削除による保存抑止をここで解除する。
    /// 抑止の解除と挿入は conn ロック内で行い、`history_remove` や
    /// `history_update_progress` と同じ排他区間に載せて交錯を防ぐ。
    /// チャンネル情報は既存行の非空値を保持しつつ、`videos` → `live_waits` →
    /// `queue_items`（`channel_title` のみ）の順で補完する（仕様決定 DY）。
    pub fn history_upsert(&self, video_id: &str) -> Result<(), DbError> {
        let conn = self.lock()?;
        crate::util::lock(&self.history_suppressed).remove(video_id);
        conn.execute(
            "INSERT INTO watch_history (video_id, title, channel_id, channel_title)
             VALUES (
               ?1,
               '',
               COALESCE(
                 (SELECT NULLIF(channel_id, '') FROM videos WHERE video_id = ?1),
                 (SELECT NULLIF(channel_id, '') FROM live_waits WHERE video_id = ?1)
               ),
               COALESCE(
                 (SELECT NULLIF(channel_title, '') FROM videos WHERE video_id = ?1),
                 (SELECT NULLIF(channel_title, '') FROM live_waits WHERE video_id = ?1),
                 (SELECT NULLIF(channel_title, '') FROM queue_items
                  WHERE video_id = ?1 AND channel_title IS NOT NULL AND channel_title <> ''
                  ORDER BY position LIMIT 1)
               )
             )
             ON CONFLICT (video_id) DO UPDATE SET
               channel_id = COALESCE(NULLIF(watch_history.channel_id, ''), excluded.channel_id),
               channel_title = COALESCE(NULLIF(watch_history.channel_title, ''), excluded.channel_title)",
            [video_id],
        )?;
        Ok(())
    }

    /// 再生中・終了時の進捗保存。タイトルは空文字なら既存値を維持する
    /// （media-title 未確定の早い保存で取れたタイトルを消さないため）。
    /// `completed` が true のときは位置を 0 に戻す（次回は先頭から再生）。
    /// チャンネル情報は既存行の非空値を保持しつつ、`videos` → `live_waits` →
    /// `queue_items`（`channel_title` のみ）の順で補完する（仕様決定 DY）。
    pub fn history_update_progress(
        &self,
        video_id: &str,
        title: &str,
        position_sec: f64,
        duration_sec: Option<i64>,
        completed: bool,
    ) -> Result<(), DbError> {
        let title = crate::model::sanitize_media_title_for_video(video_id, title);
        let is_live_id = crate::model::MediaId::parse(video_id).is_some_and(|id| id.is_live_id());
        let (position, duration_sec, completed) = if is_live_id {
            (0, None, false)
        } else if completed {
            (0, duration_sec, true)
        } else {
            (position_sec.max(0.0) as i64, duration_sec, false)
        };
        // 抑止確認と書き込みは conn ロックの同一排他区間に置く。
        // ここで先に確認してからロックを取ると、間に割り込んだ削除が
        // 抑止登録を済ませてもこの保存が削除済み行を再作成してしまう
        let conn = self.lock()?;
        if crate::util::lock(&self.history_suppressed).contains(video_id) {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO watch_history
               (video_id, title, channel_id, channel_title,
                position_sec, duration_sec, last_watched_at, completed)
             VALUES (
               ?1,
               ?2,
               COALESCE(
                 (SELECT NULLIF(channel_id, '') FROM videos WHERE video_id = ?1),
                 (SELECT NULLIF(channel_id, '') FROM live_waits WHERE video_id = ?1)
               ),
               COALESCE(
                 (SELECT NULLIF(channel_title, '') FROM videos WHERE video_id = ?1),
                 (SELECT NULLIF(channel_title, '') FROM live_waits WHERE video_id = ?1),
                 (SELECT NULLIF(channel_title, '') FROM queue_items
                  WHERE video_id = ?1 AND channel_title IS NOT NULL AND channel_title <> ''
                  ORDER BY position LIMIT 1)
               ),
               ?3,
               ?4,
               datetime('now'),
               ?5
             )
             ON CONFLICT (video_id) DO UPDATE SET
               title = CASE WHEN excluded.title <> '' THEN excluded.title
                            ELSE watch_history.title END,
               channel_id = COALESCE(NULLIF(watch_history.channel_id, ''), excluded.channel_id),
               channel_title = COALESCE(NULLIF(watch_history.channel_title, ''), excluded.channel_title),
               position_sec = excluded.position_sec,
               duration_sec = CASE WHEN ?6 THEN NULL
                                   ELSE COALESCE(excluded.duration_sec, watch_history.duration_sec) END,
               last_watched_at = excluded.last_watched_at,
               completed = excluded.completed",
            rusqlite::params![
                video_id,
                title,
                position,
                duration_sec,
                completed as i64,
                is_live_id as i64,
            ],
        )?;
        // 未視聴で先行登録された videos 行（title が空または video_id 自体）がある場合、
        // 再生で得た実タイトルを同一排他区間で補完する（既にある実タイトルは上書きしない）。
        if !title.is_empty() && title != video_id {
            conn.execute(
                "UPDATE videos SET title = ?2
                 WHERE video_id = ?1 AND (title = '' OR title = ?1)",
                rusqlite::params![video_id, title],
            )?;
        }
        Ok(())
    }

    /// 外部メタ（InnerTube / yt-dlp）で解決したチャンネル情報を視聴履歴へ書き戻す
    /// 順序非依存 UPSERT（仕様決定 DY）。
    /// `history_upsert` / `history_update_progress` より先に到達しても後に到達しても、
    /// 既存の非空 `title` / `channel_id` / `channel_title` や進捗・完了状態は壊さず、
    /// 欠損列だけを埋める。手動削除による保存抑止中の動画は復活させない。
    pub fn history_set_channel(
        &self,
        video_id: &str,
        channel_id: Option<&str>,
        channel_title: Option<&str>,
        fallback_title: Option<&str>,
    ) -> Result<(), DbError> {
        let channel_id = channel_id.map(str::trim).filter(|s| !s.is_empty());
        let channel_title = channel_title.map(str::trim).filter(|s| !s.is_empty());
        let fallback_title = fallback_title.map(str::trim).filter(|s| !s.is_empty());
        if channel_id.is_none() && channel_title.is_none() {
            return Ok(());
        }
        let conn = self.lock()?;
        if crate::util::lock(&self.history_suppressed).contains(video_id) {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO watch_history (video_id, title, channel_id, channel_title)
             VALUES (?1, COALESCE(?4, ''), ?2, ?3)
             ON CONFLICT (video_id) DO UPDATE SET
               title = CASE WHEN watch_history.title <> '' THEN watch_history.title
                            ELSE COALESCE(NULLIF(excluded.title, ''), watch_history.title) END,
               channel_id = COALESCE(NULLIF(watch_history.channel_id, ''), excluded.channel_id),
               channel_title = COALESCE(NULLIF(watch_history.channel_title, ''), excluded.channel_title)",
            rusqlite::params![video_id, channel_id, channel_title, fallback_title],
        )?;
        Ok(())
    }

    /// 指定動画が手動削除による履歴保存抑止中か返す。
    pub fn is_history_suppressed(&self, video_id: &str) -> bool {
        crate::util::lock(&self.history_suppressed).contains(video_id)
    }

    /// 動画 1 件分の履歴。レジューム可否の判定に使う。
    pub fn history_get(&self, video_id: &str) -> Result<Option<WatchHistory>, DbError> {
        self.with_read_conn(|conn| Self::history_get_conn(conn, video_id))
    }

    /// `history_get` の接続共有版。`history_remove` の「取得→削除」を
    /// 同一排他区間で行うための内部実装。
    fn history_get_conn(
        conn: &Connection,
        video_id: &str,
    ) -> Result<Option<WatchHistory>, DbError> {
        let mut stmt = conn.prepare_cached(
            "SELECT video_id, title, channel_id, channel_title,
                    position_sec, duration_sec, last_watched_at, completed
             FROM watch_history WHERE video_id = ?1",
        )?;
        let mut rows = stmt.query([video_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(WatchHistory {
                video_id: row.get(0)?,
                title: row.get(1)?,
                channel_id: row.get(2)?,
                channel_title: row.get(3)?,
                position_sec: row.get(4)?,
                duration_sec: row.get(5)?,
                last_watched_at: row.get(6)?,
                completed: row.get::<_, i64>(7)? != 0,
            })),
            None => Ok(None),
        }
    }

    /// 視聴履歴の一覧（FR-7）。新しく見た順（`last_watched_at` 降順、
    /// 同時刻は rowid 降順）で、`cursor` の次から `limit` 件まで返す
    /// （FR-52・仕様決定 CC のカーソルページング）。
    /// `query` があればタイトル・チャンネル名の部分一致で絞る
    /// （FR-61・仕様決定 CL。空・空白のみは絞り込みなし）。
    /// 続きがあるとき `next_cursor` に表示済み末尾行のカーソルを返す。
    pub fn history_list(
        &self,
        cursor: Option<&HistoryCursor>,
        query: Option<&str>,
        limit: u32,
    ) -> Result<HistoryPage, DbError> {
        self.history_list_for_service(cursor, query, None, limit)
    }

    /// サービス絞り込み付きの視聴履歴一覧（#703 案 B）。
    /// `service` は `None`（全サービス）/ `"youtube"` / `"twitch"`（大文字小文字・前後空白無視）。
    /// 未知の非空サービス文字列は fail-closed で空ページを返す。
    pub fn history_list_for_service(
        &self,
        cursor: Option<&HistoryCursor>,
        query: Option<&str>,
        service: Option<&str>,
        limit: u32,
    ) -> Result<HistoryPage, DbError> {
        let svc = match feed::normalized_service_filter(service) {
            None => None,
            Some(Ok(s)) => Some(s),
            Some(Err(())) => {
                return Ok(HistoryPage {
                    items: Vec::new(),
                    next_cursor: None,
                });
            }
        };
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        // 続きの有無を確定するため 1 件多めに取り、はみ出た 1 件は捨てる。
        // next_cursor は返す側の末尾行を指す（フィード一覧の
        // 「末尾行の次から」の読み替えと同じ構造、FR-25・仕様決定 AR 系）
        let fetch_limit = limit.saturating_add(1);
        let (sql_no_c_no_q, sql_c_no_q, sql_no_c_q, sql_c_q) = match svc {
            None => (
                HISTORY_LIST_SQL_NO_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_NO_CURSOR_QUERY,
                HISTORY_LIST_SQL_CURSOR_QUERY,
            ),
            Some("youtube") => (
                HISTORY_LIST_SQL_YT_NO_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_YT_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_YT_NO_CURSOR_QUERY,
                HISTORY_LIST_SQL_YT_CURSOR_QUERY,
            ),
            Some(_) => (
                HISTORY_LIST_SQL_TW_NO_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_TW_CURSOR_NO_QUERY,
                HISTORY_LIST_SQL_TW_NO_CURSOR_QUERY,
                HISTORY_LIST_SQL_TW_CURSOR_QUERY,
            ),
        };
        self.with_read_conn(|conn| {
            let mut stmt;
            let mut rows = match (cursor, pattern.as_deref()) {
                (None, None) => {
                    stmt = conn.prepare_cached(sql_no_c_no_q)?;
                    stmt.query(rusqlite::params![fetch_limit])?
                }
                (Some(c), None) => {
                    stmt = conn.prepare_cached(sql_c_no_q)?;
                    stmt.query(rusqlite::params![
                        c.last_watched_at.as_str(),
                        c.rowid,
                        fetch_limit
                    ])?
                }
                (None, Some(pat)) => {
                    stmt = conn.prepare_cached(sql_no_c_q)?;
                    stmt.query(rusqlite::params![pat, fetch_limit])?
                }
                (Some(c), Some(pat)) => {
                    stmt = conn.prepare_cached(sql_c_q)?;
                    stmt.query(rusqlite::params![
                        c.last_watched_at.as_str(),
                        c.rowid,
                        pat,
                        fetch_limit
                    ])?
                }
            };
            let mut items = Vec::new();
            let mut last_rowid = 0i64;
            let mut has_more = false;
            while let Some(row) = rows.next()? {
                if items.len() as u32 == limit {
                    has_more = true;
                    break;
                }
                last_rowid = row.get(8)?;
                items.push(WatchHistory {
                    video_id: row.get(0)?,
                    title: row.get(1)?,
                    channel_id: row.get(2)?,
                    channel_title: row.get(3)?,
                    position_sec: row.get(4)?,
                    duration_sec: row.get(5)?,
                    last_watched_at: row.get(6)?,
                    completed: row.get::<_, i64>(7)? != 0,
                });
            }
            let next_cursor = match (has_more, items.last()) {
                (true, Some(it)) => Some(HistoryCursor {
                    last_watched_at: it.last_watched_at.clone(),
                    rowid: last_rowid,
                }),
                _ => None,
            };
            Ok(HistoryPage { items, next_cursor })
        })
    }

    /// 視聴統計（FR-65、仕様決定 CP）。`watch_history` を集計して
    /// 累計視聴時間・チャンネル別内訳・日別内訳を返す。
    ///
    /// 集計の暫定解釈（設計書 §3.1 の `history_stats` 項）:
    /// - 1 行の視聴量は「completed=1 なら `COALESCE(duration_sec,
    ///   position_sec)`、それ以外は `position_sec`」。完了行は位置が
    ///   0 へ戻るため動画長で見積もり、再視聴の上乗せはしない。
    /// - チャンネル別は `channel_id` 単位（未設定は NULL 側にまとめる）。
    ///   `channel_id` が無い行は `channel_title` を併記してまとめる。
    /// - 日別は `last_watched_at` の `date()`。履歴の日時は
    ///   `datetime('now')`（UTC）で保存されるため UTC 基準の暦日とする。
    pub fn history_stats(&self) -> Result<HistoryStats, DbError> {
        const STATS_SQL: &str = "SELECT NULLIF(channel_id, ''),
                    NULLIF(channel_title, ''),
                    date(last_watched_at),
                    CASE WHEN completed <> 0 THEN COALESCE(duration_sec, position_sec)
                         ELSE position_sec END
             FROM watch_history";
        self.with_read_tx(|conn| {
            let mut stmt = conn.prepare_cached(STATS_SQL)?;
            let mut rows = stmt.query([])?;
            let mut total_sec: i64 = 0;
            let mut entry_count: i64 = 0;
            let mut null_channel: Option<(i64, i64)> = None;
            let mut by_channel_map: HashMap<String, (Option<String>, i64, i64)> = HashMap::new();
            let mut by_day_map: BTreeMap<String, (i64, i64)> = BTreeMap::new();

            while let Some(row) = rows.next()? {
                let cid = row.get_ref(0)?.as_str_or_null().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let ctitle = row.get_ref(1)?.as_str_or_null().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let day = row.get_ref(2)?.as_str().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let sec: i64 = row.get(3)?;

                total_sec += sec;
                entry_count += 1;

                if let Some(cid_str) = cid {
                    if let Some((title_opt, c_sec, c_cnt)) = by_channel_map.get_mut(cid_str) {
                        *c_sec += sec;
                        *c_cnt += 1;
                        if let Some(t) = ctitle {
                            match title_opt {
                                Some(cur) if t > cur.as_str() => {
                                    cur.clear();
                                    cur.push_str(t);
                                }
                                None => *title_opt = Some(t.to_string()),
                                _ => {}
                            }
                        }
                    } else {
                        by_channel_map
                            .insert(cid_str.to_string(), (ctitle.map(str::to_string), sec, 1));
                    }
                } else {
                    // channel_id が空/NULL の行は 1 グループへ合算し channel_title は常に None
                    let (n_sec, n_cnt) = null_channel.get_or_insert((0, 0));
                    *n_sec += sec;
                    *n_cnt += 1;
                }

                if let Some((d_sec, d_cnt)) = by_day_map.get_mut(day) {
                    *d_sec += sec;
                    *d_cnt += 1;
                } else {
                    by_day_map.insert(day.to_string(), (sec, 1));
                }
            }

            let mut by_channel: Vec<HistoryChannelStat> = by_channel_map
                .into_iter()
                .map(|(cid, (title, c_sec, c_cnt))| HistoryChannelStat {
                    channel_id: Some(cid),
                    channel_title: title,
                    total_sec: c_sec,
                    entry_count: c_cnt,
                })
                .collect();
            if let Some((n_sec, n_cnt)) = null_channel {
                by_channel.push(HistoryChannelStat {
                    channel_id: None,
                    channel_title: None,
                    total_sec: n_sec,
                    entry_count: n_cnt,
                });
            }
            // SQLite ORDER BY SUM DESC, cid ASC（NULL 先頭）と完全一致させる
            by_channel.sort_by(|a, b| {
                b.total_sec
                    .cmp(&a.total_sec)
                    .then_with(|| a.channel_id.cmp(&b.channel_id))
            });
            by_channel.truncate(HISTORY_STATS_MAX_CHANNELS as usize);

            let by_day = by_day_map
                .into_iter()
                .rev()
                .map(|(day, (d_sec, d_cnt))| HistoryDayStat {
                    day,
                    total_sec: d_sec,
                    entry_count: d_cnt,
                })
                .collect();

            Ok(HistoryStats {
                total_sec,
                entry_count,
                by_channel,
                by_day,
            })
        })
    }

    /// 視聴履歴の個別削除（手動削除のみ、仕様決定 I）。
    /// 再生中の同じ動画に対する以後の `history_update_progress` を抑止する
    /// （再生中の削除で直後に履歴が復活しないようにする）。
    /// 抑止はセッション内のみ有効で、明示的な再生開始で解除される。
    /// 削除と抑止登録は conn ロックの同一排他区間で行う
    /// （保存側の「確認→書き込み」と直列化される順序を一致させるため）。
    /// 戻り値は削除した行のスナップショット（FR-54、仕様決定 CE の
    /// 「元に戻す」復元用）。対象行が無ければ None。
    pub fn history_remove(&self, video_id: &str) -> Result<Option<WatchHistory>, DbError> {
        let conn = self.lock()?;
        let removed = Self::history_get_conn(&conn, video_id)?;
        conn.execute("DELETE FROM watch_history WHERE video_id = ?1", [video_id])?;
        crate::util::lock(&self.history_suppressed).insert(video_id.to_string());
        Ok(removed)
    }

    /// `history_remove` で取得したスナップショットの復元（FR-54、仕様決定 CE）。
    /// 全列を削除前の値で書き戻し、手動削除の保存抑止も解除する
    /// （削除が無かった状態へ戻す）。既存行がある場合はスナップショットで
    /// 置き換える（暫定: 復元は削除直前の状態を正とする）。
    pub fn history_restore(&self, entry: &WatchHistory) -> Result<(), DbError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR REPLACE INTO watch_history
               (video_id, title, channel_id, channel_title,
                position_sec, duration_sec, last_watched_at, completed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                entry.video_id,
                entry.title,
                entry.channel_id,
                entry.channel_title,
                entry.position_sec,
                entry.duration_sec,
                entry.last_watched_at,
                entry.completed as i64,
            ],
        )?;
        crate::util::lock(&self.history_suppressed).remove(&entry.video_id);
        Ok(())
    }

    /// 起動時の履歴剪定（仕様決定 AV）。直近 `HISTORY_RETENTION_MAX` 件を残し、
    /// 超過分を最古から削除する。保持対象は `history_list` と同じ順序
    /// （last_watched_at DESC、同時刻は rowid DESC）の上位とする。
    /// 手動削除の保存抑止（history_suppressed）とは独立に動く。
    pub fn history_prune(&self) -> Result<(), DbError> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM watch_history
             WHERE rowid NOT IN (
               SELECT rowid FROM watch_history
               ORDER BY last_watched_at DESC, rowid DESC LIMIT ?1)",
            [HISTORY_RETENTION_MAX],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explain(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let n = stmt.parameter_count();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(vec!["x"; n]), |r| {
                Ok(format!(
                    "{}|{}|{}|{}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?
                ))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn history_list_static_sql_avoids_temp_btree() {
        let db = Db::connect_in_memory().unwrap();
        let conn = db.lock().unwrap();
        for (name, sql) in [
            (
                "all_no_cursor_no_query",
                HISTORY_LIST_SQL_NO_CURSOR_NO_QUERY,
            ),
            ("all_cursor_no_query", HISTORY_LIST_SQL_CURSOR_NO_QUERY),
            ("all_no_cursor_query", HISTORY_LIST_SQL_NO_CURSOR_QUERY),
            ("all_cursor_query", HISTORY_LIST_SQL_CURSOR_QUERY),
            (
                "yt_no_cursor_no_query",
                HISTORY_LIST_SQL_YT_NO_CURSOR_NO_QUERY,
            ),
            ("yt_cursor_no_query", HISTORY_LIST_SQL_YT_CURSOR_NO_QUERY),
            ("yt_no_cursor_query", HISTORY_LIST_SQL_YT_NO_CURSOR_QUERY),
            ("yt_cursor_query", HISTORY_LIST_SQL_YT_CURSOR_QUERY),
            (
                "tw_no_cursor_no_query",
                HISTORY_LIST_SQL_TW_NO_CURSOR_NO_QUERY,
            ),
            ("tw_cursor_no_query", HISTORY_LIST_SQL_TW_CURSOR_NO_QUERY),
            ("tw_no_cursor_query", HISTORY_LIST_SQL_TW_NO_CURSOR_QUERY),
            ("tw_cursor_query", HISTORY_LIST_SQL_TW_CURSOR_QUERY),
        ] {
            let plan = explain(&conn, sql);
            assert!(
                !plan.lines().any(|l| l.ends_with("|SCAN watch_history")),
                "{name} が索引なしの全表走査になっています:\n{plan}"
            );
            if name.starts_with("tw_") {
                // Twitch は主キー接頭辞レンジ（tw:*）の索引シークで 0 件時 O(log N) になるため、
                // idx_history_recent（TEMP B-TREE なし）または主キー範囲検索のいずれかを許容する。
                let uses_recent_no_temp =
                    plan.contains("idx_history_recent") && !plan.contains("USE TEMP B-TREE");
                let uses_pk_prefix = plan.contains("sqlite_autoindex_watch_history_1")
                    && plan.contains("video_id>?")
                    && plan.contains("video_id<?");
                assert!(
                    uses_recent_no_temp || uses_pk_prefix,
                    "{name} の実行計画が想定外です:\n{plan}"
                );
            } else {
                assert!(
                    !plan.contains("USE TEMP B-TREE"),
                    "{name} の実行計画に USE TEMP B-TREE が残っています:\n{plan}"
                );
                assert!(
                    plan.contains("idx_history_recent"),
                    "{name} が idx_history_recent を使っていません:\n{plan}"
                );
            }
        }
    }

    /// HIST-SVC-01: `history_list_for_service` の DB 側絞り込み・カーソル境界・検索併用・不正値 fail-closed（#703）。
    #[test]
    fn hist_svc_01_history_list_for_service_filters_and_paginates() {
        let db = Db::connect_in_memory().unwrap();
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "INSERT INTO watch_history (video_id, title, channel_title, last_watched_at) VALUES
                 ('yt_00000001', 'Alpha YT1', 'CH', '2026-01-01 00:00:00'),
                 ('yt_00000002', 'Alpha YT2', 'CH', '2026-01-01 00:00:00'),
                 ('tw:vod:1001', 'Alpha TW1', 'CH', '2026-01-01 00:00:00'),
                 ('yt_00000003', 'Beta YT3',  'CH', '2026-01-02 00:00:00'),
                 ('tw:live:foo', 'Alpha TW2', 'CH', '2026-01-03 00:00:00'),
                 ('yt_00000004', 'Alpha YT4', 'CH', '2026-01-04 00:00:00')",
                [],
            )
            .unwrap();
        }
        // Twitch のみ: 前後空白・大文字小文字を正規化し、同時刻 rowid 境界を欠落・重複なく辿る
        let tw1 = db
            .history_list_for_service(None, None, Some(" Twitch "), 1)
            .unwrap();
        assert_eq!(
            tw1.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tw:live:foo"]
        );
        let tw2 = db
            .history_list_for_service(tw1.next_cursor.as_ref(), None, Some("twitch"), 1)
            .unwrap();
        assert_eq!(
            tw2.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tw:vod:1001"]
        );
        assert!(tw2.next_cursor.is_none());

        // YouTube + query 併用: 先頭ページから Twitch 行を飛ばして返す
        let yt1 = db
            .history_list_for_service(None, Some("Alpha"), Some("youtube"), 2)
            .unwrap();
        assert_eq!(
            yt1.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["yt_00000004", "yt_00000002"]
        );
        let yt2 = db
            .history_list_for_service(yt1.next_cursor.as_ref(), Some("Alpha"), Some("youtube"), 2)
            .unwrap();
        assert_eq!(
            yt2.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["yt_00000001"]
        );
        assert!(yt2.next_cursor.is_none());

        // 未知サービスは fail-closed で空ページ、limit=0 も空ページ
        let unknown = db
            .history_list_for_service(None, None, Some("vimeo"), 10)
            .unwrap();
        assert!(unknown.items.is_empty());
        assert!(unknown.next_cursor.is_none());
        let zero = db
            .history_list_for_service(None, None, Some("twitch"), 0)
            .unwrap();
        assert!(zero.items.is_empty());
        assert!(zero.next_cursor.is_none());
    }

    #[test]
    fn history_list_static_sql_row_value_cursor_and_limit_zero() {
        let db = Db::connect_in_memory().unwrap();
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "INSERT INTO watch_history (video_id, title, channel_title, last_watched_at) VALUES
                 ('hv_00000001', 'Alpha 1', 'CH', '2026-01-01 00:00:00'),
                 ('hv_00000002', 'Alpha 2', 'CH', '2026-01-01 00:00:00'),
                 ('hv_00000003', 'Beta 3',  'CH', '2026-01-01 00:00:00'),
                 ('hv_00000004', 'Alpha 4', 'CH', '2026-01-02 00:00:00')",
                [],
            )
            .unwrap();
        }
        // limit = 0 は空・next_cursor = None
        let empty = db.history_list(None, None, 0).unwrap();
        assert!(empty.items.is_empty());
        assert!(empty.next_cursor.is_none());

        // 同時刻 rowid 降順をカーソル境界で欠落・重複なく辿る
        let p1 = db.history_list(None, Some("Alpha"), 1).unwrap();
        assert_eq!(
            p1.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["hv_00000004"]
        );
        let p2 = db
            .history_list(p1.next_cursor.as_ref(), Some("Alpha"), 1)
            .unwrap();
        assert_eq!(
            p2.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["hv_00000002"]
        );
        let p3 = db
            .history_list(p2.next_cursor.as_ref(), Some("Alpha"), 1)
            .unwrap();
        assert_eq!(
            p3.items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["hv_00000001"]
        );
        assert!(p3.next_cursor.is_none());
    }

    #[test]
    fn migrate_v29_replaces_desc_index_with_asc_index() {
        let conn = Connection::open_in_memory().unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version < 29) {
            conn.execute_batch(m.sql).unwrap();
        }
        let before = explain(&conn, HISTORY_LIST_SQL_NO_CURSOR_NO_QUERY);
        assert!(
            before.contains("USE TEMP B-TREE"),
            "v28 までは TEMP B-TREE が出る前提:\n{before}"
        );
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 29) {
            conn.execute_batch(m.sql).unwrap();
        }
        let after = explain(&conn, HISTORY_LIST_SQL_NO_CURSOR_NO_QUERY);
        assert!(
            !after.contains("USE TEMP B-TREE"),
            "v29 適用後に USE TEMP B-TREE が残っています:\n{after}"
        );
        assert!(after.contains("idx_history_recent"), "{after}");
    }
}
