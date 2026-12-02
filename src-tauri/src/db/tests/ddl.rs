use crate::db::*;

fn object_exists(conn: &Connection, object_type: &str, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master
            WHERE type = ?1 AND name = ?2 AND sql IS NOT NULL
        )",
        [object_type, name],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        != 0
}

/// マイグレーション適用後に主要テーブルと索引が存在することを確認する。
/// 文書 DDL との照合ではなく、コード内のマイグレーション列だけを正とする。
#[test]
fn migrated_schema_contains_core_objects() {
    let db = Db::connect_in_memory().unwrap();
    let conn = db.lock().unwrap();

    let tables = [
        "settings",
        "watch_history",
        "categories",
        "channels",
        "blocked_channels",
        "videos",
        "filters",
        "favorites",
        "playlists",
        "playlist_items",
        "queue_items",
        "queue_state",
        "live_waits",
        "video_bookmarks",
        "watch_later",
    ];
    let indexes = [
        "idx_history_recent",
        "idx_videos_channel_pub",
        "idx_videos_unread",
        "idx_videos_feed_pub",
        "idx_videos_meta_resolve",
        "idx_videos_broadcast_active",
        "idx_videos_feed_broadcast",
        "idx_queue_state_playlist",
    ];

    let missing_tables: Vec<_> = tables
        .iter()
        .filter(|name| !object_exists(&conn, "table", name))
        .collect();
    let missing_indexes: Vec<_> = indexes
        .iter()
        .filter(|name| !object_exists(&conn, "index", name))
        .collect();

    assert!(
        missing_tables.is_empty() && missing_indexes.is_empty(),
        "マイグレーション後スキーマに不足: tables={missing_tables:?}, indexes={missing_indexes:?}"
    );
}
