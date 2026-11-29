//! フィード一覧取得用 SQL 文字列の共通組み立て（F-08・FR-96）。
//!
//! 放送状態別（`feed_list_broadcast_sql`、8 分岐）および通常フィード
//! （`feed_list_filtered_sql`、4 分岐）で共通する `SELECT` / `FROM` / 絞り込み /
//! `ORDER BY` 句を `concat!` ベースのマクロで部品化し、インデックスヒント
//! （`+v.is_read = 0` や `CROSS JOIN`）とバインド順を保持したまま重複を排除する。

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

macro_rules! feed_select_sql {
    (
        channel: $channel:tt,
        state: $state:tt,
        unread: $unread:tt,
        kind: $kind:tt
    ) => {
        concat!(
            "SELECT v.video_id, v.channel_id, v.channel_title, v.title,
                    v.thumbnail_url, v.published_at, v.kind, v.is_read,
                    v.broadcast_state, v.broadcast_start_ms, v.description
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
                    OR c.category_id = ?1)
               AND (?2 IS NULL
                    OR datetime(v.published_at) >= datetime('now', '-' || ?2 || ' days'))\n",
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

/// 放送状態専用の部分索引 `idx_videos_feed_broadcast` を使う 4 分岐 SQL（FR-96）。
/// SQLite の部分索引一致をコンパイル時に確定させるため `v.broadcast_state` は
/// `'live'` または `'upcoming'` をリテラルで埋め込む。
///
/// バインド順は `feed_list_filtered_sql` と同一（?1..=?6、チャンネル指定時 ?7）。
pub(crate) fn feed_list_broadcast_sql(
    state: BroadcastQueryState,
    unread_only: bool,
    has_channel_id: bool,
) -> &'static str {
    match (state, unread_only, has_channel_id) {
        (BroadcastQueryState::Live, false, false) => feed_select_sql!(
            channel: false,
            state: live,
            unread: none,
            kind: broadcast
        ),
        (BroadcastQueryState::Live, true, false) => feed_select_sql!(
            channel: false,
            state: live,
            unread: hinted,
            kind: broadcast
        ),
        (BroadcastQueryState::Live, false, true) => feed_select_sql!(
            channel: true,
            state: live,
            unread: none,
            kind: broadcast
        ),
        (BroadcastQueryState::Live, true, true) => feed_select_sql!(
            channel: true,
            state: live,
            unread: hinted,
            kind: broadcast
        ),
        (BroadcastQueryState::Upcoming, false, false) => feed_select_sql!(
            channel: false,
            state: upcoming,
            unread: none,
            kind: broadcast
        ),
        (BroadcastQueryState::Upcoming, true, false) => feed_select_sql!(
            channel: false,
            state: upcoming,
            unread: hinted,
            kind: broadcast
        ),
        (BroadcastQueryState::Upcoming, false, true) => feed_select_sql!(
            channel: true,
            state: upcoming,
            unread: none,
            kind: broadcast
        ),
        (BroadcastQueryState::Upcoming, true, true) => feed_select_sql!(
            channel: true,
            state: upcoming,
            unread: hinted,
            kind: broadcast
        ),
    }
}

/// `feed_list_filtered` の `(unread_only, has_channel_id)` 4 分岐 SQL を返す（F-08）。
/// 全 4 分岐で `ORDER BY v.published_at DESC, v.video_id` を維持しつつ、
/// v24 索引（`idx_videos_feed_pub` / `idx_videos_unread` / `idx_videos_channel_pub`）を
/// 直接走査させて `SCAN v` 素走査と `USE TEMP B-TREE` を排除する。
/// フェーズ 2（非ライブ中走査）として `broadcast_state <> 'live'`（NULL 含む）のみ返す。
///
/// バインド順:
/// - `?1`: `category_id`
/// - `?2`: `days`
/// - `?3`: `kind`
/// - `?4`: `show_shorts` (`0` / `1`)
/// - `?5`: `cursor.published_at`
/// - `?6`: `cursor.video_id`
/// - `?7`: `channel_id`（`has_channel_id == true` のときのみ）
pub(crate) fn feed_list_filtered_sql(unread_only: bool, has_channel_id: bool) -> &'static str {
    match (unread_only, has_channel_id) {
        (false, false) => feed_select_sql!(
            channel: false,
            state: non_live,
            unread: none,
            kind: filtered
        ),
        (true, false) => feed_select_sql!(
            channel: false,
            state: non_live,
            unread: plain,
            kind: filtered
        ),
        (false, true) => feed_select_sql!(
            channel: true,
            state: non_live,
            unread: none,
            kind: filtered
        ),
        (true, true) => feed_select_sql!(
            channel: true,
            state: non_live,
            unread: hinted,
            kind: filtered
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn fnv1a_64(s: &str) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in s.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    #[test]
    fn broadcast_and_filtered_sql_match_original_12_branches_byte_for_byte() {
        let broadcast_cases = [
            (
                BroadcastQueryState::Live,
                false,
                false,
                1491usize,
                0xbcb9_f2b3_97f8_5d98u64,
            ),
            (
                BroadcastQueryState::Live,
                true,
                false,
                1525usize,
                0xf216_3a88_59df_565cu64,
            ),
            (
                BroadcastQueryState::Live,
                false,
                true,
                1565usize,
                0x62db_92e7_fa82_8c2bu64,
            ),
            (
                BroadcastQueryState::Live,
                true,
                true,
                1599usize,
                0x923b_046f_e499_bdabu64,
            ),
            (
                BroadcastQueryState::Upcoming,
                false,
                false,
                1495usize,
                0x686b_8273_142a_3970u64,
            ),
            (
                BroadcastQueryState::Upcoming,
                true,
                false,
                1529usize,
                0x68eb_499d_0b5d_c144u64,
            ),
            (
                BroadcastQueryState::Upcoming,
                false,
                true,
                1569usize,
                0x9c4f_dd51_eebb_13d7u64,
            ),
            (
                BroadcastQueryState::Upcoming,
                true,
                true,
                1603usize,
                0xab34_97d2_7825_49f7u64,
            ),
        ];

        for (state, unread, ch, expected_len, expected_hash) in broadcast_cases {
            let sql = feed_list_broadcast_sql(state, unread, ch);
            assert_eq!(
                sql.len(),
                expected_len,
                "length mismatch for ({state:?}, {unread}, {ch})"
            );
            assert_eq!(
                fnv1a_64(sql),
                expected_hash,
                "FNV-1a mismatch for ({state:?}, {unread}, {ch})"
            );
            assert!(sql.contains("CROSS JOIN channels c ON c.channel_id = v.channel_id"));
            if unread {
                assert!(sql.contains("AND +v.is_read = 0"));
            } else {
                assert!(!sql.contains("is_read = 0"));
            }
        }

        let filtered_cases = [
            (false, false, 1361usize, 0xd8f6_2a53_3907_1375u64),
            (true, false, 1394usize, 0xecbe_04dd_5686_85c2u64),
            (false, true, 1435usize, 0xc309_f000_2969_322eu64),
            (true, true, 1469usize, 0x33eb_82bb_47fb_5beau64),
        ];

        for (unread, ch, expected_len, expected_hash) in filtered_cases {
            let sql = feed_list_filtered_sql(unread, ch);
            assert_eq!(
                sql.len(),
                expected_len,
                "length mismatch for filtered ({unread}, {ch})"
            );
            assert_eq!(
                fnv1a_64(sql),
                expected_hash,
                "FNV-1a mismatch for filtered ({unread}, {ch})"
            );
            assert!(sql.contains("CROSS JOIN channels c ON c.channel_id = v.channel_id"));
            match (unread, ch) {
                (true, false) => {
                    assert!(sql.contains("AND v.is_read = 0"));
                    assert!(!sql.contains("+v.is_read = 0"));
                }
                (true, true) => assert!(sql.contains("AND +v.is_read = 0")),
                (false, _) => assert!(!sql.contains("is_read = 0")),
            }
        }
    }

    #[test]
    fn all_12_feed_sql_branches_prepare_in_sqlite() {
        let db = Db::connect_in_memory().expect("in-memory db");
        let conn = db.lock().expect("db lock");

        for state in [BroadcastQueryState::Live, BroadcastQueryState::Upcoming] {
            for unread in [false, true] {
                for ch in [false, true] {
                    let sql = feed_list_broadcast_sql(state, unread, ch);
                    conn.prepare(sql).expect("broadcast SQL should prepare");
                }
            }
        }
        for unread in [false, true] {
            for ch in [false, true] {
                let sql = feed_list_filtered_sql(unread, ch);
                conn.prepare(sql).expect("filtered SQL should prepare");
            }
        }
    }
}
