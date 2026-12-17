//! watch_history テーブルと、手動削除による保存抑止。

use super::*;
use crate::model::{
    HistoryChannelStat, HistoryCursor, HistoryDayStat, HistoryPage, HistoryStats, WatchHistory,
};

/// `watch_history` の保持上限（仕様決定 AV）。
/// 超過分は起動時剪定で最古から消す。一覧表示の limit とは別枠。
const HISTORY_RETENTION_MAX: i64 = 10_000;

/// `history_stats` のチャンネル別内訳の上限件数（暫定値）。
/// 購読外チャンネルを含めて全件返すと統計タブが読みづらいため上位に絞る。
const HISTORY_STATS_MAX_CHANNELS: i64 = 50;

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
        let position = if completed {
            0
        } else {
            position_sec.max(0.0) as i64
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
               duration_sec = COALESCE(excluded.duration_sec, watch_history.duration_sec),
               last_watched_at = excluded.last_watched_at,
               completed = excluded.completed",
            rusqlite::params![video_id, title, position, duration_sec, completed as i64,],
        )?;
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
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT video_id, title, channel_id, channel_title,
                        position_sec, duration_sec, last_watched_at, completed, rowid
                 FROM watch_history
                 WHERE (?1 IS NULL
                        OR last_watched_at < ?1
                        OR (last_watched_at = ?1 AND rowid < ?2))
                   AND (?3 IS NULL
                        OR title LIKE ?3 ESCAPE '\\'
                        OR channel_title LIKE ?3 ESCAPE '\\')
                 ORDER BY last_watched_at DESC, rowid DESC
                 LIMIT ?4",
            )?;
            // 続きの有無を確定するため 1 件多めに取り、はみ出た 1 件は捨てる。
            // next_cursor は返す側の末尾行を指す（フィード一覧の
            // 「末尾行の次から」の読み替えと同じ構造、FR-25・仕様決定 AR 系）
            let mut rows = stmt.query(rusqlite::params![
                cursor.map(|c| c.last_watched_at.as_str()),
                cursor.map(|c| c.rowid),
                pattern,
                limit.saturating_add(1),
            ])?;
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
        // 行ごとの視聴量見積もりを共通表現にして 3 つの集計で共有する
        macro_rules! sec_expr {
            () => {
                "CASE WHEN completed <> 0 THEN COALESCE(duration_sec, position_sec) \
                      ELSE position_sec END"
            };
        }
        const TOTAL_SQL: &str = concat!(
            "SELECT COALESCE(SUM(",
            sec_expr!(),
            "), 0), COUNT(*) FROM watch_history"
        );
        const BY_CHANNEL_SQL: &str = concat!(
            "SELECT NULLIF(channel_id, '') AS cid,
                    CASE WHEN NULLIF(channel_id, '') IS NULL THEN NULL
                         ELSE MAX(NULLIF(channel_title, '')) END,
                    SUM(",
            sec_expr!(),
            "), COUNT(*)
             FROM watch_history
             GROUP BY cid
             ORDER BY SUM(",
            sec_expr!(),
            ") DESC, cid
             LIMIT ?1"
        );
        const BY_DAY_SQL: &str = concat!(
            "SELECT date(last_watched_at), SUM(",
            sec_expr!(),
            "), COUNT(*)
             FROM watch_history
             GROUP BY date(last_watched_at)
             ORDER BY date(last_watched_at) DESC"
        );
        self.with_read_tx(|conn| {
            let (total_sec, entry_count) = {
                let mut stmt = conn.prepare_cached(TOTAL_SQL)?;
                stmt.query_row([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
            };
            let mut by_channel = Vec::new();
            {
                let mut stmt = conn.prepare_cached(BY_CHANNEL_SQL)?;
                let mut rows = stmt.query([HISTORY_STATS_MAX_CHANNELS])?;
                while let Some(row) = rows.next()? {
                    by_channel.push(HistoryChannelStat {
                        channel_id: row.get(0)?,
                        channel_title: row.get(1)?,
                        total_sec: row.get(2)?,
                        entry_count: row.get(3)?,
                    });
                }
            }
            let mut by_day = Vec::new();
            {
                let mut stmt = conn.prepare_cached(BY_DAY_SQL)?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    by_day.push(HistoryDayStat {
                        day: row.get(0)?,
                        total_sec: row.get(1)?,
                        entry_count: row.get(2)?,
                    });
                }
            }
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
