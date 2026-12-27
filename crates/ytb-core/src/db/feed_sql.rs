//! フィード一覧取得用 SQL 文字列の共通組み立て（F-08・FR-96・CORE-OPT-01）。
//!
//! 放送状態別（`feed_list_broadcast_sql_with_desc`、16 分岐）および通常フィード
//! （`feed_list_filtered_sql_with_desc`、8 分岐）で共通する `SELECT` / `FROM` / 絞り込み /
//! `ORDER BY` 句を `concat!` ベースのマクロで部品化し、インデックスヒント
//! （`+v.is_read = 0` や `CROSS JOIN`）、`v.description` 条件付き SELECT、
//! およびバインド順を保持したまま重複を排除する。

/// 放送状態別シーク SQL の対象状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BroadcastQueryState {
    Live,
    Upcoming,
}

macro_rules! sql_channel_filter {
    (false) => {
        ""
    };
    (true) => {
        "v.channel_id = ?7
               AND c.channel_id = ?7
               AND "
    };
}

macro_rules! sql_state_filter {
    (live) => {
        "               AND v.broadcast_state IN ('live', 'upcoming')
               AND v.broadcast_state = 'live'\n"
    };
    (upcoming) => {
        "               AND v.broadcast_state IN ('live', 'upcoming')
               AND v.broadcast_state = 'upcoming'\n"
    };
    (non_live) => {
        "               AND (v.broadcast_state IS NULL OR v.broadcast_state <> 'live')\n"
    };
}

macro_rules! sql_unread_filter {
    (none) => {
        ""
    };
    (plain) => {
        "               AND v.is_read = 0\n"
    };
    (hinted) => {
        // `+v.is_read = 0` の単項 `+` で部分索引 `idx_videos_unread` より
        // `idx_videos_channel_pub` や `idx_videos_feed_broadcast` を確定選択させ、
        // 他チャンネルの未読全件走査と `ANALYZE` 後の `SCAN c` 起因ソートを同時に防ぐ。
        "               AND +v.is_read = 0\n"
    };
}

macro_rules! sql_kind_filter {
    (broadcast) => {
        "               AND (?3 IS NULL
                    OR ?3 IN ('live_now', 'upcoming')
                    OR (?3 = 'live' AND v.kind IN ('live','upcoming','premiere'))
                    OR (?3 NOT IN ('live','live_now','upcoming') AND v.kind = ?3))\n"
    };
    (filtered) => {
        "               AND (?3 IS NULL
                    OR v.kind = ?3
                    OR (?3 = 'live' AND v.kind IN ('live','upcoming','premiere')))\n"
    };
}

macro_rules! sql_days_filter {
    (false) => {
        ""
    };
    (true) => {
        "               AND v.published_at >= ?2\n"
    };
}

macro_rules! sql_desc_col {
    (true) => {
        ", v.description"
    };
    (false) => {
        ""
    };
}

macro_rules! feed_select_sql {
    (
        channel: $channel:tt,
        state: $state:tt,
        unread: $unread:tt,
        days: $days:tt,
        kind: $kind:tt,
        desc: $desc:tt
    ) => {
        concat!(
            "SELECT v.video_id, v.channel_id, v.channel_title, v.title,
                    v.thumbnail_url, v.published_at, v.kind, v.is_read,
                    v.broadcast_state, v.broadcast_start_ms",
            sql_desc_col!($desc),
            "
             FROM videos v
             CROSS JOIN channels c ON c.channel_id = v.channel_id
             WHERE ",
            sql_channel_filter!($channel),
            "v.ingested = 1\n",
            sql_state_filter!($state),
            sql_unread_filter!($unread),
            "               AND v.channel_id NOT IN (SELECT channel_id FROM blocked_channels)
               AND (?1 IS NULL
                    OR (?1 = 0 AND c.category_id IS NULL)
                    OR c.category_id = ?1)\n",
            sql_days_filter!($days),
            sql_kind_filter!($kind),
            "               AND (?4 = 1 OR ?3 = 'short' OR v.kind <> 'short')
               AND (
                    ?6 IS NULL
                    OR (?5 IS NULL AND v.published_at IS NULL AND v.video_id > ?6)
                    OR (?5 IS NOT NULL AND (
                         v.published_at IS NULL
                         OR v.published_at < ?5
                         OR (v.published_at = ?5 AND v.video_id > ?6))))
             ORDER BY v.published_at DESC, v.video_id"
        )
    };
}

macro_rules! feed_select_days_match {
    (
        $has_days:expr,
        channel: $channel:tt,
        state: $state:tt,
        unread: $unread:tt,
        kind: $kind:tt,
        desc: $desc:tt
    ) => {
        if $has_days {
            feed_select_sql!(
                channel: $channel,
                state: $state,
                unread: $unread,
                days: true,
                kind: $kind,
                desc: $desc
            )
        } else {
            feed_select_sql!(
                channel: $channel,
                state: $state,
                unread: $unread,
                days: false,
                kind: $kind,
                desc: $desc
            )
        }
    };
}

/// 放送状態専用の部分索引 `idx_videos_feed_broadcast` を使う 32 分岐 SQL（FR-96・CORE-OPT-01・CORE-OPT-04）。
/// SQLite の部分索引一致をコンパイル時に確定させるため `v.broadcast_state` は
/// `'live'` または `'upcoming'` をリテラルで埋め込む。
/// `has_days == true` のときは `v.published_at >= ?2` を直接埋め込み、インデックスレンジ走査させる。
/// `need_desc == false` のときは `v.description` を SELECT 列から省く。
///
/// バインド順は `feed_list_filtered_sql_with_desc` と同一（?1..=?6、チャンネル指定時 ?7）。
pub(crate) fn feed_list_broadcast_sql_with_desc(
    state: BroadcastQueryState,
    unread_only: bool,
    has_channel_id: bool,
    has_days: bool,
    need_desc: bool,
) -> &'static str {
    match (state, unread_only, has_channel_id, need_desc) {
        (BroadcastQueryState::Live, false, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: live,
            unread: none,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Live, true, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: live,
            unread: hinted,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Live, false, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: live,
            unread: none,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Live, true, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: live,
            unread: hinted,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Upcoming, false, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: upcoming,
            unread: none,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Upcoming, true, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: upcoming,
            unread: hinted,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Upcoming, false, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: upcoming,
            unread: none,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Upcoming, true, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: upcoming,
            unread: hinted,
            kind: broadcast,
            desc: true
        ),
        (BroadcastQueryState::Live, false, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: live,
            unread: none,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Live, true, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: live,
            unread: hinted,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Live, false, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: live,
            unread: none,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Live, true, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: live,
            unread: hinted,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Upcoming, false, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: upcoming,
            unread: none,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Upcoming, true, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: upcoming,
            unread: hinted,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Upcoming, false, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: upcoming,
            unread: none,
            kind: broadcast,
            desc: false
        ),
        (BroadcastQueryState::Upcoming, true, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: upcoming,
            unread: hinted,
            kind: broadcast,
            desc: false
        ),
    }
}

// テストは `feed_list_broadcast_sql_with_desc` を直接参照する

/// `feed_list_filtered` の `(unread_only, has_channel_id, has_days, need_desc)` 16 分岐 SQL を返す（F-08・CORE-OPT-01・CORE-OPT-04）。
/// 全分岐で `ORDER BY v.published_at DESC, v.video_id` を維持しつつ、
/// v24 索引（`idx_videos_feed_pub` / `idx_videos_unread` / `idx_videos_channel_pub`）を
/// 直接走査させて `SCAN v` 素走査と `USE TEMP B-TREE` を排除する。
/// フェーズ 2（非ライブ中走査）として `broadcast_state <> 'live'`（NULL 含む）のみ返す。
///
/// バインド順:
/// - `?1`: `category_id`
/// - `?2`: `days_cutoff`（UTC ISO-8601 `+00:00` 文字列、`has_days == true` のとき使用）
/// - `?3`: `kind`
/// - `?4`: `show_shorts` (`0` / `1`)
/// - `?5`: `cursor.published_at`
/// - `?6`: `cursor.video_id`
/// - `?7`: `channel_id`（`has_channel_id == true` のときのみ）
pub(crate) fn feed_list_filtered_sql_with_desc(
    unread_only: bool,
    has_channel_id: bool,
    has_days: bool,
    need_desc: bool,
) -> &'static str {
    match (unread_only, has_channel_id, need_desc) {
        (false, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: non_live,
            unread: none,
            kind: filtered,
            desc: true
        ),
        (true, false, true) => feed_select_days_match!(
            has_days,
            channel: false,
            state: non_live,
            unread: plain,
            kind: filtered,
            desc: true
        ),
        (false, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: non_live,
            unread: none,
            kind: filtered,
            desc: true
        ),
        (true, true, true) => feed_select_days_match!(
            has_days,
            channel: true,
            state: non_live,
            unread: hinted,
            kind: filtered,
            desc: true
        ),
        (false, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: non_live,
            unread: none,
            kind: filtered,
            desc: false
        ),
        (true, false, false) => feed_select_days_match!(
            has_days,
            channel: false,
            state: non_live,
            unread: plain,
            kind: filtered,
            desc: false
        ),
        (false, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: non_live,
            unread: none,
            kind: filtered,
            desc: false
        ),
        (true, true, false) => feed_select_days_match!(
            has_days,
            channel: true,
            state: non_live,
            unread: hinted,
            kind: filtered,
            desc: false
        ),
    }
}

/// 既存 SQL 文字列の末尾 `ORDER BY` 直前へ `AND v.service = ?7`（チャンネル指定時は `?8`）を挿入する。
/// `filter.service == None` の通常経路では呼び出さないため、既存 `&'static str` 計画へ一切影響しない。
pub(crate) fn feed_sql_with_service(base_sql: &str, has_channel_id: bool) -> String {
    let clause = if has_channel_id {
        "               AND v.service = ?8\n"
    } else {
        "               AND v.service = ?7\n"
    };
    match base_sql.rfind("ORDER BY ") {
        Some(pos) => format!("{}{clause}{}", &base_sql[..pos], &base_sql[pos..]),
        None => base_sql.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn broadcast_and_filtered_sql_range_seek_and_desc_variants() {
        for state in [BroadcastQueryState::Live, BroadcastQueryState::Upcoming] {
            for unread in [false, true] {
                for ch in [false, true] {
                    let sql = feed_list_broadcast_sql_with_desc(state, unread, ch, false, true);
                    assert!(sql.contains(", v.description"));
                    assert!(sql.contains("CROSS JOIN channels c ON c.channel_id = v.channel_id"));
                    assert!(!sql.contains("v.published_at >= ?2"));
                    assert!(!sql.contains("datetime(v.published_at)"));
                    if unread {
                        assert!(sql.contains("AND +v.is_read = 0"));
                    } else {
                        assert!(!sql.contains("is_read = 0"));
                    }

                    let sql_days = feed_list_broadcast_sql_with_desc(state, unread, ch, true, true);
                    assert!(sql_days.contains("AND v.published_at >= ?2"));
                    assert!(!sql_days.contains("?2 IS NULL"));

                    // need_desc == false は ", v.description" の 15 バイトだけ厳密に除いた文字列と一致すること
                    let sql_no_desc =
                        feed_list_broadcast_sql_with_desc(state, unread, ch, false, false);
                    assert_eq!(sql_no_desc, sql.replacen(", v.description", "", 1));
                    assert!(!sql_no_desc.contains("v.description"));
                }
            }
        }

        for unread in [false, true] {
            for ch in [false, true] {
                let sql = feed_list_filtered_sql_with_desc(unread, ch, false, true);
                assert!(sql.contains(", v.description"));
                assert!(sql.contains("CROSS JOIN channels c ON c.channel_id = v.channel_id"));
                assert!(!sql.contains("v.published_at >= ?2"));
                assert!(!sql.contains("datetime(v.published_at)"));
                match (unread, ch) {
                    (true, false) => {
                        assert!(sql.contains("AND v.is_read = 0"));
                        assert!(!sql.contains("+v.is_read = 0"));
                    }
                    (true, true) => assert!(sql.contains("AND +v.is_read = 0")),
                    (false, _) => assert!(!sql.contains("is_read = 0")),
                }

                let sql_days = feed_list_filtered_sql_with_desc(unread, ch, true, true);
                assert!(sql_days.contains("AND v.published_at >= ?2"));
                assert!(!sql_days.contains("?2 IS NULL"));

                let sql_no_desc = feed_list_filtered_sql_with_desc(unread, ch, false, false);
                assert_eq!(sql_no_desc, sql.replacen(", v.description", "", 1));
                assert!(!sql_no_desc.contains("v.description"));
            }
        }
    }

    #[test]
    fn all_48_feed_sql_branches_prepare_in_sqlite() {
        let db = Db::connect_in_memory().expect("in-memory db");
        let conn = db.lock().expect("db lock");

        for has_days in [false, true] {
            for need_desc in [true, false] {
                for state in [BroadcastQueryState::Live, BroadcastQueryState::Upcoming] {
                    for unread in [false, true] {
                        for ch in [false, true] {
                            let sql = feed_list_broadcast_sql_with_desc(
                                state, unread, ch, has_days, need_desc,
                            );
                            conn.prepare(sql).expect("broadcast SQL should prepare");
                            let svc_sql = feed_sql_with_service(sql, ch);
                            assert!(
                                svc_sql.contains(if ch {
                                    "AND v.service = ?8"
                                } else {
                                    "AND v.service = ?7"
                                }),
                                "missing service bind in {svc_sql}"
                            );
                            conn.prepare(&svc_sql)
                                .expect("broadcast service SQL should prepare");
                        }
                    }
                }
                for unread in [false, true] {
                    for ch in [false, true] {
                        let sql = feed_list_filtered_sql_with_desc(unread, ch, has_days, need_desc);
                        conn.prepare(sql).expect("filtered SQL should prepare");
                        let svc_sql = feed_sql_with_service(sql, ch);
                        assert!(
                            svc_sql.contains(if ch {
                                "AND v.service = ?8"
                            } else {
                                "AND v.service = ?7"
                            }),
                            "missing service bind in {svc_sql}"
                        );
                        conn.prepare(&svc_sql)
                            .expect("filtered service SQL should prepare");
                    }
                }
            }
        }
    }
}
