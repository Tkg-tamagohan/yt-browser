use crate::db::*;
use crate::model::FeedFilter;

/// 購読チャンネルと動画行をまとめて作る補助。`states` は
/// `(video_id, kind, published_at)` の並びで、そのまま `feed_subscribe`
/// の entries に流す（kind_state/meta_checked は規定値 0/0）。
fn seed(db: &Db, states: &[(&str, &str, Option<&str>)]) {
    let entries: Vec<NewVideo> = states
        .iter()
        .map(|(id, kind, at)| NewVideo {
            video_id: id,
            channel_id: "UCchan000000000000001",
            channel_title: "C",
            title: id,
            thumbnail_url: None,
            published_at: *at,
            kind,
        })
        .collect();
    db.feed_subscribe(&SubscribeArgs {
        channel_id: "UCchan000000000000001",
        title: "C",
        thumbnail_url: None,
        category_id: None,
        entries: &entries,
        etag: None,
        last_modified: None,
    })
    .unwrap();
}

fn kind_state(db: &Db, video_id: &str) -> i64 {
    db.lock()
        .unwrap()
        .query_row(
            "SELECT kind_state FROM videos WHERE video_id = ?1",
            [video_id],
            |r| r.get(0),
        )
        .unwrap()
}

fn set_state(db: &Db, video_id: &str, kind_state: i64, meta_checked: i64) {
    db.lock()
        .unwrap()
        .execute(
            "UPDATE videos SET kind_state = ?2, meta_checked = ?3
               WHERE video_id = ?1",
            rusqlite::params![video_id, kind_state, meta_checked],
        )
        .unwrap();
}

/// DB-MR-01: 遅延解決の対象選出（FR-53・FR-56・FR-57・FR-85、仕様決定
/// CD・CG・CH・DJ）。kind 未確定（0）・失敗（2）の行、投稿日時 NULL で
/// メタ応答未試行の行、説明文 NULL の行が対象。全欠落が解決済みの行は
/// 対象外。対象行は欠けている情報の旗
/// （needs_published / needs_kind / needs_desc）を立てて返す。
#[test]
fn meta_resolve_targets_selects_missing_only() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("v_both", "video", None),                              // 未確定 + 日時なし
            ("v_kind", "video", Some("2026-01-01T00:00:00+00:00")), // 未確定のみ
            ("v_pub", "short", None),                               // 確定済み + 日時なし
            ("v_fail", "live", Some("2026-01-01T00:00:00+00:00")),  // 失敗のみ
            ("v_done", "video", Some("2026-01-01T00:00:00+00:00")), // 確定済み + 日時あり
            ("v_checked", "video", None),                           // 確定済み + メタ試行済み
        ],
    );
    set_state(&db, "v_pub", 1, 0); // short 判定で確定済みだが日時は未解決
    set_state(&db, "v_fail", 2, 0);
    set_state(&db, "v_done", 1, 0);
    set_state(&db, "v_checked", 1, 1);
    // 完全解決済みにする行は説明文も埋める（説明欠落は選出対象。FR-85・DJ）
    set_desc(&db, "v_done", Some("説明文"));
    set_desc(&db, "v_checked", Some(""));
    // 旗の確認を絞るため、kind/日時だけが欠けた行には説明文を入れておく
    set_desc(&db, "v_kind", Some("説明文"));
    set_desc(&db, "v_pub", Some("説明文"));
    set_desc(&db, "v_fail", Some("説明文"));

    let targets = db.meta_resolve_targets(50).unwrap();
    let get = |id: &str| targets.iter().find(|t| t.video_id == id);

    // 未確定 + 日時なし + 説明なしは全旗
    let t = get("v_both").expect("v_both は対象");
    assert!(t.needs_published && t.needs_kind && t.needs_desc);
    // 未確定だけの行は needs_kind のみ
    let t = get("v_kind").expect("v_kind は対象");
    assert!(!t.needs_published && t.needs_kind && !t.needs_desc);
    // 確定済み + 日時なし + 未試行は needs_published のみ
    let t = get("v_pub").expect("v_pub は対象");
    assert!(t.needs_published && !t.needs_kind && !t.needs_desc);
    // 失敗行は再試行対象（needs_kind のみ）
    let t = get("v_fail").expect("v_fail は対象");
    assert!(!t.needs_published && t.needs_kind && !t.needs_desc);
    assert_eq!(t.kind, "live");
    // 全欠落が解決済みの行は対象外
    assert!(get("v_done").is_none());
    assert!(get("v_checked").is_none());
}

/// DB-MR-02: 対象選出は新しい行から `limit` 件に頭打ちする
/// （FR-53・FR-57、仕様決定 CD の処理量の上限化）。
#[test]
fn meta_resolve_targets_limit_and_order() {
    let db = Db::connect_in_memory().unwrap();
    let rows: Vec<(&str, &str, Option<&str>)> = (0..5)
        .map(|i| {
            (
                match i {
                    0 => "m0",
                    1 => "m1",
                    2 => "m2",
                    3 => "m3",
                    _ => "m4",
                },
                "video",
                None,
            )
        })
        .collect();
    seed(&db, &rows);
    // first_seen_at をずらして新旧を固定する（m4 が最も新しい）
    {
        let conn = db.lock().unwrap();
        for (i, (id, _, _)) in rows.iter().enumerate() {
            conn.execute(
                "UPDATE videos SET first_seen_at = datetime('2026-01-01 00:00:00', '+' || ?2 || ' hours')
                   WHERE video_id = ?1",
                rusqlite::params![id, i as i64],
            )
            .unwrap();
        }
    }
    let targets = db.meta_resolve_targets(3).unwrap();
    let ids: Vec<&str> = targets.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, vec!["m4", "m3", "m2"]);
}

/// DB-MR-03: 投稿日時の遅延書き戻し（FR-53、仕様決定 CD）。
/// published_at が NULL の行だけを埋め、既存値は上書きしない。
#[test]
fn videos_set_published_at_fills_null_only() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("p_null", "video", None),
            ("p_have", "video", Some("2026-01-01T00:00:00+00:00")),
        ],
    );
    assert!(db
        .videos_set_published_at("p_null", "2026-02-02T03:04:05+00:00")
        .unwrap());
    assert!(!db
        .videos_set_published_at("p_have", "2020-01-01T00:00:00+00:00")
        .unwrap());
    let conn = db.lock().unwrap();
    let got: String = conn
        .query_row(
            "SELECT published_at FROM videos WHERE video_id = 'p_null'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(got, "2026-02-02T03:04:05+00:00");
    let kept: String = conn
        .query_row(
            "SELECT published_at FROM videos WHERE video_id = 'p_have'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "2026-01-01T00:00:00+00:00");
}

/// DB-MR-04: kind の遅延確定の書き戻し（FR-56、仕様決定 CG）。
/// 確定値（'video' 以外）への置き換えと判定済み印を行う。
/// 'short' の行は shorts 判定の結果として kind を維持しつつ確定だけ立てる。
#[test]
fn videos_resolve_kind_updates_and_preserves_short() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("r_v", "video", None),
            ("r_s", "short", None),
            ("r_l", "live", None),
        ],
    );
    set_state(&db, "r_s", 1, 0); // 'short' は判定済みのはずだが復帰パターンも見る

    // 'video' → 'live' は値の置き換え（true）で判定済みへ
    assert!(db.videos_resolve_kind("r_v", "live").unwrap());
    assert_eq!(kind_state(&db, "r_v"), 1);
    {
        let conn = db.lock().unwrap();
        let k: String = conn
            .query_row("SELECT kind FROM videos WHERE video_id = 'r_v'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(k, "live");
    }
    // 'short' の行は kind を維持したまま判定済みに（false: 値は変わらない）
    assert!(!db.videos_resolve_kind("r_s", "live").unwrap());
    {
        let conn = db.lock().unwrap();
        let k: String = conn
            .query_row("SELECT kind FROM videos WHERE video_id = 'r_s'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(k, "short");
    }
    assert_eq!(kind_state(&db, "r_s"), 1);
    // 同値の確定（'live' のまま確定）は false だが判定済みへ進む
    assert!(!db.videos_resolve_kind("r_l", "live").unwrap());
    assert_eq!(kind_state(&db, "r_l"), 1);
}

/// DB-MR-05: kind 判定状態の遷移と失敗行の再選出（FR-57、仕様決定 CH）。
/// 失敗（2）は再試行対象に戻る。確定済み（1）は後から失敗へ降格しない。
#[test]
fn videos_set_kind_state_and_retry_selection() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("s_p", "video", Some("2026-01-01T00:00:00+00:00")),
            ("s_r", "video", Some("2026-01-01T00:00:00+00:00")),
        ],
    );
    // 説明文は解決済みとしておき、kind_state の遷移だけを見る
    // （説明欠落は FR-85・仕様決定 DJ で選出対象になる）
    set_desc(&db, "s_p", Some(""));
    set_desc(&db, "s_r", Some(""));
    // 失敗を記録すると再選出対象になる（kind_state<>1 の選出条件）
    assert!(db.videos_set_kind_state("s_p", 2).unwrap());
    assert!(db
        .meta_resolve_targets(10)
        .unwrap()
        .iter()
        .any(|t| t.video_id == "s_p"));
    // 確定済みへ進めると対象から外れる
    assert!(db.videos_set_kind_state("s_r", 1).unwrap());
    assert!(!db
        .meta_resolve_targets(10)
        .unwrap()
        .iter()
        .any(|t| t.video_id == "s_r"));
    // 確定済みは失敗へ降格しない（別経路で確定した結果を守る）
    assert!(!db.videos_set_kind_state("s_r", 2).unwrap());
    assert_eq!(kind_state(&db, "s_r"), 1);
}

/// DB-MR-06: shorts 判定の書き戻し（仕様決定 V・CG）。
/// `videos_set_kind` は 'video' の行だけを更新し、書き込んだ行を
/// 判定済み（kind_state=1）にして遅延解決の対象から外す。
#[test]
fn videos_set_kind_marks_resolved() {
    let db = Db::connect_in_memory().unwrap();
    seed(&db, &[("k_v", "video", None), ("k_l", "live", None)]);
    db.videos_set_kind(&["k_v".to_string(), "k_l".to_string()], "short")
        .unwrap();
    let conn = db.lock().unwrap();
    let (k, s): (String, i64) = conn
        .query_row(
            "SELECT kind, kind_state FROM videos WHERE video_id = 'k_v'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((k.as_str(), s), ("short", 1));
    let (k, s): (String, i64) = conn
        .query_row(
            "SELECT kind, kind_state FROM videos WHERE video_id = 'k_l'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // 既に 'live' の行は従来どおり上書きしない
    assert_eq!((k.as_str(), s), ("live", 0));
    drop(conn);
    // 'short' 確定行は選出対象から外れる（kind_state=1。投稿日時は
    // まだ欠けているので needs_published のみの対象としては残る）
    let targets = db.meta_resolve_targets(10).unwrap();
    let t = targets.iter().find(|t| t.video_id == "k_v");
    if let Some(t) = t {
        assert!(!t.needs_kind);
    }
}

/// DB-MR-07: v18 マイグレーション（FR-53・FR-56、仕様決定 CG）。
/// kind の CHECK に 'premiere' を追加し、kind_state をバックフィルする:
/// 'short' は確定済み（1）、それ以外は未確定（0）。meta_checked は 0 始まり。
#[test]
fn migrate_v18_adds_premiere_and_kind_state() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (
           version INTEGER PRIMARY KEY,
           applied_at TEXT NOT NULL DEFAULT (datetime('now'))
         );",
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 17) {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    // v17 時点の videos 行を 3 種類仕込む（kind_state/meta_checked はまだ無い）
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCchan000000000000001', 'C')",
        [],
    )
    .unwrap();
    for (id, kind) in [("mv_v", "video"), ("mv_s", "short"), ("mv_l", "live")] {
        conn.execute(
            "INSERT INTO videos
               (video_id, channel_id, title, kind, is_read, ingested)
             VALUES (?1, 'UCchan000000000000001', 't', ?2, 1, 1)",
            rusqlite::params![id, kind],
        )
        .unwrap();
    }
    let v18 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 18)
        .expect("v18 マイグレーション");
    conn.execute_batch(v18.sql).unwrap();
    conn.execute("INSERT INTO schema_migrations (version) VALUES (18)", [])
        .unwrap();

    // バックフィル: 'short' のみ確定済み、'video'/'live' は未確定へ戻す
    let state = |id: &str| -> (String, i64, i64) {
        conn.query_row(
            "SELECT kind, kind_state, meta_checked FROM videos WHERE video_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(state("mv_v"), ("video".to_string(), 0, 0));
    assert_eq!(state("mv_s"), ("short".to_string(), 1, 0));
    assert_eq!(state("mv_l"), ("live".to_string(), 0, 0));
    // 'premiere' が CHECK に追加されている
    conn.execute(
        "INSERT INTO videos
           (video_id, channel_id, title, kind, is_read, ingested)
         VALUES ('mv_p', 'UCchan000000000000001', 't', 'premiere', 1, 1)",
        [],
    )
    .unwrap();
    assert_eq!(state("mv_p").0, "premiere");
    // 値域外は引き続き拒否
    assert!(conn
        .execute(
            "INSERT INTO videos
               (video_id, channel_id, title, kind, is_read, ingested)
             VALUES ('mv_x', 'UCchan000000000000001', 't', 'bogus', 1, 1)",
            [],
        )
        .is_err());
}

/// DB-MR-08: フィードの種別フィルタ 'live' は放送系の傘として
/// live / upcoming / premiere をまとめて拾う（FR-56、仕様決定 CG の暫定解釈）。
#[test]
fn feed_filter_live_covers_broadcast_kinds() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("f_v", "video", Some("2026-01-01T00:00:00+00:00")),
            ("f_s", "short", Some("2026-01-01T00:00:00+00:00")),
            ("f_l", "live", Some("2026-01-01T00:00:00+00:00")),
            ("f_u", "upcoming", Some("2026-01-01T00:00:00+00:00")),
            ("f_p", "premiere", Some("2026-01-01T00:00:00+00:00")),
        ],
    );
    let filter = FeedFilter {
        unread_only: false,
        category_id: None,
        days: None,
        kind: Some("live".to_string()),
        cursor: None,
        channel_id: None,
        service: None,
    };
    let mut ids: Vec<String> = db
        .feed_list_filtered(&filter, true, FEED_LIST_LIMIT, |_| true)
        .unwrap()
        .into_iter()
        .map(|i| i.video_id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["f_l", "f_p", "f_u"]);
    // 'video' 明示選択は従来どおり 'video' のみ
    let filter = FeedFilter {
        kind: Some("video".to_string()),
        ..filter
    };
    let ids: Vec<String> = db
        .feed_list_filtered(&filter, true, FEED_LIST_LIMIT, |_| true)
        .unwrap()
        .into_iter()
        .map(|i| i.video_id)
        .collect();
    assert_eq!(ids, vec!["f_v"]);
}

/// 説明列の有無だけを変える補助。`set_state` が kind_state /
/// meta_checked を触るのに対し、こちらは description のみ書き換える。
fn set_desc(db: &Db, video_id: &str, desc: Option<&str>) {
    db.lock()
        .unwrap()
        .execute(
            "UPDATE videos SET description = ?2 WHERE video_id = ?1",
            rusqlite::params![video_id, desc],
        )
        .unwrap();
}

/// DB-MR-09: 遅延解決の対象選出に説明文の欠落を加える
/// （FR-85、仕様決定 DJ）。description が NULL の行は他の欠落が
/// 無くても選出され needs_desc が立つ。空文字は解決済み・説明なし
/// なので対象外。既存値を持つ行も対象外。
#[test]
fn meta_resolve_targets_selects_missing_desc() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            // 確定済み + 日時あり + 説明なし → needs_desc のみで選出
            ("d_null", "short", Some("2026-01-01T00:00:00+00:00")),
            // 確定済み + 日時あり + 説明あり → 対象外
            ("d_have", "short", Some("2026-01-01T00:00:00+00:00")),
            // 確定済み + 日時あり + 説明解決済み（空文字）→ 対象外
            ("d_empty", "short", Some("2026-01-01T00:00:00+00:00")),
            // 未確定 + 説明なし → needs_kind と needs_desc が両立
            ("d_both", "video", Some("2026-01-01T00:00:00+00:00")),
        ],
    );
    set_state(&db, "d_null", 1, 1);
    set_state(&db, "d_have", 1, 1);
    set_state(&db, "d_empty", 1, 1);
    set_desc(&db, "d_have", Some("既存の説明文"));
    set_desc(&db, "d_empty", Some(""));

    let targets = db.meta_resolve_targets(50).unwrap();
    let get = |id: &str| targets.iter().find(|t| t.video_id == id);

    let t = get("d_null").expect("d_null は説明欠落で対象");
    assert!(t.needs_desc && !t.needs_kind && !t.needs_published);
    let t = get("d_both").expect("d_both は kind 未確定で対象");
    assert!(t.needs_desc && t.needs_kind);
    // 説明あり・空文字（解決済み・説明なし）は対象外
    assert!(get("d_have").is_none());
    assert!(get("d_empty").is_none());
}

/// DB-MR-10: 説明文の遅延書き戻し（FR-85、仕様決定 DJ）。
/// description が NULL の行だけを埋め、既存値は上書きしない。
/// 応答が説明文を持たない（空文字）場合も書き込んで解決済みにし、
/// 以降の選出対象から外す。
#[test]
fn videos_set_description_fills_null_only() {
    let db = Db::connect_in_memory().unwrap();
    seed(&db, &[("s_null", "video", None), ("s_have", "video", None)]);
    set_desc(&db, "s_have", Some("既存の説明文"));

    // NULL の行は書き込める（true）。2 行目の既存値は上書きしない（false）
    assert!(db.videos_set_description("s_null", "新しい説明").unwrap());
    assert!(!db.videos_set_description("s_have", "上書きしない").unwrap());
    let conn = db.lock().unwrap();
    let got: String = conn
        .query_row(
            "SELECT description FROM videos WHERE video_id = 's_null'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(got, "新しい説明");
    let kept: String = conn
        .query_row(
            "SELECT description FROM videos WHERE video_id = 's_have'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "既存の説明文");
    // 空文字の書き込みも成功し、説明なしを確定する
    drop(conn);
    seed(&db, &[("s_empty", "video", None)]);
    assert!(db.videos_set_description("s_empty", "").unwrap());
    let conn = db.lock().unwrap();
    let v: String = conn
        .query_row(
            "SELECT description FROM videos WHERE video_id = 's_empty'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v, "");
    drop(conn);
    // 空文字は解決済み扱い（description IS NULL の選出条件を外れ、
    // kind 未確定で選ばれても needs_desc は立たない）
    let t = db
        .meta_resolve_targets(50)
        .unwrap()
        .into_iter()
        .find(|t| t.video_id == "s_empty")
        .expect("kind 未確定の行自体は対象");
    assert!(!t.needs_desc && t.needs_kind);
}

/// DB-MR-11: v22 マイグレーション（FR-85、仕様決定 DJ）。
/// videos に description 列が追加され、既存行は NULL（未解決）になり
/// 遅延解決の対象に加わる。説明列は `feed_list_filtered` の一覧取得で
/// 一緒に取れる（video_desc 評価の材料）。
#[test]
fn migrate_v22_adds_description_column() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (
           version INTEGER PRIMARY KEY,
           applied_at TEXT NOT NULL DEFAULT (datetime('now'))
         );",
    )
    .unwrap();
    for m in migrations::MIGRATIONS.iter().filter(|m| m.version < 22) {
        conn.execute_batch(m.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO channels (channel_id, title) VALUES ('UCchan000000000000001', 'C')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO videos
           (video_id, channel_id, title, kind, is_read, ingested, kind_state)
         VALUES ('m_v', 'UCchan000000000000001', 't', 'video', 1, 1, 1)",
        [],
    )
    .unwrap();
    let v22 = migrations::MIGRATIONS
        .iter()
        .find(|m| m.version == 22)
        .expect("v22 マイグレーション");
    conn.execute_batch(v22.sql).unwrap();
    conn.execute("INSERT INTO schema_migrations (version) VALUES (22)", [])
        .unwrap();

    // 既存行の description は NULL（未解決）
    let desc: Option<String> = conn
        .query_row(
            "SELECT description FROM videos WHERE video_id = 'm_v'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(desc, None);
    // 選出側（Db 経由）でも説明欠落行が needs_desc で対象になる
    // （この行は kind_state=1 済みだが published_at も NULL なので
    //   needs_published も立つ）
    let db = Db {
        conn: Arc::new(Mutex::new(conn)),
        read_conn: Arc::new(Mutex::new(None)),
        path: Arc::new(None),
        history_suppressed: Arc::new(Mutex::new(HashSet::new())),
        import_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        settings_cache: Arc::new(RwLock::new(HashMap::new())),
        secret_protector: default_secret_protector(),
    };
    let t = db
        .meta_resolve_targets(10)
        .unwrap()
        .into_iter()
        .find(|t| t.video_id == "m_v")
        .expect("説明欠落行は対象");
    assert!(t.needs_desc);
    // 書き込みと読み出しができ、現行スキーマ移行後の一覧行は説明文を保持して返す
    // （video_desc 評価で説明文を参照する前提）
    db.videos_set_description("m_v", "説明文").unwrap();
    {
        let conn = db.lock().unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version > 22) {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version) VALUES (?1)",
                [m.version],
            )
            .unwrap();
        }
    }
    let items = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    let it = items
        .iter()
        .find(|i| i.video_id == "m_v")
        .expect("一覧に m_v が出る");
    assert_eq!(it.description.as_deref(), Some("説明文"));
}

/// CORE-OPT-05: `videos_resolve_meta_batch` の単一 SELECT + 単一 UPDATE 化で
/// ガード 1（short 保護）・ガード 4（premiere 保護 / ended->live 補完）・
/// 単調時刻ガード（`broadcast_checked_at_ms <= now_ms`）・NULL-only 保護・`changed` 件数が
/// すべて保たれることを検証する。
#[test]
fn videos_resolve_meta_batch_guards_1_to_4_and_changed_count() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("b_short", "short", Some("2026-01-01T00:00:00+00:00")),
            ("b_prem", "premiere", Some("2026-01-01T00:00:00+00:00")),
            ("b_up", "upcoming", None),
            ("b_mono", "video", None),
        ],
    );
    set_desc(&db, "b_short", Some("既存short説明"));
    set_desc(&db, "b_prem", Some("既存prem説明"));
    // b_mono には未来の broadcast_checked_at_ms を設定して単調時刻ガードを発動させる
    db.videos_apply_broadcast_refresh("b_mono", None, Some("live"), Some(5_000), 10_000, false)
        .unwrap();

    let params = [
        // ガード 1: short は live で上書きされない（既存 pub/desc あり -> changed = false）
        ResolveMetaParams {
            video_id: "b_short",
            needs_published: true,
            published_at: Some("2026-02-02T00:00:00+00:00"),
            needs_desc: true,
            description: "上書きされない",
            needs_kind: true,
            resolved_kind: Some("live"),
            broadcast_state: None,
            broadcast_start_ms: None,
            now_ms: 1_000,
        },
        // ガード 4: premiere は live で上書きされない（ended でも premiere 維持。broadcast_state 変化あり -> changed = true）
        ResolveMetaParams {
            video_id: "b_prem",
            needs_published: false,
            published_at: None,
            needs_desc: false,
            description: "",
            needs_kind: true,
            resolved_kind: Some("live"),
            broadcast_state: Some("ended"),
            broadcast_start_ms: None,
            now_ms: 1_000,
        },
        // ガード 4 補完: upcoming + ended -> kind='live' へ遷移 + published_at/desc 補完 -> changed = true
        ResolveMetaParams {
            video_id: "b_up",
            needs_published: true,
            published_at: Some("2026-03-03T00:00:00+00:00"),
            needs_desc: true,
            description: "配信アーカイブ",
            needs_kind: false,
            resolved_kind: None,
            broadcast_state: Some("ended"),
            broadcast_start_ms: None,
            now_ms: 1_000,
        },
        // 単調時刻ガード: now_ms=5_000 < checked=10_000 なので broadcast_* は維持し、NULL の published_at/desc は埋める -> changed = true
        ResolveMetaParams {
            video_id: "b_mono",
            needs_published: true,
            published_at: Some("2026-04-04T00:00:00+00:00"),
            needs_desc: true,
            description: "モノトニック確認",
            needs_kind: false,
            resolved_kind: None,
            broadcast_state: Some("ended"),
            broadcast_start_ms: None,
            now_ms: 5_000,
        },
    ];

    let changed = db.videos_resolve_meta_batch(&params).unwrap();
    assert_eq!(changed, 3);

    struct MetaRow {
        kind: String,
        kind_state: i64,
        meta_checked: i64,
        published_at: Option<String>,
        description: Option<String>,
        broadcast_state: Option<String>,
        broadcast_start_ms: Option<i64>,
        broadcast_checked_at_ms: Option<i64>,
    }
    let conn = db.lock().unwrap();
    let row = |id: &str| -> MetaRow {
        conn.query_row(
            "SELECT kind, kind_state, meta_checked, published_at, description,
                    broadcast_state, broadcast_start_ms, broadcast_checked_at_ms
               FROM videos WHERE video_id = ?1",
            [id],
            |r| {
                Ok(MetaRow {
                    kind: r.get(0)?,
                    kind_state: r.get(1)?,
                    meta_checked: r.get(2)?,
                    published_at: r.get(3)?,
                    description: r.get(4)?,
                    broadcast_state: r.get(5)?,
                    broadcast_start_ms: r.get(6)?,
                    broadcast_checked_at_ms: r.get(7)?,
                })
            },
        )
        .unwrap()
    };

    let r_short = row("b_short");
    assert_eq!(r_short.kind, "short");
    assert_eq!(r_short.kind_state, 1);
    assert_eq!(r_short.meta_checked, 1);
    assert_eq!(
        r_short.published_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    assert_eq!(r_short.description.as_deref(), Some("既存short説明"));

    let r_prem = row("b_prem");
    assert_eq!(r_prem.kind, "premiere");
    assert_eq!(r_prem.kind_state, 1);
    assert_eq!(r_prem.broadcast_state.as_deref(), Some("ended"));

    let r_up = row("b_up");
    assert_eq!(r_up.kind, "live");
    assert_eq!(r_up.kind_state, 1);
    assert_eq!(
        r_up.published_at.as_deref(),
        Some("2026-03-03T00:00:00+00:00")
    );
    assert_eq!(r_up.description.as_deref(), Some("配信アーカイブ"));
    assert_eq!(r_up.broadcast_state.as_deref(), Some("ended"));

    let r_mono = row("b_mono");
    assert_eq!(r_mono.kind, "video");
    assert_eq!(
        r_mono.published_at.as_deref(),
        Some("2026-04-04T00:00:00+00:00")
    );
    assert_eq!(r_mono.description.as_deref(), Some("モノトニック確認"));
    assert_eq!(r_mono.broadcast_state.as_deref(), Some("live"));
    assert_eq!(r_mono.broadcast_start_ms, Some(5_000));
    assert_eq!(r_mono.broadcast_checked_at_ms, Some(10_000));
}

/// CORE-OPT-05: `videos_apply_broadcast_refresh_batch` と `videos_apply_shorts_batch`、
/// および `channels_mark_polled_batch`（購読解除済み 0 行返却）の契約を検証する。
#[test]
fn batch_broadcast_refresh_shorts_and_channels_mark_polled() {
    let db = Db::connect_in_memory().unwrap();
    seed(
        &db,
        &[
            ("br_up", "upcoming", None),
            ("br_pr", "premiere", None),
            ("br_touch", "live", None),
            ("sh_new", "video", None),
            ("sh_already", "short", None),
            ("sh_not", "video", None),
            ("sh_fail", "video", None),
        ],
    );
    set_state(&db, "sh_already", 0, 0);
    db.videos_apply_broadcast_refresh("br_touch", None, Some("live"), Some(1_000), 1_000, false)
        .unwrap();

    // 1) videos_apply_broadcast_refresh_batch
    let updates = [
        ("br_up", None, Some("ended"), None),
        ("br_pr", Some("live"), Some("ended"), None),
    ];
    let changed = db
        .videos_apply_broadcast_refresh_batch(&updates, &["br_touch"], 2_000, false)
        .unwrap();
    assert_eq!(changed, 2);

    {
        let conn = db.lock().unwrap();
        let (k_up, st_up): (String, Option<String>) = conn
            .query_row(
                "SELECT kind, broadcast_state FROM videos WHERE video_id = 'br_up'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((k_up.as_str(), st_up.as_deref()), ("live", Some("ended")));

        let (k_pr, st_pr): (String, Option<String>) = conn
            .query_row(
                "SELECT kind, broadcast_state FROM videos WHERE video_id = 'br_pr'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (k_pr.as_str(), st_pr.as_deref()),
            ("premiere", Some("ended"))
        );

        let (st_t, chk_t): (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT broadcast_state, broadcast_checked_at_ms FROM videos WHERE video_id = 'br_touch'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((st_t.as_deref(), chk_t), (Some("live"), Some(2_000)));
    }

    // 2) videos_apply_shorts_batch
    let sh_changed = db
        .videos_apply_shorts_batch(
            &["sh_new".to_string(), "sh_already".to_string()],
            &["sh_not".to_string()],
            &["sh_fail".to_string()],
        )
        .unwrap();
    // sh_new のみ video -> short へ変化（sh_already は既に short のため 0 カウント）
    assert_eq!(sh_changed, 1);
    assert_eq!(kind_state(&db, "sh_new"), 1);
    assert_eq!(kind_state(&db, "sh_already"), 1);
    assert_eq!(kind_state(&db, "sh_not"), 1);
    assert_eq!(kind_state(&db, "sh_fail"), 2);

    // 確定済み行は failed_ids に含まれても降格しない
    assert_eq!(
        db.videos_apply_shorts_batch(&[], &[], &["sh_not".to_string()])
            .unwrap(),
        0
    );
    assert_eq!(kind_state(&db, "sh_not"), 1);

    // 3) channels_mark_polled_batch: 存在チャンネルは true、購読解除済みは false
    let ch_alive = "UCchbatch00000000000001";
    let ch_gone = "UCchbatch00000000000002";
    for ch in [ch_alive, ch_gone] {
        db.feed_subscribe(&SubscribeArgs {
            channel_id: ch,
            title: ch,
            thumbnail_url: None,
            category_id: None,
            entries: &[],
            etag: None,
            last_modified: None,
        })
        .unwrap();
    }
    db.channel_delete(ch_gone).unwrap();

    let res = db
        .channels_mark_polled_batch(&[ch_alive.to_string(), ch_gone.to_string()])
        .unwrap();
    assert_eq!(
        res,
        vec![(ch_alive.to_string(), true), (ch_gone.to_string(), false)]
    );
    assert!(db
        .channel_get(ch_alive)
        .unwrap()
        .unwrap()
        .last_polled_at
        .is_some());
}

/// Twitch メディア ID（`tw:*`）は YouTube 専用 `MetaResolver` の遅延解決および放送再確認対象から除外される。
#[test]
fn meta_resolve_and_broadcast_refresh_exclude_twitch_ids() {
    let db = Db::connect_in_memory().unwrap();
    let now_ms = 1_760_000_000_000i64;
    seed(
        &db,
        &[
            ("tw:live:shroud", "video", None),
            ("tw:vod:123456789", "video", None),
            ("tw:clip:FunSlug-1", "video", None),
            ("dQw4w9WgXcQ", "video", None),
        ],
    );
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE videos
                SET ingested = 1, broadcast_state = 'live', broadcast_checked_at_ms = 0
              WHERE video_id = 'tw:live:shroud'",
            [],
        )
        .unwrap();
    }

    let targets = db.meta_resolve_targets(50).unwrap();
    let ids: Vec<&str> = targets.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, vec!["dQw4w9WgXcQ"]);

    assert!(db
        .broadcast_refresh_targets(now_ms, true, 10)
        .unwrap()
        .is_empty());
    assert_eq!(db.next_broadcast_refresh_delay_ms(now_ms).unwrap(), None);
}
