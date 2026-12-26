//! videos テーブルのメタ遅延解決・放送状態再確認に関する DB 操作（FR-53・FR-56・FR-57・FR-85・FR-96）。

use super::*;

/// メタの遅延解決の対象行（FR-53・FR-56・FR-57・FR-85、仕様決定 CD・CG・CH・DJ）。
/// `meta_resolve_targets` が返す。needs_* は「その時点で DB が欠いている情報」で、
/// 解決側は必要な部分だけを埋めればよい（複数立つ行では 1 回の
/// InnerTube 応答で同時に埋まる）。
#[derive(Debug, Clone)]
pub struct MetaResolveTarget {
    pub video_id: String,
    /// 現在の kind（暫定値・推定値を含む）。'short' は確定済みとして
    /// 選出対象外なので実質 'video' / 'live' / 'upcoming' / 'premiere'。
    pub kind: String,
    /// published_at が NULL（InnerTube メタ応答の publishDate を書き込む余地あり）。
    pub needs_published: bool,
    /// kind_state が 0（未確定）または 2（失敗）（kind 判定を試す対象）。
    pub needs_kind: bool,
    /// description が NULL（InnerTube メタ応答の shortDescription を
    /// 書き込む余地あり。空文字は解決済み・説明なしで対象外）。
    pub needs_desc: bool,
}

/// `videos` テーブルへの遅延解決一括書き込み引数（FR-53・FR-56・FR-85・FR-96）。
#[derive(Debug)]
pub struct ResolveMetaParams<'a> {
    pub video_id: &'a str,
    pub needs_published: bool,
    pub published_at: Option<&'a str>,
    pub needs_desc: bool,
    pub description: &'a str,
    pub needs_kind: bool,
    pub resolved_kind: Option<&'a str>,
    pub broadcast_state: Option<&'a str>,
    pub broadcast_start_ms: Option<i64>,
    pub now_ms: i64,
}

/// 定期再確認対象のアクティブ放送行（FR-96、仕様決定 EB）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastRefreshTarget {
    pub video_id: String,
    pub broadcast_state: String,
    pub broadcast_start_ms: Option<i64>,
    pub broadcast_checked_at_ms: Option<i64>,
}

/// `videos_apply_broadcast_refresh_batch` の 1 行分の更新タプル型。
/// `(video_id, new_kind, broadcast_state, broadcast_start_ms)` を表す。
pub type BroadcastRefreshRow<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<i64>);

const MS_2_MIN: i64 = 120_000;
const MS_3_MIN: i64 = 180_000;
const MS_10_MIN: i64 = 600_000;
const MS_15_MIN: i64 = 900_000;
const MS_2_HOURS: i64 = 7_200_000;
const MS_12_HOURS: i64 = 12 * 3_600_000;
const MS_24_HOURS: i64 = 86_400_000;
const MS_6_HOURS: i64 = 6 * 3_600_000;
const MS_7_DAYS: i64 = 7 * 86_400_000;

impl Db {
    /// メタの遅延解決の対象選出（FR-53・FR-56・FR-57・FR-85、仕様決定 CD・CG・CH・DJ）。
    /// 対象は次の和集合で、新しい行から `limit` 件まで取る:
    ///   - kind 未確定（kind_state=0）または前回失敗（kind_state=2）の行
    ///   - published_at が NULL で InnerTube メタ応答を未試行（meta_checked=0）の行
    ///   - description が NULL の行（説明文を未解決。FR-85、仕様決定 DJ。
    ///     空文字は解決済み・説明なしなので対象外）
    ///
    /// 'short' は shorts 判定で確定済み（kind_state=1）なので kind では
    /// ここに出ないが、投稿日時・説明文が欠けていればその旗だけで選ばれる。
    pub fn meta_resolve_targets(&self, limit: usize) -> Result<Vec<MetaResolveTarget>, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT video_id, kind,
                        (published_at IS NULL) AS needs_published,
                        (kind_state <> 1)      AS needs_kind,
                        (description IS NULL)  AS needs_desc
                   FROM videos
                  WHERE video_id NOT GLOB 'tw:*'
                    AND (kind_state <> 1
                         OR (published_at IS NULL AND meta_checked = 0)
                         OR description IS NULL)
                  ORDER BY first_seen_at DESC, video_id
                  LIMIT ?1",
            )?;
            let mut rows = stmt.query([limit as i64])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(MetaResolveTarget {
                    video_id: row.get(0)?,
                    kind: row.get(1)?,
                    needs_published: row.get::<_, i64>(2)? != 0,
                    needs_kind: row.get::<_, i64>(3)? != 0,
                    needs_desc: row.get::<_, i64>(4)? != 0,
                });
            }
            Ok(out)
        })
    }

    /// 投稿日時の遅延書き戻し（FR-53、仕様決定 CD）。published_at が NULL の
    /// 行だけを埋め、既存値は上書きしない（RSS・ローカル由来の値を守る）。
    /// 実際に書き込めたら true（UI 更新イベントの要否判定用）。
    #[cfg(test)]
    pub fn videos_set_published_at(&self, video_id: &str, at: &str) -> Result<bool, DbError> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "UPDATE videos SET published_at = ?2
               WHERE video_id = ?1 AND published_at IS NULL",
            rusqlite::params![video_id, at],
        )? > 0)
    }

    #[cfg(test)]
    pub fn videos_set_description(&self, video_id: &str, desc: &str) -> Result<bool, DbError> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "UPDATE videos SET description = ?2
               WHERE video_id = ?1 AND description IS NULL",
            rusqlite::params![video_id, desc],
        )? > 0)
    }

    /// kind の遅延確定の書き戻し（FR-56、仕様決定 CG）。
    /// `resolved_kind` には 'video' 以外の確定値（'live' / 'upcoming' /
    /// 'premiere' / 'short'）だけを渡す。'short' の行は shorts 判定が立てた
    /// 事実として kind を維持し、判定済み印だけ立てる。
    /// kind の値が変わったとき true を返す（UI 更新イベントの要否判定用）。
    pub fn videos_resolve_kind(
        &self,
        video_id: &str,
        resolved_kind: &str,
    ) -> Result<bool, DbError> {
        debug_assert!(resolved_kind != "video");
        let conn = self.lock()?;
        // 値が違う行は確定値へ置き換えて判定済みにする
        let changed = conn.execute(
            "UPDATE videos SET kind = ?2, kind_state = 1
               WHERE video_id = ?1 AND kind <> 'short' AND kind <> ?2",
            rusqlite::params![video_id, resolved_kind],
        )? > 0;
        // 'short' または同値だった行も「この video_id の判定は済んだ」ものとする
        conn.execute(
            "UPDATE videos SET kind_state = 1
               WHERE video_id = ?1 AND (kind = 'short' OR kind = ?2)",
            rusqlite::params![video_id, resolved_kind],
        )?;
        Ok(changed)
    }

    /// kind 判定状態の明示的な遷移（FR-56・FR-57、仕様決定 CG・CH）。
    /// 「放送系でないと確定（1）」「今回の試行が失敗（2）」の書き込みに使う。
    /// 既に確定済み（kind_state=1）の行は書き換えない（別経路の確定結果を守る）。
    /// 実際に状態が変わったら true。
    pub fn videos_set_kind_state(&self, video_id: &str, state: i64) -> Result<bool, DbError> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "UPDATE videos SET kind_state = ?2
               WHERE video_id = ?1 AND kind_state <> 1",
            rusqlite::params![video_id, state],
        )? > 0)
    }

    /// 遅延解決（FR-53・FR-56・FR-85・FR-96）の結果を単一トランザクションで書き戻す。
    /// 単一 `SELECT` で現在行を読み取り、Rust 側でガード 1〜4（`short` 保護・`premiere` 保護・
    /// `broadcast_checked_at_ms <= now_ms` 単調時刻ガード・`changed` 判定）を評価してから
    /// 単一 `UPDATE` で書き戻す（CORE-OPT-05）。
    /// 一覧表示に影響する変化があった場合に `true` を返す。
    pub fn videos_resolve_meta_tx(&self, p: &ResolveMetaParams<'_>) -> Result<bool, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let changed = resolve_meta_one_tx(&tx, p)?;
        tx.commit()?;
        Ok(changed)
    }

    /// 複数の遅延解決結果を単一トランザクションで一括書き戻す（CORE-OPT-05）。
    /// 各要素は `videos_resolve_meta_tx` と同一の単一 `SELECT` → ガード評価 → 単一 `UPDATE` で処理し、
    /// 一覧表示に影響する変化があった行数を返す。
    pub fn videos_resolve_meta_batch(
        &self,
        items: &[ResolveMetaParams<'_>],
    ) -> Result<usize, DbError> {
        if items.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut changed = 0usize;
        for p in items {
            if resolve_meta_one_tx(&tx, p)? {
                changed += 1;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// shorts 判定結果（short 確定 / 非 short 確定 / 一時失敗）を単一トランザクションで一括適用する（CORE-OPT-05）。
    /// `kind` が `'short'` へ遷移した行数を返す。
    pub fn videos_apply_shorts_batch(
        &self,
        short_ids: &[String],
        not_short_ids: &[String],
        failed_ids: &[String],
    ) -> Result<usize, DbError> {
        if short_ids.is_empty() && not_short_ids.is_empty() && failed_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut changed = 0usize;

        if !short_ids.is_empty() {
            let mut sel =
                tx.prepare_cached("SELECT kind, kind_state FROM videos WHERE video_id = ?1")?;
            let mut upd = tx.prepare_cached(
                "UPDATE videos SET kind = 'short', kind_state = 1 WHERE video_id = ?1",
            )?;
            for id in short_ids {
                let cur: Option<(String, i64)> = {
                    let mut rows = sel.query([id.as_str()])?;
                    match rows.next()? {
                        Some(row) => Some((row.get(0)?, row.get(1)?)),
                        None => None,
                    }
                };
                if let Some((cur_kind, cur_kind_state)) = cur {
                    let kind_changed = cur_kind != "short";
                    if kind_changed || cur_kind_state != 1 {
                        upd.execute([id.as_str()])?;
                    }
                    if kind_changed {
                        changed += 1;
                    }
                }
            }
        }

        if !not_short_ids.is_empty() {
            let mut upd = tx.prepare_cached(
                "UPDATE videos SET kind_state = 1 WHERE video_id = ?1 AND kind_state <> 1",
            )?;
            for id in not_short_ids {
                upd.execute([id.as_str()])?;
            }
        }

        if !failed_ids.is_empty() {
            let mut upd = tx.prepare_cached(
                "UPDATE videos SET kind_state = 2 WHERE video_id = ?1 AND kind_state <> 1",
            )?;
            for id in failed_ids {
                upd.execute([id.as_str()])?;
            }
        }

        tx.commit()?;
        Ok(changed)
    }

    /// 7 日超過した未開始の配信予定（`ingested = 1`, `broadcast_state = 'upcoming'`,
    /// かつ最低 1 回確認済み `broadcast_checked_at_ms > 0`）を一括で解除する（FR-96、仕様決定 EB）。
    pub fn videos_expire_stale_upcoming(&self, now_ms: i64) -> Result<usize, DbError> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE videos
                SET broadcast_state = NULL,
                    broadcast_start_ms = NULL,
                    broadcast_checked_at_ms = ?1
              WHERE ingested = 1
                AND broadcast_state = 'upcoming'
                AND COALESCE(broadcast_checked_at_ms, 0) > 0
                AND ?1 > (
                    CASE WHEN broadcast_start_ms > 0 THEN broadcast_start_ms
                         ELSE COALESCE(CAST(strftime('%s', first_seen_at) AS INTEGER) * 1000, broadcast_checked_at_ms)
                    END
                ) + ?2",
            rusqlite::params![now_ms, MS_7_DAYS],
        )?;
        Ok(n)
    }

    /// 定期再確認対象のアクティブ放送行を選出する（FR-96、仕様決定 EB）。
    /// `ingested = 1` かつ `broadcast_state IN ('live', 'upcoming')` の行から、
    /// 緊急度別の再確認期限を過ぎたものを階層 1（最大 8 枠）・階層 2（最低 2 枠、相互融通）で最大 `limit` 件返す。
    pub fn broadcast_refresh_targets(
        &self,
        now_ms: i64,
        force_manual: bool,
        limit: usize,
    ) -> Result<Vec<BroadcastRefreshTarget>, DbError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT video_id, broadcast_state, broadcast_start_ms, broadcast_checked_at_ms,
                        CAST(strftime('%s', first_seen_at) AS INTEGER) * 1000 AS first_seen_ms
                   FROM videos
                  WHERE ingested = 1
                    AND broadcast_state IN ('live', 'upcoming')
                    AND video_id NOT GLOB 'tw:*'",
            )?;
            let mut rows = stmt.query([])?;
            let mut tier1: Vec<BroadcastRefreshTarget> = Vec::new();
            let mut tier2: Vec<BroadcastRefreshTarget> = Vec::new();

            while let Some(row) = rows.next()? {
                let video_id: String = row.get(0)?;
                let broadcast_state: String = row.get(1)?;
                let raw_start_ms: Option<i64> = row.get(2)?;
                let broadcast_start_ms = raw_start_ms.filter(|&m| m > 0);
                let broadcast_checked_at_ms: Option<i64> = row.get(3)?;
                let first_seen_ms: Option<i64> = row.get(4)?;
                let checked_ms = broadcast_checked_at_ms.unwrap_or(0);
                let ref_ms = broadcast_start_ms.or(first_seen_ms).unwrap_or(checked_ms);

                let (is_tier1, interval_ms) = if broadcast_state == "live" {
                    let long_live = broadcast_start_ms.is_some_and(|s| now_ms - s > MS_12_HOURS);
                    (true, if long_live { MS_10_MIN } else { MS_3_MIN })
                } else if broadcast_start_ms
                    .is_some_and(|s| now_ms >= s - MS_15_MIN && now_ms <= s + MS_2_HOURS)
                {
                    (true, MS_2_MIN)
                } else {
                    let over_24h = now_ms > ref_ms + MS_24_HOURS;
                    (false, if over_24h { MS_6_HOURS } else { MS_15_MIN })
                };

                if !force_manual && checked_ms > now_ms - interval_ms {
                    continue;
                }
                let item = BroadcastRefreshTarget {
                    video_id,
                    broadcast_state,
                    broadcast_start_ms,
                    broadcast_checked_at_ms,
                };
                if is_tier1 {
                    tier1.push(item);
                } else {
                    tier2.push(item);
                }
            }

            let sort_key = |a: &BroadcastRefreshTarget, b: &BroadcastRefreshTarget| {
                a.broadcast_checked_at_ms
                    .unwrap_or(0)
                    .cmp(&b.broadcast_checked_at_ms.unwrap_or(0))
                    .then_with(|| a.video_id.cmp(&b.video_id))
            };
            tier1.sort_by(sort_key);
            tier2.sort_by(sort_key);

            let tier2_min = if limit >= 2 { (limit / 5).max(2) } else { 0 };
            let tier1_cap = limit.saturating_sub(tier2.len().min(tier2_min));
            let mut out: Vec<BroadcastRefreshTarget> = tier1.into_iter().take(tier1_cap).collect();
            let rem = limit.saturating_sub(out.len());
            out.extend(tier2.into_iter().take(rem));
            Ok(out)
        })
    }

    /// 次のアクティブ放送再確認（または期限切れ解除）までの待機ミリ秒を返す（Phase 2A / Issue #239）。
    /// アクティブな `live` / `upcoming` 行が 0 件なら `Ok(None)`（無期限待機可能）。
    pub fn next_broadcast_refresh_delay_ms(&self, now_ms: i64) -> Result<Option<i64>, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT broadcast_state, broadcast_start_ms, broadcast_checked_at_ms,
                        CAST(strftime('%s', first_seen_at) AS INTEGER) * 1000 AS first_seen_ms
                   FROM videos
                  WHERE ingested = 1
                    AND broadcast_state IN ('live', 'upcoming')
                    AND video_id NOT GLOB 'tw:*'",
            )?;
            let mut rows = stmt.query([])?;
            let mut min_delay: Option<i64> = None;

            while let Some(row) = rows.next()? {
                let broadcast_state: String = row.get(0)?;
                let raw_start_ms: Option<i64> = row.get(1)?;
                let broadcast_start_ms = raw_start_ms.filter(|&m| m > 0);
                let broadcast_checked_at_ms: Option<i64> = row.get(2)?;
                let first_seen_ms: Option<i64> = row.get(3)?;
                let checked_ms = broadcast_checked_at_ms.unwrap_or(0);
                let ref_ms = broadcast_start_ms.or(first_seen_ms).unwrap_or(checked_ms);

                let interval_ms = if broadcast_state == "live" {
                    let long_live = broadcast_start_ms.is_some_and(|s| now_ms - s > MS_12_HOURS);
                    if long_live {
                        MS_10_MIN
                    } else {
                        MS_3_MIN
                    }
                } else if broadcast_start_ms
                    .is_some_and(|s| now_ms >= s - MS_15_MIN && now_ms <= s + MS_2_HOURS)
                {
                    MS_2_MIN
                } else {
                    let over_24h = now_ms > ref_ms + MS_24_HOURS;
                    if over_24h {
                        MS_6_HOURS
                    } else {
                        MS_15_MIN
                    }
                };

                let mut due_ms = checked_ms.saturating_add(interval_ms);
                if broadcast_state == "upcoming" {
                    if let Some(s) = broadcast_start_ms {
                        let near_enter = s.saturating_sub(MS_15_MIN);
                        if now_ms < near_enter {
                            let min_near_due = checked_ms.saturating_add(MS_2_MIN);
                            due_ms = due_ms.min(near_enter.max(min_near_due));
                        }
                    }
                    if checked_ms > 0 {
                        let expire_at = ref_ms.saturating_add(MS_7_DAYS).saturating_add(1);
                        due_ms = due_ms.min(expire_at);
                    }
                }
                let delay = due_ms.saturating_sub(now_ms).max(0);
                min_delay = Some(match min_delay {
                    Some(prev) => prev.min(delay),
                    None => delay,
                });
            }
            Ok(min_delay)
        })
    }

    /// 定期再確認およびライブ待機相乗りから `videos` の放送状態・開始時刻・`kind` を更新する。
    /// 単調時刻ガード（`COALESCE(broadcast_checked_at_ms, 0) <= now_ms`）と
    /// `ingested_only`（未投入行の抑止）を単一トランザクションで保証する。
    pub fn videos_apply_broadcast_refresh(
        &self,
        video_id: &str,
        new_kind: Option<&str>,
        broadcast_state: Option<&str>,
        broadcast_start_ms: Option<i64>,
        now_ms: i64,
        ingested_only: bool,
    ) -> Result<bool, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let changed = apply_broadcast_columns_tx(
            &tx,
            video_id,
            new_kind,
            broadcast_state,
            broadcast_start_ms,
            now_ms,
            ingested_only,
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// 複数の定期再確認結果および確認時刻のみの更新を単一トランザクションで一括適用する（CORE-OPT-05）。
    /// `updates` の各要素は `(video_id, new_kind, broadcast_state, broadcast_start_ms)`。
    /// `touch_only_ids` は通信失敗・一時制限時に直前状態を維持したまま `broadcast_checked_at_ms` のみ進める。
    /// 表示上の変化があった行数を返す。
    pub fn videos_apply_broadcast_refresh_batch(
        &self,
        updates: &[BroadcastRefreshRow<'_>],
        touch_only_ids: &[&str],
        now_ms: i64,
        ingested_only: bool,
    ) -> Result<usize, DbError> {
        if updates.is_empty() && touch_only_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut changed = 0usize;
        for &(video_id, new_kind, broadcast_state, broadcast_start_ms) in updates {
            if apply_broadcast_columns_tx(
                &tx,
                video_id,
                new_kind,
                broadcast_state,
                broadcast_start_ms,
                now_ms,
                ingested_only,
            )? {
                changed += 1;
            }
        }
        if !touch_only_ids.is_empty() {
            let mut stmt = tx.prepare_cached(
                "UPDATE videos SET broadcast_checked_at_ms = ?2
                   WHERE video_id = ?1 AND COALESCE(broadcast_checked_at_ms, 0) <= ?2",
            )?;
            for &video_id in touch_only_ids {
                stmt.execute(rusqlite::params![video_id, now_ms])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 通信失敗・ボット応答保護時に直前状態を維持したまま確認時刻のみ進める（FR-96）。
    pub fn videos_touch_broadcast_checked(
        &self,
        video_id: &str,
        now_ms: i64,
    ) -> Result<(), DbError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE videos SET broadcast_checked_at_ms = ?2
               WHERE video_id = ?1 AND COALESCE(broadcast_checked_at_ms, 0) <= ?2",
            rusqlite::params![video_id, now_ms],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn videos_test_meta_state(
        &self,
        video_id: &str,
    ) -> Result<(i64, Option<String>, i64), DbError> {
        let conn = self.lock()?;
        Ok(conn.query_row(
            "SELECT meta_checked, description, kind_state FROM videos WHERE video_id = ?1",
            [video_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }
}

/// トランザクション内で 1 動画の遅延解決結果を「単一 SELECT → Rust 側ガード評価 → 単一 UPDATE」で適用する（CORE-OPT-05）。
/// 表示上の変化があれば `true` を返す。
fn resolve_meta_one_tx(
    tx: &rusqlite::Transaction<'_>,
    p: &ResolveMetaParams<'_>,
) -> Result<bool, DbError> {
    let cur = {
        let mut stmt = tx.prepare_cached(
            "SELECT published_at, description, kind, kind_state, meta_checked,
                    broadcast_state, broadcast_start_ms, broadcast_checked_at_ms
               FROM videos WHERE video_id = ?1",
        )?;
        let mut rows = stmt.query([p.video_id])?;
        match rows.next()? {
            Some(row) => (
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ),
            None => return Ok(false),
        }
    };
    let (
        cur_published_at,
        cur_description,
        cur_kind,
        cur_kind_state,
        cur_meta_checked,
        cur_b_state,
        cur_b_start,
        cur_b_checked,
    ) = cur;

    let mut changed = false;

    // published_at: NULL の行だけを埋め、既存値は上書きしない
    let next_published_at = if p.needs_published {
        if let (None, Some(at)) = (cur_published_at.as_deref(), p.published_at) {
            changed = true;
            Some(at)
        } else {
            cur_published_at.as_deref()
        }
    } else {
        cur_published_at.as_deref()
    };

    // meta_checked: 常に 1 を立てる（UI 更新対象の変化には数えない）
    let next_meta_checked: i64 = 1;

    // description: NULL の行だけを埋める
    let next_description = if p.needs_desc && cur_description.is_none() {
        changed = true;
        Some(p.description)
    } else {
        cur_description.as_deref()
    };

    // kind / kind_state: ガード 1（short 保護）およびガード 4（premiere 保護）を評価
    let mut next_kind = cur_kind.as_str();
    let mut next_kind_state = cur_kind_state;
    if p.needs_kind {
        if let Some(kind) = p.resolved_kind {
            debug_assert!(kind != "video");
            // ガード 1: 既存の short は維持
            // ガード 4: 既存の premiere は終了後や別経路の live 判定で上書きしない
            let protected = cur_kind == "short" || (kind == "live" && cur_kind == "premiere");
            if !protected && cur_kind != kind {
                next_kind = kind;
                next_kind_state = 1;
                changed = true;
            } else {
                next_kind_state = 1;
            }
        } else if cur_kind != "video" && cur_kind_state != 1 {
            // 通常動画候補（kind='video'）はトランザクション外の shorts_probe で確定するため、
            // それ以外の由来 kind だけをここで確定印にする。
            next_kind_state = 1;
        }
    }

    // broadcast_*: 単調時刻ガード（COALESCE(broadcast_checked_at_ms, 0) <= now_ms）
    let (next_b_state, next_b_start, next_b_checked) = if cur_b_checked.unwrap_or(0) <= p.now_ms {
        let norm_start = p.broadcast_start_ms.filter(|&m| m > 0);
        let next_start = match p.broadcast_state {
            None => None,
            Some(st) if cur_b_state.as_deref() == Some(st) => {
                norm_start.or(cur_b_start.filter(|&m| m > 0))
            }
            _ => norm_start,
        };
        if cur_b_state.as_deref() != p.broadcast_state || cur_b_start != next_start {
            changed = true;
        }
        // ガード 4 補完: 終了後（ended）かつ既存が upcoming/video なら live へ遷移させる
        // （premiere と short はそのまま維持する）。
        if p.broadcast_state == Some("ended") && matches!(next_kind, "upcoming" | "video") {
            next_kind = "live";
            next_kind_state = 1;
            changed = true;
        }
        (p.broadcast_state, next_start, Some(p.now_ms))
    } else {
        (cur_b_state.as_deref(), cur_b_start, cur_b_checked)
    };

    let row_dirty = changed
        || cur_meta_checked != next_meta_checked
        || cur_kind_state != next_kind_state
        || cur_b_checked != next_b_checked;
    if row_dirty {
        let mut upd = tx.prepare_cached(
            "UPDATE videos
                SET published_at = ?2,
                    meta_checked = ?3,
                    description = ?4,
                    kind = ?5,
                    kind_state = ?6,
                    broadcast_state = ?7,
                    broadcast_start_ms = ?8,
                    broadcast_checked_at_ms = ?9
              WHERE video_id = ?1",
        )?;
        upd.execute(rusqlite::params![
            p.video_id,
            next_published_at,
            next_meta_checked,
            next_description,
            next_kind,
            next_kind_state,
            next_b_state,
            next_b_start,
            next_b_checked,
        ])?;
    }

    Ok(changed)
}

/// トランザクション内で `broadcast_state` / `broadcast_start_ms` / `broadcast_checked_at_ms`
/// （および必要時は `kind` / `kind_state`）を単一 `SELECT` + 単一 `UPDATE` で更新する共通ヘルパ。
/// 表示上の変化があれば `true` を返す。
fn apply_broadcast_columns_tx(
    tx: &rusqlite::Transaction<'_>,
    video_id: &str,
    new_kind: Option<&str>,
    broadcast_state: Option<&str>,
    broadcast_start_ms: Option<i64>,
    now_ms: i64,
    ingested_only: bool,
) -> Result<bool, DbError> {
    let cur = {
        let mut stmt = tx.prepare_cached(
            "SELECT kind, kind_state, ingested, broadcast_state, broadcast_start_ms, broadcast_checked_at_ms
               FROM videos WHERE video_id = ?1",
        )?;
        let mut rows = stmt.query([video_id])?;
        match rows.next()? {
            Some(row) => (
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ),
            None => return Ok(false),
        }
    };
    let (cur_kind, cur_kind_state, ingested, cur_state, cur_start, cur_checked) = cur;

    if ingested_only && ingested == 0 {
        return Ok(false);
    }
    if cur_checked.unwrap_or(0) > now_ms {
        return Ok(false);
    }

    let norm_start = broadcast_start_ms.filter(|&m| m > 0);
    let next_start = match broadcast_state {
        None => None,
        Some(st) if cur_state.as_deref() == Some(st) => norm_start.or(cur_start.filter(|&m| m > 0)),
        _ => norm_start,
    };

    let mut changed = cur_state.as_deref() != broadcast_state || cur_start != next_start;

    let effective_kind = match new_kind {
        Some(k) => Some(k),
        // ガード 4 補完: 終了後（ended）かつ既存が upcoming/video なら live へ遷移させる
        // （premiere と short はそのまま維持する）。
        None if broadcast_state == Some("ended")
            && matches!(cur_kind.as_str(), "upcoming" | "video") =>
        {
            Some("live")
        }
        None => None,
    };

    let mut next_kind = cur_kind.as_str();
    let mut next_kind_state = cur_kind_state;
    if let Some(k) = effective_kind {
        // ガード 1（short 保護）・ガード 4（既存の premiere は終了後の live 判定で上書きしない）
        if cur_kind != "short" && !(cur_kind == "premiere" && k == "live") && cur_kind != k {
            next_kind = k;
            next_kind_state = 1;
            changed = true;
        }
    }

    let row_dirty = changed || cur_checked != Some(now_ms) || cur_kind_state != next_kind_state;
    if row_dirty {
        let mut upd = tx.prepare_cached(
            "UPDATE videos
                SET broadcast_state = ?2,
                    broadcast_start_ms = ?3,
                    broadcast_checked_at_ms = ?4,
                    kind = ?5,
                    kind_state = ?6
              WHERE video_id = ?1 AND COALESCE(broadcast_checked_at_ms, 0) <= ?4",
        )?;
        upd.execute(rusqlite::params![
            video_id,
            broadcast_state,
            next_start,
            now_ms,
            next_kind,
            next_kind_state,
        ])?;
    }

    Ok(changed)
}
