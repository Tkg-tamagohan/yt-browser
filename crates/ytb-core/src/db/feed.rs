//! videos テーブルのフィード投入・一覧・既読管理と、公開 API 型。

pub(crate) use super::feed_sql::{
    feed_list_broadcast_sql_with_desc, feed_list_filtered_sql_with_desc, feed_sql_with_service,
    BroadcastQueryState,
};
use rusqlite::OptionalExtension;

use super::*;
use crate::model::{
    service_kind_for_media_id, Category, Channel, ChannelKey, FeedFilter, FeedItem, Playlist,
    ServiceKind,
};

/// フィード一覧の表示件数上限（設計書 §3.1 の LIMIT 500）。
/// NG フィルタで抜けた分は後続行で埋めるため、走査は述語適合がこの件数に
/// 達するまで続く（`feed_list_filtered`）。
pub const FEED_LIST_LIMIT: usize = 500;

/// `videos` への新規挿入 1 件分（`feed_ingest` / `feed_subscribe` の `entries` 要素）。
#[derive(Debug, Clone)]
pub struct NewVideo<'a> {
    pub video_id: &'a str,
    pub channel_id: &'a str,
    pub channel_title: &'a str,
    pub title: &'a str,
    pub thumbnail_url: Option<&'a str>,
    pub published_at: Option<&'a str>,
    /// 'video' | 'short' | 'live' | 'upcoming' | 'premiere'
    /// （videos.kind の CHECK 制約、仕様決定 CG）。
    pub kind: &'a str,
}

/// `feed_ingest` / `feed_subscribe` の戻り値。
#[derive(Debug, Clone, Default)]
pub struct IngestOutcome {
    /// 新たにフィードへ現れた動画数。新規 INSERT と、ライブラリ登録で
    /// 先に作られたプレースホルダ行（published_at NULL）への初回投入を含む。
    pub inserted: usize,
    /// 既存行の既読フラグを未読に戻した数（初回購読投入でのみ発生）。
    pub unread_changed: usize,
    /// `inserted` に数えた動画の video_id（shorts 判定など投入後処理の対象）。
    pub new_video_ids: Vec<String>,
}

impl IngestOutcome {
    /// UI 更新が必要な変化（新規挿入または未読への復帰）があったか。
    pub fn touched(&self) -> bool {
        self.inserted + self.unread_changed > 0
    }
}

/// `feed_subscribe` の引数一式。
#[derive(Debug)]
pub struct SubscribeArgs<'a> {
    pub channel_id: &'a str,
    pub title: &'a str,
    pub thumbnail_url: Option<&'a str>,
    pub category_id: Option<i64>,
    pub entries: &'a [NewVideo<'a>],
    pub etag: Option<&'a str>,
    pub last_modified: Option<&'a str>,
}

/// `/feed` 画面遷移時に単一 WAL スナップショット（`with_read_tx`）で一括取得するデータ集合（CORE-OPT-02）。
#[derive(Debug, Clone)]
pub struct FeedEnterSnapshot {
    pub items: Vec<FeedItem>,
    pub channels: Vec<Channel>,
    pub categories: Vec<Category>,
    pub fav_ids: HashSet<String>,
    pub playlists: Vec<Playlist>,
    pub watch_later_ids: HashSet<String>,
}

struct FeedQuery<'a> {
    sql: &'a str,
    filter: &'a FeedFilter,
    days_cutoff: Option<&'a str>,
    cursor: Option<&'a crate::model::FeedCursor>,
    show_shorts: bool,
    limit: usize,
    need_desc: bool,
}

fn days_cutoff_iso(days: Option<u32>) -> Option<String> {
    let d = days?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    // 西暦 0000 年以降へ丸めて YYYY-MM-DD 辞書順比較を保証する
    const MIN_YEAR_ZERO_MS: i64 = -62_135_596_800_000;
    let cutoff_ms = now_ms
        .saturating_sub(i64::from(d).saturating_mul(86_400_000))
        .max(MIN_YEAR_ZERO_MS);
    Some(crate::util::iso_utc(cutoff_ms))
}

/// `twitch_sync_streams` の 1 配信エントリ。
#[derive(Debug, Clone)]
pub struct TwitchLiveEntry<'a> {
    pub video_id: &'a str,
    pub channel_id: &'a str,
    pub channel_title: &'a str,
    pub title: &'a str,
    pub thumbnail_url: Option<&'a str>,
    pub published_at: Option<&'a str>,
    pub broadcast_start_ms: Option<i64>,
}

/// `twitch_sync_streams` のコミット結果。
#[derive(Debug, Clone, Default)]
pub struct TwitchStreamSyncOutcome {
    pub inserted: usize,
    pub state_changed: usize,
    pub ended_channel_ids: Vec<String>,
    pub new_live_video_ids: Vec<String>,
}

impl TwitchStreamSyncOutcome {
    pub fn touched(&self) -> bool {
        self.inserted + self.state_changed > 0
    }
}

pub(super) fn normalized_service_filter(raw: Option<&str>) -> Option<Result<&'static str, ()>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) if s.eq_ignore_ascii_case("youtube") => Some(Ok("youtube")),
        Some(s) if s.eq_ignore_ascii_case("twitch") => Some(Ok("twitch")),
        Some(_) => Some(Err(())),
    }
}

fn service_for_video_id(video_id: &str) -> &'static str {
    service_kind_for_media_id(video_id)
        .unwrap_or(ServiceKind::YouTube)
        .as_str()
}

fn service_for_channel_id(channel_id: &str) -> &'static str {
    ChannelKey::parse(channel_id)
        .map(|k| k.service())
        .unwrap_or(ServiceKind::YouTube)
        .as_str()
}

fn query_feed_rows_with_stmt<'stmt>(
    stmt: &'stmt mut rusqlite::Statement<'_>,
    q: &FeedQuery<'_>,
    service: Option<&str>,
) -> Result<rusqlite::Rows<'stmt>, DbError> {
    let rows = match (q.filter.channel_id.as_deref(), service) {
        (Some(channel_id), Some(svc)) => stmt.query(rusqlite::params![
            q.filter.category_id,
            q.days_cutoff,
            q.filter.kind,
            q.show_shorts as i64,
            q.cursor.and_then(|c| c.published_at.as_deref()),
            q.cursor.map(|c| c.video_id.as_str()),
            channel_id,
            svc,
        ])?,
        (Some(channel_id), None) => stmt.query(rusqlite::params![
            q.filter.category_id,
            q.days_cutoff,
            q.filter.kind,
            q.show_shorts as i64,
            q.cursor.and_then(|c| c.published_at.as_deref()),
            q.cursor.map(|c| c.video_id.as_str()),
            channel_id,
        ])?,
        (None, Some(svc)) => stmt.query(rusqlite::params![
            q.filter.category_id,
            q.days_cutoff,
            q.filter.kind,
            q.show_shorts as i64,
            q.cursor.and_then(|c| c.published_at.as_deref()),
            q.cursor.map(|c| c.video_id.as_str()),
            svc,
        ])?,
        (None, None) => stmt.query(rusqlite::params![
            q.filter.category_id,
            q.days_cutoff,
            q.filter.kind,
            q.show_shorts as i64,
            q.cursor.and_then(|c| c.published_at.as_deref()),
            q.cursor.map(|c| c.video_id.as_str()),
        ])?,
    };
    Ok(rows)
}

fn row_to_feed_item_base(
    row: &rusqlite::Row<'_>,
    description: Option<String>,
) -> Result<FeedItem, rusqlite::Error> {
    Ok(FeedItem {
        video_id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_title: row.get(2)?,
        title: row.get(3)?,
        thumbnail_url: row.get(4)?,
        published_at: row.get(5)?,
        kind: row.get(6)?,
        is_read: row.get::<_, i64>(7)? != 0,
        broadcast_state: row.get(8)?,
        broadcast_start_ms: row.get(9)?,
        description,
    })
}

fn collect_feed_rows(
    conn: &rusqlite::Connection,
    q: &FeedQuery<'_>,
    service: Option<&str>,
    keep: &impl Fn(&FeedItem) -> bool,
    out: &mut Vec<FeedItem>,
) -> Result<(), DbError> {
    if out.len() >= q.limit {
        return Ok(());
    }
    let mut drain = |rows: &mut rusqlite::Rows<'_>| -> Result<(), DbError> {
        while out.len() < q.limit {
            let Some(row) = rows.next()? else { break };
            let desc = if q.need_desc { row.get(10)? } else { None };
            let item = row_to_feed_item_base(row, desc)?;
            if keep(&item) {
                out.push(item);
            }
        }
        Ok(())
    };
    if let Some(svc) = service {
        let sql = feed_sql_with_service(q.sql, q.filter.channel_id.is_some());
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = query_feed_rows_with_stmt(&mut stmt, q, Some(svc))?;
        drain(&mut rows)
    } else {
        let mut stmt = conn.prepare_cached(q.sql)?;
        let mut rows = query_feed_rows_with_stmt(&mut stmt, q, None)?;
        drain(&mut rows)
    }
}

/// UI 向けフィード行収集（CORE-OPT-01）。
/// `need_desc == true` のときのみ列 10 (`v.description`) を `row.get_ref(10)` から
/// `&str` ゼロコピー借用で `keep` へ渡し、`FeedItem.description` は常に `None` で返す。
fn collect_feed_rows_for_ui(
    conn: &rusqlite::Connection,
    q: &FeedQuery<'_>,
    service: Option<&str>,
    keep: &impl Fn(&FeedItem, Option<&str>) -> bool,
    out: &mut Vec<FeedItem>,
) -> Result<(), DbError> {
    if out.len() >= q.limit {
        return Ok(());
    }
    let mut drain = |rows: &mut rusqlite::Rows<'_>| -> Result<(), DbError> {
        while out.len() < q.limit {
            let Some(row) = rows.next()? else { break };
            let item = row_to_feed_item_base(row, None)?;
            let desc_ref: Option<&str> = if q.need_desc {
                row.get_ref(10)?.as_str_or_null().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?
            } else {
                None
            };
            if keep(&item, desc_ref) {
                out.push(item);
            }
        }
        Ok(())
    };
    if let Some(svc) = service {
        let sql = feed_sql_with_service(q.sql, q.filter.channel_id.is_some());
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = query_feed_rows_with_stmt(&mut stmt, q, Some(svc))?;
        drain(&mut rows)
    } else {
        let mut stmt = conn.prepare_cached(q.sql)?;
        let mut rows = query_feed_rows_with_stmt(&mut stmt, q, None)?;
        drain(&mut rows)
    }
}

impl Db {
    /// フィード取得結果の投入。チャンネルの存在確認〜エントリ挿入〜取得メタ更新を
    /// 一トランザクションで行い、ポーリング中の購読解除（`channel_delete`）との競合を防ぐ。
    /// 戻り値は `Some(IngestOutcome)`。チャンネルが既に存在しなければ `None`（ロールバック）。
    /// なお ETag / Last-Modified は 200 応答に無ければ NULL で上書きする
    /// （欠落した validator を残すと次回以降の条件付き取得が腐る）。
    pub fn feed_ingest(
        &self,
        channel_id: &str,
        entries: &[NewVideo<'_>],
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<Option<IngestOutcome>, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            [channel_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let out = ingest_rows(&tx, channel_id, entries, false, etag, last_modified)?;
        tx.commit()?;
        Ok(Some(out))
    }

    /// 購読登録＋初回投入を一トランザクションで行う。
    pub fn feed_subscribe(&self, a: &SubscribeArgs<'_>) -> Result<IngestOutcome, DbError> {
        self.feed_subscribe_with_handle(a, None)
    }

    /// `handle`（Twitch ログイン名等）付きで購読登録＋初回投入を一トランザクションで行う。
    /// 「channels に行が無い」= 新規購読（または解除済みの再購読）の場合だけ
    /// 既存動画の既読フラグを未読へ戻す（初回投入は未読の仕様）。
    pub fn feed_subscribe_with_handle(
        &self,
        a: &SubscribeArgs<'_>,
        handle: Option<&str>,
    ) -> Result<IngestOutcome, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            [a.channel_id],
            |r| r.get(0),
        )?;
        let service = service_for_channel_id(a.channel_id);
        let handle = handle.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            if service == "twitch" {
                s.to_ascii_lowercase()
            } else {
                s.to_string()
            }
        });
        struct LegacyTwitchChannel {
            channel_id: String,
            category_id: Option<i64>,
            subscribed_at: String,
            thumbnail_url: Option<String>,
            last_polled_at: Option<String>,
        }
        // バックアップ復元由来の旧 `tw:l:<login>` 行がある場合、同一トランザクションで `tw:u:<id>` へ統合する。
        let legacy_row = match (a.channel_id.starts_with("tw:u:"), handle.as_deref()) {
            (true, Some(login)) => {
                let legacy_id = format!("tw:l:{login}");
                tx.query_row(
                    "SELECT channel_id, category_id, subscribed_at, thumbnail_url, last_polled_at
                     FROM channels WHERE channel_id = ?1",
                    [&legacy_id],
                    |r| {
                        Ok(LegacyTwitchChannel {
                            channel_id: r.get(0)?,
                            category_id: r.get(1)?,
                            subscribed_at: r.get(2)?,
                            thumbnail_url: r.get(3)?,
                            last_polled_at: r.get(4)?,
                        })
                    },
                )
                .optional()?
            }
            _ => None,
        };
        let had_legacy = legacy_row.is_some();
        tx.execute(
            "INSERT INTO channels (channel_id, title, thumbnail_url, service, handle)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (channel_id) DO UPDATE SET
               title = excluded.title,
               thumbnail_url = COALESCE(excluded.thumbnail_url, channels.thumbnail_url),
               service = excluded.service,
               handle = COALESCE(excluded.handle, channels.handle)",
            rusqlite::params![a.channel_id, a.title, a.thumbnail_url, service, handle],
        )?;
        if let Some(leg) = legacy_row {
            tx.execute(
                "UPDATE channels SET
                   category_id = COALESCE(category_id, ?2),
                   subscribed_at = MIN(subscribed_at, ?3),
                   thumbnail_url = COALESCE(thumbnail_url, ?4),
                   last_polled_at = COALESCE(last_polled_at, ?5)
                 WHERE channel_id = ?1",
                rusqlite::params![
                    a.channel_id,
                    leg.category_id,
                    leg.subscribed_at,
                    leg.thumbnail_url,
                    leg.last_polled_at
                ],
            )?;
            tx.execute(
                "UPDATE videos SET channel_id = ?1 WHERE channel_id = ?2",
                rusqlite::params![a.channel_id, leg.channel_id],
            )?;
            tx.execute(
                "UPDATE watch_history SET channel_id = ?1 WHERE channel_id = ?2",
                rusqlite::params![a.channel_id, leg.channel_id],
            )?;
            tx.execute(
                "UPDATE live_waits SET channel_id = ?1 WHERE channel_id = ?2",
                rusqlite::params![a.channel_id, leg.channel_id],
            )?;
            tx.execute(
                "UPDATE OR IGNORE blocked_channels SET channel_id = ?1 WHERE channel_id = ?2",
                rusqlite::params![a.channel_id, leg.channel_id],
            )?;
            tx.execute(
                "DELETE FROM blocked_channels WHERE channel_id = ?1",
                [&leg.channel_id],
            )?;
            tx.execute(
                "DELETE FROM channels WHERE channel_id = ?1",
                [&leg.channel_id],
            )?;
        }
        if a.category_id.is_some() {
            tx.execute(
                "UPDATE channels SET category_id = ?2 WHERE channel_id = ?1",
                rusqlite::params![a.channel_id, a.category_id],
            )?;
        }
        let out = ingest_rows(
            &tx,
            a.channel_id,
            a.entries,
            !(exists || had_legacy),
            a.etag,
            a.last_modified,
        )?;
        tx.commit()?;
        Ok(out)
    }

    /// Twitch `/streams` 巡回結果を単一トランザクションで反映する（Issue #675）。
    ///
    /// - 配信中チャネルは `tw:live:<login>` を `ingested = 1, broadcast_state = 'live'` で upsert し、
    ///   既存 FR-96 のフィード最上部配置に載せる。
    /// - 同じ `tw:live:<login>` でも `broadcast_state != 'live'` からの遷移または開始時刻変更時は未読化する。
    /// - 既に `broadcast_state = 'live'` かつ同一開始時刻なら `is_read` を保持する。
    /// - 巡回対象に含まれたが配信一覧に無かったチャネルの `tw:live:*` 行は `ended` へ遷移させ、
    ///   アーカイブ VOD 即時取得対象として `ended_channel_ids` へ返す。
    pub fn twitch_sync_streams(
        &self,
        polled_channel_ids: &[String],
        live_entries: &[TwitchLiveEntry<'_>],
        now_ms: i64,
    ) -> Result<TwitchStreamSyncOutcome, DbError> {
        if polled_channel_ids.is_empty() {
            return Ok(TwitchStreamSyncOutcome::default());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;

        let mut existing_polled =
            std::collections::HashSet::with_capacity(polled_channel_ids.len());
        {
            let mut exists_stmt =
                tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)")?;
            for cid in polled_channel_ids {
                let exists: bool = exists_stmt.query_row([cid.as_str()], |r| r.get(0))?;
                if exists {
                    existing_polled.insert(cid.as_str());
                }
            }
        }
        if existing_polled.is_empty() {
            return Ok(TwitchStreamSyncOutcome::default());
        }

        let mut out = TwitchStreamSyncOutcome::default();
        let mut live_channel_ids = std::collections::HashSet::with_capacity(live_entries.len());
        let mut live_pairs = std::collections::HashSet::with_capacity(live_entries.len());

        {
            let mut select_stmt = tx.prepare_cached(
                "SELECT broadcast_state, broadcast_start_ms, ingested
                 FROM videos WHERE video_id = ?1",
            )?;
            let mut insert_stmt = tx.prepare_cached(
                "INSERT INTO videos
                   (video_id, channel_id, channel_title, title, thumbnail_url,
                    published_at, kind, is_read, ingested, kind_state,
                    broadcast_state, broadcast_start_ms, broadcast_checked_at_ms, service)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'live', 0, 1, 1, 'live', ?7, ?8, 'twitch')",
            )?;
            let mut update_new_session_stmt = tx.prepare_cached(
                "UPDATE videos SET
                   channel_id = ?2,
                   channel_title = ?3,
                   title = CASE WHEN ?4 <> '' THEN ?4 ELSE title END,
                   thumbnail_url = COALESCE(?5, thumbnail_url),
                   published_at = ?6,
                   kind = 'live',
                   kind_state = 1,
                   is_read = 0,
                   ingested = 1,
                   broadcast_state = 'live',
                   broadcast_start_ms = ?7,
                   broadcast_checked_at_ms = ?8,
                   service = 'twitch'
                 WHERE video_id = ?1",
            )?;
            let mut update_same_session_stmt = tx.prepare_cached(
                "UPDATE videos SET
                   channel_id = ?2,
                   channel_title = ?3,
                   title = CASE WHEN ?4 <> '' THEN ?4 ELSE title END,
                   thumbnail_url = COALESCE(?5, thumbnail_url),
                   published_at = COALESCE(?6, published_at),
                   broadcast_checked_at_ms = ?7,
                   service = 'twitch'
                 WHERE video_id = ?1",
            )?;

            let mut update_handle_stmt = tx.prepare_cached(
                "UPDATE channels SET handle = ?2
                 WHERE channel_id = ?1 AND (handle IS NULL OR handle <> ?2)",
            )?;

            for e in live_entries {
                if !existing_polled.contains(e.channel_id) {
                    continue;
                }
                if let Some(crate::model::MediaId::TwitchLive(login)) =
                    crate::model::MediaId::parse(e.video_id)
                {
                    update_handle_stmt.execute(rusqlite::params![e.channel_id, login])?;
                }
                live_channel_ids.insert(e.channel_id);
                live_pairs.insert((e.channel_id, e.video_id));
                let prev: Option<(Option<String>, Option<i64>, i64)> = select_stmt
                    .query_row([e.video_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                match prev {
                    None => {
                        insert_stmt.execute(rusqlite::params![
                            e.video_id,
                            e.channel_id,
                            e.channel_title,
                            e.title,
                            e.thumbnail_url,
                            e.published_at,
                            e.broadcast_start_ms,
                            now_ms,
                        ])?;
                        out.inserted += 1;
                        out.new_live_video_ids.push(e.video_id.to_string());
                    }
                    Some((prev_state, prev_start_ms, prev_ingested)) => {
                        let is_new_live_session = prev_ingested == 0
                            || prev_state.as_deref() != Some("live")
                            || (e.broadcast_start_ms.is_some()
                                && prev_start_ms != e.broadcast_start_ms);
                        if is_new_live_session {
                            update_new_session_stmt.execute(rusqlite::params![
                                e.video_id,
                                e.channel_id,
                                e.channel_title,
                                e.title,
                                e.thumbnail_url,
                                e.published_at,
                                e.broadcast_start_ms,
                                now_ms,
                            ])?;
                            out.state_changed += 1;
                            out.new_live_video_ids.push(e.video_id.to_string());
                        } else {
                            update_same_session_stmt.execute(rusqlite::params![
                                e.video_id,
                                e.channel_id,
                                e.channel_title,
                                e.title,
                                e.thumbnail_url,
                                e.published_at,
                                now_ms,
                            ])?;
                        }
                    }
                }
            }
        }

        {
            let mut end_stmt = tx.prepare_cached(
                "UPDATE videos SET
                   broadcast_state = 'ended',
                   broadcast_checked_at_ms = ?2
                 WHERE channel_id = ?1
                   AND video_id GLOB 'tw:live:*'
                   AND broadcast_state = 'live'",
            )?;
            let mut active_live_stmt = tx.prepare_cached(
                "SELECT video_id FROM videos
                 WHERE channel_id = ?1
                   AND video_id GLOB 'tw:live:*'
                   AND broadcast_state = 'live'",
            )?;
            let mut end_one_stmt = tx.prepare_cached(
                "UPDATE videos SET
                   broadcast_state = 'ended',
                   broadcast_checked_at_ms = ?2
                 WHERE video_id = ?1",
            )?;
            let mut mark_stmt = tx.prepare_cached(
                "UPDATE channels SET last_polled_at = datetime('now') WHERE channel_id = ?1",
            )?;
            for cid in &existing_polled {
                if !live_channel_ids.contains(cid) {
                    let ended = end_stmt.execute(rusqlite::params![cid, now_ms])?;
                    if ended > 0 {
                        out.state_changed += ended;
                        out.ended_channel_ids.push((*cid).to_string());
                    }
                } else {
                    // login 変更中も旧 tw:live:<old_login> が 'live' のまま残留しないよう終了化する
                    let stale_vids: Vec<String> = {
                        let mut rows = active_live_stmt.query([cid])?;
                        let mut stale = Vec::new();
                        while let Some(row) = rows.next()? {
                            let vid: String = row.get(0)?;
                            if !live_pairs.contains(&(*cid, vid.as_str())) {
                                stale.push(vid);
                            }
                        }
                        stale
                    };
                    for vid in stale_vids {
                        out.state_changed +=
                            end_one_stmt.execute(rusqlite::params![vid, now_ms])?;
                    }
                }
                mark_stmt.execute([cid])?;
            }
        }

        tx.commit()?;
        Ok(out)
    }

    /// `list_feed`（設計書 §3.1）。ブロックチャンネルの動画は常に除外する（FR-5）。
    /// SQL の LIMIT は掛けず、述語 `keep` に適合した行だけを `limit` 件までスキャンする
    /// （NG フィルタで先頭が抜けても後続の適合行を拾える。FR-9）。
    /// `feed_list` 相当の無条件取得は `keep: |_| true` として呼ぶ。
    /// `show_shorts=false` のとき `kind='short'` の行を除外する（FR-23、仕様決定 AP。
    /// `short` 明示選択時に表示へ回す判定は呼び出し側が行う）。
    pub fn feed_list_filtered(
        &self,
        filter: &FeedFilter,
        show_shorts: bool,
        limit: usize,
        keep: impl Fn(&FeedItem) -> bool,
    ) -> Result<Vec<FeedItem>, DbError> {
        let service = match normalized_service_filter(filter.service.as_deref()) {
            None => None,
            Some(Ok(svc)) => Some(svc),
            Some(Err(())) => return Ok(Vec::new()),
        };
        self.with_read_tx(|conn| {
            let mut out = Vec::with_capacity(limit.min(FEED_LIST_LIMIT));
            let kind = filter.kind.as_deref();
            let cursor = filter.cursor.as_ref();
            let days_cutoff = days_cutoff_iso(filter.days);

            // フェーズ 1（ライブ中走査）：全表示 / ライブ傘 / ライブ中 / Shorts 選択時、
            // かつ先頭ページまたは前ページ末尾がライブ中だった場合のみ実行する。
            let run_phase1 = matches!(kind, None | Some("live") | Some("live_now") | Some("short"))
                && cursor.is_none_or(|c| c.is_live);
            if run_phase1 {
                let sql = feed_list_broadcast_sql_with_desc(
                    BroadcastQueryState::Live,
                    filter.unread_only,
                    filter.channel_id.is_some(),
                    days_cutoff.is_some(),
                    true,
                );
                collect_feed_rows(
                    conn,
                    &FeedQuery {
                        sql,
                        filter,
                        days_cutoff: days_cutoff.as_deref(),
                        cursor,
                        show_shorts,
                        limit,
                        need_desc: true,
                    },
                    service,
                    &keep,
                    &mut out,
                )?;
            }

            // フェーズ 2（非ライブ中走査）：まだ上限に達しておらず、かつ live_now 限定でない場合に実行する。
            // 前ページ末尾がライブ中（c.is_live == true）だった場合は非ライブ側の先頭から走査する。
            if out.len() < limit && kind != Some("live_now") {
                let phase2_cursor = cursor.filter(|c| !c.is_live);
                let sql = if kind == Some("upcoming") {
                    feed_list_broadcast_sql_with_desc(
                        BroadcastQueryState::Upcoming,
                        filter.unread_only,
                        filter.channel_id.is_some(),
                        days_cutoff.is_some(),
                        true,
                    )
                } else {
                    feed_list_filtered_sql_with_desc(
                        filter.unread_only,
                        filter.channel_id.is_some(),
                        days_cutoff.is_some(),
                        true,
                    )
                };
                collect_feed_rows(
                    conn,
                    &FeedQuery {
                        sql,
                        filter,
                        days_cutoff: days_cutoff.as_deref(),
                        cursor: phase2_cursor,
                        show_shorts,
                        limit,
                        need_desc: true,
                    },
                    service,
                    &keep,
                    &mut out,
                )?;
            }

            Ok(out)
        })
    }

    pub(crate) fn feed_list_filtered_for_ui_conn(
        conn: &rusqlite::Connection,
        filter: &FeedFilter,
        show_shorts: bool,
        limit: usize,
        need_desc: bool,
        keep: impl Fn(&FeedItem, Option<&str>) -> bool,
    ) -> Result<Vec<FeedItem>, DbError> {
        let service = match normalized_service_filter(filter.service.as_deref()) {
            None => None,
            Some(Ok(svc)) => Some(svc),
            Some(Err(())) => return Ok(Vec::new()),
        };
        let mut out = Vec::with_capacity(limit.min(FEED_LIST_LIMIT));
        let kind = filter.kind.as_deref();
        let cursor = filter.cursor.as_ref();
        let days_cutoff = days_cutoff_iso(filter.days);

        let run_phase1 = matches!(kind, None | Some("live") | Some("live_now") | Some("short"))
            && cursor.is_none_or(|c| c.is_live);
        if run_phase1 {
            let sql = feed_list_broadcast_sql_with_desc(
                BroadcastQueryState::Live,
                filter.unread_only,
                filter.channel_id.is_some(),
                days_cutoff.is_some(),
                need_desc,
            );
            collect_feed_rows_for_ui(
                conn,
                &FeedQuery {
                    sql,
                    filter,
                    days_cutoff: days_cutoff.as_deref(),
                    cursor,
                    show_shorts,
                    limit,
                    need_desc,
                },
                service,
                &keep,
                &mut out,
            )?;
        }

        if out.len() < limit && kind != Some("live_now") {
            let phase2_cursor = cursor.filter(|c| !c.is_live);
            let sql = if kind == Some("upcoming") {
                feed_list_broadcast_sql_with_desc(
                    BroadcastQueryState::Upcoming,
                    filter.unread_only,
                    filter.channel_id.is_some(),
                    days_cutoff.is_some(),
                    need_desc,
                )
            } else {
                feed_list_filtered_sql_with_desc(
                    filter.unread_only,
                    filter.channel_id.is_some(),
                    days_cutoff.is_some(),
                    need_desc,
                )
            };
            collect_feed_rows_for_ui(
                conn,
                &FeedQuery {
                    sql,
                    filter,
                    days_cutoff: days_cutoff.as_deref(),
                    cursor: phase2_cursor,
                    show_shorts,
                    limit,
                    need_desc,
                },
                service,
                &keep,
                &mut out,
            )?;
        }

        Ok(out)
    }

    /// UI 向けフィード一覧取得（CORE-OPT-01）。
    /// `need_desc == true`（NG に `video_desc` ルールがある場合）のみ `v.description` を SELECT し、
    /// ゼロコピー借用で `keep` へ渡したあと `FeedItem.description = None` で返却する。
    pub fn feed_list_filtered_for_ui(
        &self,
        filter: &FeedFilter,
        show_shorts: bool,
        limit: usize,
        need_desc: bool,
        keep: impl Fn(&FeedItem, Option<&str>) -> bool,
    ) -> Result<Vec<FeedItem>, DbError> {
        self.with_read_tx(|tx| {
            Self::feed_list_filtered_for_ui_conn(tx, filter, show_shorts, limit, need_desc, keep)
        })
    }

    /// `/feed` 画面遷移時のフィード一覧・チャンネル/カテゴリメタ・ビデオ操作状態
    /// （お気に入り・プレイリスト・あとで見る）を単一 WAL スナップショット（`with_read_tx`）で
    /// 一括取得する（CORE-OPT-02）。
    pub fn feed_enter_snapshot(
        &self,
        filter: &FeedFilter,
        show_shorts: bool,
        limit: usize,
        need_desc: bool,
        keep: impl Fn(&FeedItem, Option<&str>) -> bool,
    ) -> Result<FeedEnterSnapshot, DbError> {
        self.with_read_tx(|tx| {
            let items = Self::feed_list_filtered_for_ui_conn(
                tx,
                filter,
                show_shorts,
                limit,
                need_desc,
                keep,
            )?;
            let channels = Self::channel_list_conn(tx)?;
            let categories = Self::category_list_conn(tx)?;
            let fav_ids = Self::favorite_video_ids_conn(tx)?;
            let playlists = Self::playlist_list_conn(tx)?;
            let watch_later_ids = Self::watch_later_video_ids_conn(tx)?;
            Ok(FeedEnterSnapshot {
                items,
                channels,
                categories,
                fav_ids,
                playlists,
                watch_later_ids,
            })
        })
    }

    /// バックフィル投入（FR-21、仕様決定 AN）。RSS の `feed_ingest` とは別経路:
    /// 新規行は「既読・投入済み」で挿入し、`ingested=0` のプレースホルダ行は
    /// 既読のままメタを埋めて `ingested=1` に確定する。投入済みの既存行は
    /// 一切書き換えない（投稿日を含む。既読→未読の戻しも行わない）。
    /// 戻り値は `Some(一覧に新たに現れた件数)`。チャンネル行が無ければ `None`。
    pub fn feed_backfill_ingest(
        &self,
        channel_id: &str,
        entries: &[NewVideo<'_>],
    ) -> Result<Option<usize>, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            [channel_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let inserted = backfill_ingest_tx(&tx, entries)?;
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// 並列バックフィルで取得した全タブ分エントリと更新後位置を単一トランザクションで反映する
    /// （CORE-OPT-08）。チャンネルが存在しなければ `Ok(None)` を返し、投入・位置更新とも行わない。
    pub fn feed_backfill_commit(
        &self,
        channel_id: &str,
        entries: &[NewVideo<'_>],
        positions: (i64, i64, i64),
    ) -> Result<Option<usize>, DbError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            [channel_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let inserted = backfill_ingest_tx(&tx, entries)?;
        tx.execute(
            "UPDATE channels SET backfill_videos_pos = ?2,
               backfill_streams_pos = ?3, backfill_shorts_pos = ?4
             WHERE channel_id = ?1",
            rusqlite::params![channel_id, positions.0, positions.1, positions.2],
        )?;
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// バックフィルのタブ別取得済み位置 `(videos, streams, shorts)`
    /// （`/shorts` は FR-55・仕様決定 CF で追加）。チャンネル行が無ければ `(0, 0, 0)`。
    pub fn channel_backfill_positions(&self, channel_id: &str) -> Result<(i64, i64, i64), DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT backfill_videos_pos, backfill_streams_pos, backfill_shorts_pos
                   FROM channels WHERE channel_id = ?1",
            )?;
            let mut rows = stmt.query([channel_id])?;
            match rows.next()? {
                Some(row) => Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                None => Ok((0, 0, 0)),
            }
        })
    }

    /// バックフィルのタブ別取得済み位置の保存。
    pub fn channel_set_backfill_positions(
        &self,
        channel_id: &str,
        videos_pos: i64,
        streams_pos: i64,
        shorts_pos: i64,
    ) -> Result<(), DbError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE channels SET backfill_videos_pos = ?2,
               backfill_streams_pos = ?3, backfill_shorts_pos = ?4
             WHERE channel_id = ?1",
            rusqlite::params![channel_id, videos_pos, streams_pos, shorts_pos],
        )?;
        Ok(())
    }

    /// `videos.kind` の事後更新（shorts 判定結果の書き戻し、仕様決定 V）。
    /// 'video' の行だけを更新し、既に別種別へ判定済みの行は上書きしない。
    /// 書き込んだ行は kind 判定済み（kind_state=1）とする（仕様決定 CG・CH。
    /// 'short' への判定は確定扱いで遅延解決の再試行対象から外れる）。
    pub fn videos_set_kind(&self, video_ids: &[String], kind: &str) -> Result<(), DbError> {
        if video_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE videos SET kind = ?2, kind_state = 1
                   WHERE video_id = ?1 AND kind = 'video'",
            )?;
            for id in video_ids {
                stmt.execute(rusqlite::params![id, kind])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 再生中チャンネル解決の第 1 段（FR-12、仕様決定 U）。
    /// `(channel_id, channel_title)` を返す。行なし・channel_id 空文字は
    /// 「未知」として None に揃え、呼び出し側が次段（watch_history）へ進む。
    pub fn video_channel(
        &self,
        video_id: &str,
    ) -> Result<(Option<String>, Option<String>), DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT NULLIF(channel_id, ''), channel_title FROM videos WHERE video_id = ?1",
            )?;
            let mut rows = stmt.query([video_id])?;
            match rows.next()? {
                Some(row) => Ok((row.get(0)?, row.get(1)?)),
                None => Ok((None, None)),
            }
        })
    }

    /// 個別既読（設計書 §3.1 の `mark_read`）。
    pub fn videos_mark_read(&self, video_ids: &[String]) -> Result<(), DbError> {
        if video_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("UPDATE videos SET is_read = 1 WHERE video_id = ?1")?;
            for id in video_ids {
                stmt.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 一括既読。
    pub fn videos_mark_all_read(&self) -> Result<u64, DbError> {
        let conn = self.lock()?;
        let n = conn.execute("UPDATE videos SET is_read = 1 WHERE is_read = 0", [])?;
        Ok(n as u64)
    }

    /// 自動既読（FR-64、仕様決定 CO）。未読（`is_read=0`）の投入済み項目を
    /// 設定に従って既読にし、既読化した件数を返す。
    /// - `played` が真: `watch_history` に行がある項目を既読にする
    ///   （「再生済み」= 再生履歴が残っている項目、とする暫定解釈。
    ///   `completed` の完視聴までは要求しない）
    /// - `days` が 1 以上: 投稿日時（`published_at`。NULL は `first_seen_at`
    ///   にフォールバックする暫定解釈）が N 日経過した項目を既読にする。
    ///   0 以下は無効
    ///
    /// 両ルールとも `ingested=0` のプレースホルダは対象外（一覧に出ないため）。
    pub fn feed_auto_read(&self, played: bool, days: i64) -> Result<u64, DbError> {
        if !played && days <= 0 {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut total = 0u64;
        if played {
            total += tx.execute(
                "UPDATE videos SET is_read = 1
                 WHERE is_read = 0 AND ingested = 1
                   AND video_id IN (SELECT video_id FROM watch_history)",
                [],
            )? as u64;
        }
        if days > 0 {
            total += tx.execute(
                "UPDATE videos SET is_read = 1
                 WHERE is_read = 0 AND ingested = 1
                   AND datetime(COALESCE(published_at, first_seen_at))
                       <= datetime('now', '-' || ?1 || ' days')",
                [days],
            )? as u64;
        }
        tx.commit()?;
        Ok(total)
    }
}

/// 実行する前提で、チャンネルの存在確認はここでは行わない。
/// `reset_unread` が真のとき、既存行（解除済み購読の残骸など）の既読も未読に戻し、
/// 実際に戻した件数を `unread_changed` で返す。
fn ingest_rows(
    tx: &rusqlite::Transaction,
    channel_id: &str,
    entries: &[NewVideo<'_>],
    reset_unread: bool,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<IngestOutcome, DbError> {
    let mut out = IngestOutcome::default();
    {
        let mut insert_stmt = tx.prepare_cached(
            "INSERT INTO videos
               (video_id, channel_id, channel_title, title, thumbnail_url,
                published_at, kind, is_read, ingested, service)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 1, ?8)
             ON CONFLICT (video_id) DO UPDATE SET
               channel_id = excluded.channel_id,
               channel_title = COALESCE(excluded.channel_title, videos.channel_title),
               title = CASE WHEN excluded.title <> '' THEN excluded.title
                            ELSE videos.title END,
               thumbnail_url = COALESCE(excluded.thumbnail_url, videos.thumbnail_url),
               published_at = COALESCE(excluded.published_at, videos.published_at),
               kind = CASE WHEN videos.kind_state = 1 THEN videos.kind
                           ELSE excluded.kind END,
               is_read = 0,
               ingested = 1,
               service = excluded.service
             WHERE videos.ingested = 0",
        )?;
        for v in entries {
            // 新規行は is_read=0・ingested=1 で未読投入。既存行は通常はそのままだが、
            // フィード未確定の行（ingested=0 のプレースホルダ）には RSS 到達の
            // 時点で投稿日・種別を埋めて未読へ戻し ingested=1 に確定する。
            // ingested=1 の行は WHERE で除外して既読状態を保つ（既読→未読への
            // 戻しは初回購読時の reset_unread 経路だけが担う）。
            let service = service_for_video_id(v.video_id);
            let n = insert_stmt.execute(rusqlite::params![
                v.video_id,
                v.channel_id,
                v.channel_title,
                v.title,
                v.thumbnail_url,
                v.published_at,
                v.kind,
                service
            ])?;
            out.inserted += n;
            if n > 0 {
                out.new_video_ids.push(v.video_id.to_string());
            }
        }
    }
    if reset_unread {
        let mut unread_stmt = tx
            .prepare_cached("UPDATE videos SET is_read = 0 WHERE video_id = ?1 AND is_read != 0")?;
        for v in entries {
            out.unread_changed += unread_stmt.execute([v.video_id])?;
        }
    }
    tx.execute(
        "UPDATE channels SET
           last_polled_at = datetime('now'),
           rss_etag = ?2,
           rss_last_modified = ?3
         WHERE channel_id = ?1",
        rusqlite::params![channel_id, etag, last_modified],
    )?;
    Ok(out)
}

fn backfill_ingest_tx(
    tx: &rusqlite::Transaction,
    entries: &[NewVideo<'_>],
) -> Result<usize, DbError> {
    let mut inserted = 0usize;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO videos
           (video_id, channel_id, channel_title, title, thumbnail_url,
            published_at, kind, is_read, ingested, service)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 1, ?8)
         ON CONFLICT (video_id) DO UPDATE SET
           channel_id = excluded.channel_id,
           channel_title = COALESCE(excluded.channel_title, videos.channel_title),
           title = CASE WHEN excluded.title <> '' THEN excluded.title
                        ELSE videos.title END,
           thumbnail_url = COALESCE(excluded.thumbnail_url, videos.thumbnail_url),
           published_at = COALESCE(excluded.published_at, videos.published_at),
           kind = CASE WHEN videos.kind_state = 1 THEN videos.kind
                       ELSE excluded.kind END,
           ingested = 1,
           service = excluded.service
         WHERE videos.ingested = 0",
    )?;
    for v in entries {
        let service = service_for_video_id(v.video_id);
        inserted += stmt.execute(rusqlite::params![
            v.video_id,
            v.channel_id,
            v.channel_title,
            v.title,
            v.thumbnail_url,
            v.published_at,
            v.kind,
            service
        ])?;
    }
    Ok(inserted)
}
