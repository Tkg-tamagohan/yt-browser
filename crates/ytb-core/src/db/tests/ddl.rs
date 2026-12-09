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
        "idx_playlist_items_pos",
        "idx_queue_items_video_pos",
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

/// 決定 A / Phase 1A: `init_pragmas()` が WAL・synchronous=NORMAL・temp_store=MEMORY・
/// cache_size=-8000・foreign_keys=ON をファイル接続へ適用することを確認する。
#[test]
fn init_pragmas_applies_expected_tuning() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pragmas.db");
    let db = Db::connect(&db_path).unwrap();
    let conn = db.lock().unwrap();

    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    let synchronous: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    let temp_store: i64 = conn
        .pragma_query_value(None, "temp_store", |row| row.get(0))
        .unwrap();
    let cache_size: i64 = conn
        .pragma_query_value(None, "cache_size", |row| row.get(0))
        .unwrap();
    let foreign_keys: i64 = conn
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .unwrap();

    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(synchronous, 1, "synchronous は NORMAL (=1)");
    assert_eq!(temp_store, 2, "temp_store は MEMORY (=2)");
    assert_eq!(cache_size, -8000, "cache_size は -8000 (約 8 MiB)");
    assert_eq!(foreign_keys, 1, "foreign_keys は ON (=1)");
}

/// Phase 1A: `try_optimize_on_exit()` はロック未取得時に `PRAGMA analysis_limit = 400;
/// PRAGMA optimize;` を実行し、ロック競合時はブロックせずスキップすることを確認する。
#[test]
fn try_optimize_on_exit_runs_when_unlocked_and_skips_when_contended() {
    let db = Db::connect_in_memory().unwrap();
    assert!(
        db.try_optimize_on_exit(),
        "未ロック時は PRAGMA optimize が実行される"
    );
    {
        let conn = db.lock().unwrap();
        let limit: i64 = conn
            .pragma_query_value(None, "analysis_limit", |row| row.get(0))
            .unwrap();
        assert_eq!(limit, 400, "analysis_limit は 400 が設定される");
        // ロック保持中に別参照から呼ぶとブロックせず即座に false でスキップする
        let db_clone = db.clone();
        assert!(
            !db_clone.try_optimize_on_exit(),
            "ロック競合時はブロックせずスキップする"
        );
    }
}
