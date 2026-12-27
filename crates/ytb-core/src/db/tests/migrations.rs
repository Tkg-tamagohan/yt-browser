use crate::db::*;

/// 指定バージョン以下までのマイグレーションを適用したインメモリ DB 接続を開く。
fn open_migrated_up_to(max_version: u32) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (
           version INTEGER PRIMARY KEY,
           applied_at TEXT NOT NULL DEFAULT (datetime('now'))
         );",
    )
    .unwrap();
    for m in migrations::MIGRATIONS
        .iter()
        .filter(|m| m.version <= max_version)
    {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    conn
}

#[test]
fn migrate_applies_all_and_is_idempotent() {
    let db = Db::connect_in_memory().unwrap();
    let v = db.schema_version().unwrap();
    assert_eq!(v, migrations::MIGRATIONS.last().unwrap().version);
    // 2 回目の migrate は何も適用しない
    db.migrate().unwrap();
    assert_eq!(db.schema_version().unwrap(), v);
}

#[test]
fn reopen_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    {
        let db = Db::connect(&path).unwrap();
        db.setting_set("persist", "yes").unwrap();
    }
    let db = Db::connect(&path).unwrap();
    assert_eq!(db.setting_get("persist").unwrap().as_deref(), Some("yes"));
}

/// v4 マイグレーション: UC プレフィックスなしで保存された channel_id の修復。
/// v3 スキーマまで適用した DB に UC 無しのデータを埋めてから v4 を適用する。
#[test]
fn migrate_v4_normalizes_uc_less_channel_ids() {
    let conn = open_migrated_up_to(3);
    // UC 無しの購読・ブロック・動画・履歴と、UC 付きの重複チャンネルを仕込む。
    // 旧行はカテゴリ・古い購読日時を持つ（衝突統合で引き継がれるべき値）
    conn.execute("INSERT INTO categories (id, name) VALUES (7, 'tech')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO channels (channel_id, title, category_id, subscribed_at)
         VALUES ('XuqSBlHAE6Xw-yeJA0Tunw', 'LTT', 7, '2025-01-01 00:00:00')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels (channel_id, title, subscribed_at)
         VALUES ('UCXuqSBlHAE6Xw-yeJA0Tunw', 'LTT-uc', '2026-10-01 00:00:00')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('shortOnlyChannel000001', 'OnlyOld')",
        [],
    )
    .unwrap();
    // 先頭が UC で始まる 22 文字の旧形式 id（NOT LIKE 判定では取りこぼされる）
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title)
         VALUES ('v1', 'XuqSBlHAE6Xw-yeJA0Tunw', 'V1'),
                ('v2', 'UCXuqSBlHAE6Xw-yeJA0Tunw', 'V2'),
                ('v3', 'UCzzzzzzzzzzzzzzzzzzzz', 'V3')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blocked_channels (channel_id, title) VALUES ('badChannelX00000000000', 'B')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blocked_channels (channel_id, title) VALUES ('ucBlockedChannel000000', 'B2')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO watch_history (video_id, title, channel_id)
         VALUES ('v1', 'V1', 'XuqSBlHAE6Xw-yeJA0Tunw')",
        [],
    )
    .unwrap();
    let db = Db {
        conn: Arc::new(Mutex::new(conn)),
        read_conn: Arc::new(Mutex::new(None)),
        path: Arc::new(None),
        history_suppressed: Arc::new(Mutex::new(HashSet::new())),
        import_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        settings_cache: Arc::new(RwLock::new(HashMap::new())),
        secret_protector: default_secret_protector(),
    };
    db.migrate().unwrap();

    // UC 付きが既にあるチャンネルは UC 無し行が消え、
    // カテゴリと最古の購読日時は UC 付き行へ引き継がれる
    assert!(db.channel_get("XuqSBlHAE6Xw-yeJA0Tunw").unwrap().is_none());
    let merged = db.channel_get("UCXuqSBlHAE6Xw-yeJA0Tunw").unwrap().unwrap();
    assert_eq!(merged.category_id, Some(7));
    assert_eq!(merged.subscribed_at, "2025-01-01 00:00:00");
    // UC 付きが無いチャンネルはリネームされる
    assert!(db
        .channel_get("UCshortOnlyChannel000001")
        .unwrap()
        .is_some());
    // UC 始まりの 22 文字旧 id も正規化される
    assert!(db
        .channel_get("UCUCzzzzzzzzzzzzzzzzzzzz")
        .unwrap()
        .is_none()); // v3 は channels 行を持たないので videos 側だけ
    let conn = db.lock().unwrap();
    let v3_channel: String = conn
        .query_row(
            "SELECT channel_id FROM videos WHERE video_id = 'v3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v3_channel, "UCUCzzzzzzzzzzzzzzzzzzzz");
    // blocked_channels は 22 文字の旧 id が UC 付きに正規化される
    for (raw, expected) in [
        ("badChannelX00000000000", "UCbadChannelX00000000000"),
        ("ucBlockedChannel000000", "UCucBlockedChannel000000"),
    ] {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM blocked_channels WHERE channel_id = ?1",
                [expected],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{raw} の正規化先が無い");
    }
    // videos / watch_history / blocked_channels も UC 付きに揃う
    let stale: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM channels WHERE length(channel_id) = 22)
                  + (SELECT COUNT(*) FROM videos WHERE length(channel_id) = 22)
                  + (SELECT COUNT(*) FROM blocked_channels WHERE length(channel_id) = 22)
                  + (SELECT COUNT(*) FROM watch_history WHERE length(channel_id) = 22)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale, 0);
    drop(conn);
    // v4 自体も冪等（再適用は schema_migrations で抑止される）
    db.migrate().unwrap();
}

/// v9 マイグレーション: raw_json ラッパの内側から item_id を復元し、
/// バックフィル由来の重複を最古行だけ残して掃除する。
#[test]
fn migrate_v9_backfills_item_id_and_dedups() {
    let conn = open_migrated_up_to(8);
    // v8 までの DB を模す: 同じイベントが再保存された重複行を含める
    let ins = |raw: &str| {
        conn.execute(
            "INSERT INTO chat_logs
               (video_id, posted_at_usec, kind, message, raw_json)
             VALUES ('v1', 1, 'text', 'm', ?1)",
            [raw],
        )
        .unwrap();
    };
    ins(r#"{"liveChatTextMessageRenderer":{"id":"item-1"}}"#);
    ins(r#"{"liveChatTextMessageRenderer":{"id":"item-1"}}"#);
    // 削除イベントはラッパなしのフラット形（deleted_to_event が
    // 内側オブジェクトをそのまま raw_json に保存する）
    ins(r#"{"targetItemId":"t-9","deletedStateMessage":{"runs":[{"text":"deleted"}]}}"#);
    ins("{}"); // id を持たない行は NULL のまま
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 9) {
        conn.execute_batch(m.sql).unwrap();
    }
    let mut stmt = conn
        .prepare("SELECT item_id, COUNT(*) FROM chat_logs GROUP BY item_id ORDER BY item_id")
        .unwrap();
    let rows: Vec<(Option<String>, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // 重複は最古の 1 行に掃除され、del: 合成 ID も復元される
    assert_eq!(
        rows,
        vec![
            (None, 1),
            (Some("del:t-9".to_string()), 1),
            (Some("item-1".to_string()), 1),
        ]
    );
    // 一意索引が効いている（復元された item_id と同じ値は再投入できない）
    assert!(conn
        .execute(
            "INSERT INTO chat_logs
               (video_id, posted_at_usec, kind, message, raw_json, item_id)
             VALUES ('v1', 2, 'text', 'm2', '{}', 'item-1')",
            [],
        )
        .is_err());
}

/// v7 マイグレーション: ingested のバックフィルは投稿日を持つ行のみ 1 にする。
/// v6 状態の DB に「投稿日ありのフィード行」と「投稿日なしの行」
/// （日付を欠いたフィード行とライブラリ由来プレースホルダは区別不能）を
/// 仕込んでから v7 を適用する。
#[test]
fn migrate_v7_backfills_ingested_by_provenance() {
    let conn = open_migrated_up_to(6);
    // 既存行はすべてフィード由来と確定できるため一律 1。
    // フィード由来であり得ない行（お気に入り・プレイリスト参照のある
    // 日付なし行、チャンネルなしの日付なし行＝この PR の開発ビルドで
    // 作られたプレースホルダに限る）だけが 0 に戻る
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCfeedchan00000000001', 'CH')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title, published_at, is_read)
         VALUES ('dated_ref', 'UCfeedchan00000000001', 'DR', '2026-10-01T00:00:00+00:00', 1),
                ('dated_unref', 'UCfeedchan00000000001', 'DU', '2026-10-01T00:00:00+00:00', 0),
                ('undated_ref', 'UCfeedchan00000000001', 'UR', NULL, 1),
                ('undated_unref', 'UCfeedchan00000000001', 'UU', NULL, 1),
                ('undated_noch', '', 'UN', NULL, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO favorites (video_id) VALUES ('dated_ref'), ('undated_ref')",
        [],
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 7) {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    let mut stmt = conn
        .prepare("SELECT video_id, ingested FROM videos ORDER BY video_id")
        .unwrap();
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            ("dated_ref".to_string(), 1),
            ("dated_unref".to_string(), 1),
            ("undated_noch".to_string(), 0),
            // 参照のある日付なし行はプレースホルダ（開発ビルド由来）として 0
            ("undated_ref".to_string(), 0),
            // 未参照の日付なし行はリリース済み DB ではフィード由来しか
            // あり得ないため 1 に保持する
            ("undated_unref".to_string(), 1)
        ]
    );
}

/// v8: この PR の開発途中の 3 状態版 v7 が書き込んだ ingested=2 行を
/// 投入済みに昇格する（リリース済み DB では空操作）。
#[test]
fn migrate_v8_promotes_intermediate_state2() {
    // v7 までを適用した状態（3 状態版 v7 を通った開発 DB を模す）
    let conn = open_migrated_up_to(7);
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCfeedchan00000000001', 'CH')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title, published_at, is_read, ingested)
         VALUES ('dev_state2', 'UCfeedchan00000000001', 'S2', NULL, 1, 2),
                ('normal', 'UCfeedchan00000000001', 'N1', '2026-10-01T00:00:00+00:00', 1, 1),
                ('placeholder', 'UCfeedchan00000000001', 'P0', NULL, 1, 0)",
        [],
    )
    .unwrap();
    // 3 状態版の v7 を既に適用済みとした DB に v8 だけを後追い適用する
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 8) {
        conn.execute_batch(m.sql).unwrap();
    }
    let mut stmt = conn
        .prepare("SELECT video_id, ingested FROM videos ORDER BY video_id")
        .unwrap();
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            ("dev_state2".to_string(), 1),
            ("normal".to_string(), 1),
            ("placeholder".to_string(), 0)
        ]
    );
}

/// v12 マイグレーション: chat_logs と FTS 周辺オブジェクトをすべて DROP し、
/// 既存の履歴データごと破棄する（仕様決定 AV）。他テーブルには触れない。
#[test]
fn migrate_v12_drops_chat_logs() {
    let conn = open_migrated_up_to(11);
    // v11 状態では chat_logs が存在し、データを書き込める
    conn.execute(
        "INSERT INTO chat_logs
           (video_id, posted_at_usec, kind, message, raw_json, item_id)
         VALUES ('v1', 1, 'text', 'hello', '{}', 'item-1')",
        [],
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 12) {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    // 本体・FTS 仮想テーブルとその shadow テーブル・トリガー・索引を
    // 含め、chat* 由来のスキーマオブジェクトが残らない
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'chat%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    // 無関係のテーブルは残る
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'watch_history'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

/// v21 マイグレーション: filters.kind の CHECK に 'highlight' を追加する。
/// v20 スキーマの既存行を保持したまま、新値域の行を受理し、
/// 値域外の kind は従来どおり拒否する（FR-69、仕様決定 CT）。
#[test]
fn migrate_v21_extends_filters_kind_check() {
    let conn = open_migrated_up_to(20);
    // v20 時点の値域の行を仕込む
    conn.execute(
        "INSERT INTO filters (target, kind, pattern)
         VALUES ('chat_text', 'literal', '売れ筋'),
                ('chat_author', 'regex', 'spam')",
        [],
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version == 21) {
        conn.execute_batch(m.sql).unwrap();
    }
    // 既存行はそのまま残る
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM filters", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2);
    // 新値域 'highlight' を受理する
    assert!(conn
        .execute(
            "INSERT INTO filters (target, kind, pattern)
             VALUES ('chat_text', 'highlight', '初見')",
            [],
        )
        .is_ok());
    // 値域外の kind は従来どおり拒否する
    assert!(conn
        .execute(
            "INSERT INTO filters (target, kind, pattern)
             VALUES ('chat_text', 'bogus', 'x')",
            [],
        )
        .is_err());
}

/// v23 マイグレーション: meta_resolve_targets 向け部分インデックス
/// `idx_videos_meta_resolve` が作成される。
#[test]
fn migrate_v23_creates_meta_resolve_index() {
    let db = Db::connect_in_memory().unwrap();
    assert!(db.schema_version().unwrap() >= 23);
    let conn = db.lock().unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'idx_videos_meta_resolve'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

/// DB-LD-35: v23 からの v24 マイグレーションによる `watch_history` チャンネル
/// バックフィルと、フィード最適化索引（`idx_videos_unread`・`idx_videos_feed_pub`・
/// `idx_videos_channel_pub`）の作成、および最新スキーマ版 24 を検証する
/// （仕様決定 DY、F-08）。設計書 §8 DDL との完全一致は `ddl_matches_design_section8`
/// が併せて検証する。
#[test]
fn migrate_v24_backfills_watch_history_and_updates_feed_indexes() {
    let mut conn = open_migrated_up_to(23);

    // v23 時点の videos とチャンネル欠損 watch_history を仕込む
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, channel_title, title, kind, ingested)
         VALUES ('backfill001', 'UCbackfill00000000000001', '補完CH-1', '動画1', 'video', 1),
                ('keepexist01', 'UCbackfill00000000000002', '補完CH-2', '動画2', 'video', 1),
                ('emptych0001', '', NULL, '空CH動画', 'video', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO watch_history (video_id, title, channel_id, channel_title)
         VALUES ('backfill001', '動画1', NULL, NULL),
                ('keepexist01', '動画2', 'UCexisting00000000000001', ''),
                ('emptych0001', '空CH動画', NULL, NULL),
                ('unmatched01', '未一致動画', NULL, NULL)",
        [],
    )
    .unwrap();

    // v24 を単一トランザクションで適用する
    let v24 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 24)
        .expect("v24 マイグレーションが存在すること");
    {
        let tx = conn.transaction().unwrap();
        tx.execute_batch(v24.sql).unwrap();
        tx.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [v24.version],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let get_ch = |id: &str| -> (Option<String>, Option<String>) {
        conn.query_row(
            "SELECT channel_id, channel_title FROM watch_history WHERE video_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    // NULL 行は videos から補完される
    assert_eq!(
        get_ch("backfill001"),
        (
            Some("UCbackfill00000000000001".to_string()),
            Some("補完CH-1".to_string())
        )
    );
    // 既存の非空 channel_id は保持し、空の channel_title のみ videos から補完する
    assert_eq!(
        get_ch("keepexist01"),
        (
            Some("UCexisting00000000000001".to_string()),
            Some("補完CH-2".to_string())
        )
    );
    // videos.channel_id が空の行や videos に無い行は NULL のまま（空文字へ汚さない）
    assert_eq!(get_ch("emptych0001"), (None, None));
    assert_eq!(get_ch("unmatched01"), (None, None));

    // v24 の 3 索引が期待通りの定義で作成されている
    for (idx_name, expected_fragment) in [
        ("idx_videos_unread", "WHERE is_read = 0"),
        ("idx_videos_feed_pub", "WHERE ingested = 1"),
        (
            "idx_videos_channel_pub",
            "(channel_id, published_at DESC, video_id)",
        ),
    ] {
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [idx_name],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sql.contains(expected_fragment),
            "索引 {idx_name} に `{expected_fragment}` が無い: {sql}"
        );
    }

    // 新規接続時の最新スキーマバージョンが 25 以上になる（v25 の詳細は migrate_v25_* で検証）
    let fresh = Db::connect_in_memory().unwrap();
    assert!(fresh.schema_version().unwrap() >= 24);
}

/// DB-LD-38: v24 からの v25 マイグレーション（FR-96、仕様決定 EB）。
/// broadcast_state / broadcast_start_ms / broadcast_checked_at_ms 列と
/// 部分索引 2 本の作成、および直近 14 日 upcoming・直近 24 時間 live/premiere のみ
/// kind_state=0 へ戻る（ingested=0・short・古い行・published_at=NULL 境界）を検証する。
#[test]
fn migrate_v25_adds_broadcast_columns_and_selective_backfill() {
    let mut conn = open_migrated_up_to(24);

    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title, published_at, kind, ingested, kind_state, first_seen_at)
         VALUES
           ('up_recent14', 'UC1', '予定直近', NULL, 'upcoming', 1, 1, datetime('now', '-5 days')),
           ('up_old15___', 'UC1', '予定古い', datetime('now', '-20 days'), 'upcoming', 1, 1, datetime('now', '-20 days')),
           ('live_rec24_', 'UC1', 'ライブ直近', datetime('now', '-2 hours'), 'live', 1, 1, datetime('now', '-2 hours')),
           ('prem_rec24_', 'UC1', 'プレミア直近', NULL, 'premiere', 1, 1, datetime('now', '-12 hours')),
           ('live_old25_', 'UC1', 'ライブ古い', datetime('now', '-2 days'), 'live', 1, 1, datetime('now', '-2 days')),
           ('un_ingest__', 'UC1', '未投入', datetime('now', '-1 hours'), 'upcoming', 0, 1, datetime('now', '-1 hours')),
           ('short_keep_', 'UC1', 'ショート', datetime('now', '-1 hours'), 'short', 1, 1, datetime('now', '-1 hours'))",
        [],
    )
    .unwrap();

    let v25 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 25)
        .expect("v25 マイグレーションが存在すること");
    {
        let tx = conn.transaction().unwrap();
        tx.execute_batch(v25.sql).unwrap();
        tx.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [v25.version],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let state_of = |id: &str| -> (i64, Option<String>) {
        conn.query_row(
            "SELECT kind_state, broadcast_state FROM videos WHERE video_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(state_of("up_recent14"), (0, None));
    assert_eq!(state_of("up_old15___"), (1, None));
    assert_eq!(state_of("live_rec24_"), (0, None));
    assert_eq!(state_of("prem_rec24_"), (0, None));
    assert_eq!(state_of("live_old25_"), (1, None));
    assert_eq!(state_of("un_ingest__"), (1, None));
    assert_eq!(state_of("short_keep_"), (1, None));

    // broadcast_state の CHECK 制約が有効
    assert!(conn
        .execute(
            "UPDATE videos SET broadcast_state = 'bogus' WHERE video_id = 'live_rec24_'",
            [],
        )
        .is_err());

    // 部分索引 2 本が作成されている
    for idx in ["idx_videos_broadcast_active", "idx_videos_feed_broadcast"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "{idx} が存在すること");
    }

    let fresh = Db::connect_in_memory().unwrap();
    assert!(fresh.schema_version().unwrap() >= 25);
}

/// DB-LD-44: v25 からの v26 マイグレーション（FR-101、仕様決定 EG）。
/// `playlists` へ `source_list_id` と `synced_at` 列が追加され、既存行は NULL で保持されること、
/// 新列への読み書きと `fresh.schema_version() == 26` を検証する。
#[test]
fn migrate_v26_adds_playlist_sync_columns() {
    let mut conn = open_migrated_up_to(25);

    conn.execute(
        "INSERT INTO playlists (name, sort_order) VALUES ('既存リスト', 0)",
        [],
    )
    .unwrap();

    let v26 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 26)
        .expect("v26 マイグレーションが存在すること");
    {
        let tx = conn.transaction().unwrap();
        tx.execute_batch(v26.sql).unwrap();
        tx.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [v26.version],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let (existing_src, existing_synced): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT source_list_id, synced_at FROM playlists WHERE name = '既存リスト'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(existing_src, None);
    assert_eq!(existing_synced, None);

    conn.execute(
        "INSERT INTO playlists (name, sort_order, source_list_id, synced_at)
         VALUES ('同期リスト', 1, 'PLv26test_01', '2026-05-01T00:00:00+00:00')",
        [],
    )
    .unwrap();
    let (src, synced): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT source_list_id, synced_at FROM playlists WHERE name = '同期リスト'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(src.as_deref(), Some("PLv26test_01"));
    assert_eq!(synced.as_deref(), Some("2026-05-01T00:00:00+00:00"));

    let fresh = Db::connect_in_memory().unwrap();
    assert!(fresh.schema_version().unwrap() >= 26);
}

/// Track E (E-1 + E-7): v26 からの v27 マイグレーション。
/// `idx_playlist_items_pos` と `idx_queue_items_video_pos` が作成され、
/// `EXPLAIN QUERY PLAN` で両インデックスが利用されることを検証する。
#[test]
fn migrate_v27_adds_playlist_and_queue_indexes_and_uses_them_in_query_plans() {
    let mut conn = open_migrated_up_to(26);

    let v27 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 27)
        .expect("v27 マイグレーションが存在すること");
    {
        let tx = conn.transaction().unwrap();
        tx.execute_batch(v27.sql).unwrap();
        tx.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [v27.version],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    for idx in ["idx_playlist_items_pos", "idx_queue_items_video_pos"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "{idx} が存在すること");
    }

    let explain_details = |c: &Connection, sql: &str| -> Vec<String> {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            out.push(row.get::<_, String>(3).unwrap());
        }
        out
    };

    // E-1: playlist_items_page と playlist_reorder の両クエリで idx_playlist_items_pos が使われ、
    // TEMP B-TREE ソートが発生しないこと
    let page_plan = explain_details(
        &conn,
        "SELECT i.position, i.video_id, v.title, NULLIF(v.channel_id, ''),
                v.channel_title, v.thumbnail_url, v.published_at
         FROM playlist_items i JOIN videos v ON v.video_id = i.video_id
         WHERE i.playlist_id = 1 AND (NULL IS NULL OR i.position > NULL)
         ORDER BY i.position, i.rowid
         LIMIT 50",
    );
    assert!(
        page_plan
            .iter()
            .any(|d| d.contains("idx_playlist_items_pos")),
        "playlist_items_page の計画に idx_playlist_items_pos が含まれること: {page_plan:?}"
    );
    assert!(
        !page_plan.iter().any(|d| d.contains("TEMP B-TREE")),
        "playlist_items_page で TEMP B-TREE が発生しないこと: {page_plan:?}"
    );

    let reorder_plan = explain_details(
        &conn,
        "SELECT video_id FROM playlist_items WHERE playlist_id = 1 ORDER BY position",
    );
    assert!(
        reorder_plan
            .iter()
            .any(|d| d.contains("idx_playlist_items_pos")),
        "playlist_reorder の計画に idx_playlist_items_pos が含まれること: {reorder_plan:?}"
    );
    assert!(
        !reorder_plan.iter().any(|d| d.contains("TEMP B-TREE")),
        "playlist_reorder で TEMP B-TREE が発生しないこと: {reorder_plan:?}"
    );

    // E-7: history_upsert / history_update_progress の queue_items 補完サブクエリで
    // idx_queue_items_video_pos が使われ、全表走査・TEMP B-TREE が発生しないこと
    let queue_plan = explain_details(
        &conn,
        "SELECT NULLIF(channel_title, '') FROM queue_items
         WHERE video_id = 'vid00000001' AND channel_title IS NOT NULL AND channel_title <> ''
         ORDER BY position LIMIT 1",
    );
    assert!(
        queue_plan
            .iter()
            .any(|d| d.contains("idx_queue_items_video_pos")),
        "queue_items 補完クエリの計画に idx_queue_items_video_pos が含まれること: {queue_plan:?}"
    );
    assert!(
        !queue_plan
            .iter()
            .any(|d| d.contains("SCAN queue_items") || d.contains("TEMP B-TREE")),
        "queue_items 補完クエリで全表走査や TEMP B-TREE が発生しないこと: {queue_plan:?}"
    );

    let fresh = Db::connect_in_memory().unwrap();
    assert!(fresh.schema_version().unwrap() >= 27);
}

/// CORE-OPT-04: v27 -> v28 マイグレーションで既存の非 UTC・スペース区切り・Z・小数秒付き
/// `videos.published_at` がすべて `YYYY-MM-DDTHH:MM:SS+00:00` へ正規化されることを検証する。
#[test]
fn v28_normalizes_videos_published_at_to_utc() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (
           version INTEGER PRIMARY KEY,
           applied_at TEXT NOT NULL DEFAULT (datetime('now'))
         );",
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version < 28) {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCv28test00000000000001', 'CH')",
        [],
    )
    .unwrap();
    let cases = [
        ("v28_spc0001", Some("2026-10-01 00:00:00")),
        ("v28_zulu001", Some("2026-10-01T00:00:00Z")),
        ("v28_lowz001", Some("2026-10-01T00:00:00z")),
        ("v28_jst0001", Some("2026-10-01T09:00:00+09:00")),
        ("v28_pdt0001", Some("2026-09-30T17:00:00-07:00")),
        ("v28_ms00001", Some("2026-10-01T00:00:00.987Z")),
        ("v28_utc0001", Some("2026-10-01T00:00:00+00:00")),
        ("v28_null001", None),
        ("v28_bad0001", Some("not-a-timestamp")),
    ];
    for (vid, pub_at) in cases {
        conn.execute(
            "INSERT INTO videos
               (video_id, channel_id, channel_title, title, published_at, kind, is_read, ingested)
             VALUES (?1, 'UCv28test00000000000001', 'CH', ?1, ?2, 'video', 0, 1)",
            rusqlite::params![vid, pub_at],
        )
        .unwrap();
    }

    let v28 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 28)
        .unwrap();
    conn.execute_batch(v28.sql).unwrap();

    let get_pub = |vid: &str| -> Option<String> {
        conn.query_row(
            "SELECT published_at FROM videos WHERE video_id = ?1",
            [vid],
            |r| r.get(0),
        )
        .unwrap()
    };
    for vid in [
        "v28_spc0001",
        "v28_zulu001",
        "v28_lowz001",
        "v28_jst0001",
        "v28_pdt0001",
        "v28_ms00001",
        "v28_utc0001",
    ] {
        assert_eq!(
            get_pub(vid).as_deref(),
            Some("2026-10-01T00:00:00+00:00"),
            "{vid} が UTC 正規化されること"
        );
    }
    assert_eq!(get_pub("v28_null001"), None);
    assert_eq!(
        get_pub("v28_bad0001"),
        None,
        "解釈不能な published_at は NULL 化され days / DESC 比較を汚染しないこと"
    );

    let fresh = Db::connect_in_memory().unwrap();
    assert!(fresh.schema_version().unwrap() >= 28);
}

#[test]
fn migrate_v29_to_v30_adds_service_handle_and_backfills_twitch() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 29) {
        conn.execute_batch(m.sql).unwrap();
    }

    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCv30yt00000000000000001', 'YT CH')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('tw:u:37402112', 'Shroud')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title, kind, ingested)
         VALUES ('ytv30vid001', 'UCv30yt00000000000000001', 'YT Vid', 'video', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO videos (video_id, channel_id, title, kind, ingested)
         VALUES ('tw:vod:998877', 'tw:u:37402112', 'TW VOD', 'video', 1)",
        [],
    )
    .unwrap();

    for m in migrations::MIGRATIONS.iter().filter(|m| m.version >= 30) {
        conn.execute_batch(m.sql).unwrap();
    }

    let yt_ch: (String, Option<String>) = conn
        .query_row(
            "SELECT service, handle FROM channels WHERE channel_id = 'UCv30yt00000000000000001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(yt_ch, ("youtube".to_string(), None));

    let tw_ch: (String, Option<String>) = conn
        .query_row(
            "SELECT service, handle FROM channels WHERE channel_id = 'tw:u:37402112'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(tw_ch, ("twitch".to_string(), None));

    let yt_vid_svc: String = conn
        .query_row(
            "SELECT service FROM videos WHERE video_id = 'ytv30vid001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(yt_vid_svc, "youtube");

    let tw_vid_svc: String = conn
        .query_row(
            "SELECT service FROM videos WHERE video_id = 'tw:vod:998877'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tw_vid_svc, "twitch");

    let idx_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_channels_service', 'idx_videos_service')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 2);
}
