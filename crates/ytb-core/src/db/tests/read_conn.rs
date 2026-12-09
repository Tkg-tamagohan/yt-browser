use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use super::{mk_video, subscribe_with};
use crate::db::*;
use crate::model::FeedFilter;

/// RC-01: ファイル接続の `read_conn` PRAGMA 設定・書き込み拒否（`query_only = ON`）と
/// インメモリ接続での `read_conn = None` フォールバックを検証する（Issue #242）。
#[test]
fn read_conn_pragmas_and_in_memory_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc01.db");
    let db = Db::connect(&path).unwrap();

    // ファイル接続は read_conn が開き、規定 PRAGMA が適用されている
    {
        let guard = db.read_conn.lock().unwrap();
        let rconn = guard.as_ref().expect("ファイル接続は read_conn を持つ");
        let query_only: i64 = rconn
            .pragma_query_value(None, "query_only", |r| r.get(0))
            .unwrap();
        let temp_store: i64 = rconn
            .pragma_query_value(None, "temp_store", |r| r.get(0))
            .unwrap();
        let cache_size: i64 = rconn
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        let busy_timeout: i64 = rconn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(query_only, 1, "query_only = ON");
        assert_eq!(temp_store, 2, "temp_store = MEMORY");
        assert_eq!(cache_size, -4000, "cache_size = -4000");
        assert_eq!(busy_timeout, 5000, "busy_timeout = 5000");

        // 読み取り専用接続では書き込み SQL が拒否される
        let write_err = rconn.execute(
            "INSERT INTO settings (key, value) VALUES ('ro.test', '1')",
            [],
        );
        assert!(write_err.is_err(), "read_conn 上の書き込みは失敗すべき");
    }

    // インメモリ接続は read_conn = None で conn へフォールバックし、書き込み後の値を取得できる
    let mem = Db::connect_in_memory().unwrap();
    assert!(
        mem.read_conn.lock().unwrap().is_none(),
        "インメモリ接続は read_conn = None"
    );
    mem.setting_set("mem.key", "mem.val").unwrap();
    assert_eq!(
        mem.setting_get("mem.key").unwrap().as_deref(),
        Some("mem.val")
    );
}

/// RC-02: 書き込み接続 `conn` のロックを保持している間も、別スレッドからの純粋読み取りが
/// `read_conn` 経由でブロックされずに完了できることを検証する（Issue #242）。
#[test]
fn read_conn_unblocked_while_write_conn_held() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc02.db");
    let db = Db::connect(&path).unwrap();

    subscribe_with(
        &db,
        "UCrc020000000000000001",
        "RC02 CH",
        None,
        &[mk_video(
            "rc02vid0001",
            "UCrc020000000000000001",
            Some("2026-10-01 00:00:00"),
            "video",
        )],
    );
    db.history_upsert("rc02vid0001").unwrap();
    db.setting_set("rc02.key", "ok").unwrap();
    db.blocked_add("UCblk00000000000000001", "Blocked").unwrap();

    let lock_acquired = Arc::new(Barrier::new(2));
    let read_finished = Arc::new(Barrier::new(2));

    let db_r = db.clone();
    let b1 = Arc::clone(&lock_acquired);
    let b2 = Arc::clone(&read_finished);
    let reader = std::thread::spawn(move || {
        // メインスレッドが write conn ロックを保持した状態で開始する
        b1.wait();
        let feed = db_r
            .feed_list_filtered(&FeedFilter::default(), true, 50, |_| true)
            .unwrap();
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0].video_id, "rc02vid0001");

        let hist = db_r.history_list(None, None, 50).unwrap();
        assert_eq!(hist.items.len(), 1);
        assert_eq!(hist.items[0].video_id, "rc02vid0001");

        assert_eq!(db_r.setting_get("rc02.key").unwrap().as_deref(), Some("ok"));
        assert!(db_r
            .blocked_ids()
            .unwrap()
            .contains("UCblk00000000000000001"));
        // 書き込みロック解放前に全読み取りが完了したことを通知する
        b2.wait();
    });

    {
        let _write_guard = db.lock().unwrap();
        lock_acquired.wait();
        // write_guard を保持したまま reader の完了を待つ（conn に依存していればここでデッドロックする）
        read_finished.wait();
    }
    reader.join().unwrap();
}

/// RC-03: ファイル接続での並行読み書き（書き込みスレッド群 + 読み取りスレッド群）が
/// エラーなく完了し、最終コミットが `read_conn` から参照できることを検証する。
#[test]
fn concurrent_reads_and_writes_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc03.db");
    let db = Db::connect(&path).unwrap();

    subscribe_with(
        &db,
        "UCrc030000000000000001",
        "RC03 CH",
        None,
        &[mk_video(
            "rc03init001",
            "UCrc030000000000000001",
            Some("2026-10-01 00:00:00"),
            "video",
        )],
    );

    const WRITERS: usize = 2;
    const READERS: usize = 3;
    const ITERS: usize = 40;
    let start = Arc::new(Barrier::new(WRITERS + READERS));
    let done = Arc::new(AtomicBool::new(false));

    let mut writer_handles = Vec::new();
    for w in 0..WRITERS {
        let db_w = db.clone();
        let b = Arc::clone(&start);
        writer_handles.push(std::thread::spawn(move || {
            b.wait();
            for i in 0..ITERS {
                let vid = format!("rc03w{w}i{i:04}");
                db_w.setting_set(&format!("k.{w}.{i}"), "v").unwrap();
                db_w.history_upsert(&vid).unwrap();
                db_w.feed_ingest(
                    "UCrc030000000000000001",
                    &[mk_video(
                        &vid,
                        "UCrc030000000000000001",
                        Some("2026-10-02 00:00:00"),
                        "video",
                    )],
                    None,
                    None,
                )
                .unwrap();
            }
        }));
    }

    let mut reader_handles = Vec::new();
    for _ in 0..READERS {
        let db_r = db.clone();
        let b = Arc::clone(&start);
        let d = Arc::clone(&done);
        reader_handles.push(std::thread::spawn(move || {
            b.wait();
            let mut reads = 0usize;
            while !d.load(Ordering::Acquire) || reads < 20 {
                let _ = db_r
                    .feed_list_filtered(&FeedFilter::default(), true, 50, |_| true)
                    .unwrap();
                let _ = db_r.history_list(None, None, 50).unwrap();
                let _ = db_r.channel_list().unwrap();
                let _ = db_r.library_search("rc03", 50).unwrap();
                reads += 1;
            }
        }));
    }

    for h in writer_handles {
        h.join().unwrap();
    }
    done.store(true, Ordering::Release);
    for h in reader_handles {
        h.join().unwrap();
    }

    // 全書き込み完了後の件数が read_conn から観測できる
    let hist = db.history_list(None, None, 200).unwrap();
    assert_eq!(hist.items.len(), WRITERS * ITERS);
}

/// RC-04: `VACUUM` 実行中の並行読み取りがロック競合・デッドロックせずに完了し、
/// `VACUUM` 後に `read_conn` が自動再接続されて引き続き利用できることを検証する。
#[test]
fn concurrent_reads_during_vacuum_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc04.db");
    let db = Db::connect(&path).unwrap();

    for i in 0..50 {
        db.setting_set(&format!("vac.key.{i}"), &"x".repeat(256))
            .unwrap();
    }
    db.history_upsert("rc04vid0001").unwrap();

    const READERS: usize = 3;
    let start = Arc::new(Barrier::new(READERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    let mut readers = Vec::new();
    for _ in 0..READERS {
        let db_r = db.clone();
        let b = Arc::clone(&start);
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            b.wait();
            let mut reads = 0usize;
            while !d.load(Ordering::Acquire) || reads < 10 {
                assert_eq!(
                    db_r.setting_get("vac.key.0").unwrap().as_deref(),
                    Some("x".repeat(256).as_str())
                );
                let hist = db_r.history_list(None, None, 50).unwrap();
                assert_eq!(hist.items.len(), 1);
                assert!(db_r.db_size().unwrap().bytes > 0);
                reads += 1;
            }
        }));
    }

    start.wait();
    for _ in 0..5 {
        db.db_vacuum().unwrap();
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }

    // VACUUM 後に read_conn が再オープンされ query_only = ON が維持されている
    let guard = db.read_conn.lock().unwrap();
    let rconn = guard
        .as_ref()
        .expect("VACUUM 後に read_conn が再オープンされている");
    let query_only: i64 = rconn
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap();
    assert_eq!(query_only, 1);
}

/// RC-05: `import_dump` 実行中の並行読み取りがエラー・デッドロックなく完了し、
/// `import_epoch` の更新と `read_conn` の再接続・最新データ反映が行われることを検証する。
#[test]
fn concurrent_reads_during_import_dump_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc05.db");
    let db = Db::connect(&path).unwrap();

    db.setting_set("theme", "dark").unwrap();
    let pl_before = db.playlist_create("Before").unwrap();
    assert!(pl_before.id > 0);

    // 復元用ダンプを別インメモリ DB から生成する
    let src = Db::connect_in_memory().unwrap();
    src.setting_set("theme", "light").unwrap();
    let pl_after = src.playlist_create("After").unwrap();
    src.playlist_add(
        pl_after.id,
        &crate::model::VideoRef {
            video_id: "rc05vid0001".to_string(),
            title: "Imported Video".to_string(),
            channel_id: Some("UCrc050000000000000001".to_string()),
            channel_title: Some("RC05 CH".to_string()),
            thumbnail_url: None,
        },
    )
    .unwrap();
    let dump = src.export_dump().unwrap();

    const READERS: usize = 3;
    let start = Arc::new(Barrier::new(READERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    let mut readers = Vec::new();
    for _ in 0..READERS {
        let db_r = db.clone();
        let b = Arc::clone(&start);
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            b.wait();
            let mut reads = 0usize;
            while !d.load(Ordering::Acquire) || reads < 10 {
                let _ = db_r.playlist_list().unwrap();
                let _ = db_r.channel_list().unwrap();
                let theme = db_r.setting_get("theme").unwrap();
                assert!(matches!(theme.as_deref(), Some("dark" | "light")));
                reads += 1;
            }
        }));
    }

    start.wait();
    let epoch_before = db.import_epoch.load(Ordering::Acquire);
    for _ in 0..5 {
        db.import_dump(&dump).unwrap();
    }
    let epoch_after = db.import_epoch.load(Ordering::Acquire);
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }

    assert_eq!(epoch_after, epoch_before + 5);
    assert_eq!(db.setting_get("theme").unwrap().as_deref(), Some("light"));
    let lists = db.playlist_list().unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].name, "After");
    assert_eq!(lists[0].item_count, 1);

    // import_dump 後も read_conn が再オープンされている
    let guard = db.read_conn.lock().unwrap();
    let rconn = guard
        .as_ref()
        .expect("import_dump 後に read_conn が再オープンされている");
    let query_only: i64 = rconn
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap();
    assert_eq!(query_only, 1);
}

/// RC-06: `read_conn` が `None`（再オープン失敗相当）でも `with_read_conn` が
/// デッドロックせずに `conn` へフォールバックして読み取りを継続できることを検証する。
#[test]
fn read_conn_none_falls_back_to_write_conn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc06.db");
    let db = Db::connect(&path).unwrap();
    db.setting_set("fallback.key", "fallback.val").unwrap();

    // 再オープン失敗を模擬して read_conn を閉じる
    *db.read_conn.lock().unwrap() = None;

    assert_eq!(
        db.setting_get("fallback.key").unwrap().as_deref(),
        Some("fallback.val")
    );
    assert!(db.schema_version().unwrap() > 0);
}

/// RC-08: `feed_list_filtered` が単一 WAL スナップショット（`with_read_tx`）上でフェーズ 1・2 を
/// 実行し、フェーズ 1 の最中に別接続（`conn`）で `broadcast_state` が `live` → `ended` へ
/// 遷移・コミットされても同一 `video_id` が重複返却されないことを検証する（PR #251 レビュー指摘 1）。
#[test]
fn feed_list_filtered_snapshot_isolation_prevents_duplicates_on_live_transition() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc08.db");
    let db = Db::connect(&path).unwrap();

    subscribe_with(
        &db,
        "UCrc080000000000000001",
        "RC08 CH",
        None,
        &[mk_video(
            "rc08vid0001",
            "UCrc080000000000000001",
            Some("2026-10-01 00:00:00"),
            "live",
        )],
    );
    // 初期状態をライブ中（broadcast_state = 'live'）にする
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE videos SET broadcast_state = 'live' WHERE video_id = 'rc08vid0001'",
            [],
        )
        .unwrap();
    }

    let transitioned = AtomicBool::new(false);
    let db_writer = db.clone();
    let items = db
        .feed_list_filtered(&FeedFilter::default(), true, 50, |item| {
            // フェーズ 1（Live）で動画が読まれた直後に、書き込み接続 conn 側で終了（ended）へ遷移コミットする
            if item.video_id == "rc08vid0001" && !transitioned.swap(true, Ordering::AcqRel) {
                let conn = db_writer.lock().unwrap();
                conn.execute(
                    "UPDATE videos SET broadcast_state = 'ended' WHERE video_id = 'rc08vid0001'",
                    [],
                )
                .unwrap();
            }
            true
        })
        .unwrap();

    assert!(
        transitioned.load(Ordering::Acquire),
        "フェーズ 1 内で broadcast_state 遷移が実行されたこと"
    );
    let count = items
        .iter()
        .filter(|it| it.video_id == "rc08vid0001")
        .count();
    assert_eq!(
        count, 1,
        "同一スナップショットのためフェーズ 2 で同一 video_id が重複返却されないこと"
    );
}

/// RC-09: `history_stats` が単一 WAL スナップショット（`with_read_tx`）上で 3 クエリを実行し、
/// 並行書き込み中も `total_sec` / `entry_count` と `by_day` 合計が常に一致することを検証する（PR #251 レビュー指摘 1）。
#[test]
fn history_stats_snapshot_consistency_under_concurrent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc09.db");
    let db = Db::connect(&path).unwrap();

    const READERS: usize = 2;
    let start = Arc::new(Barrier::new(READERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    let mut readers = Vec::new();
    for _ in 0..READERS {
        let db_r = db.clone();
        let b = Arc::clone(&start);
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            b.wait();
            let mut reads = 0usize;
            while !d.load(Ordering::Acquire) || reads < 20 {
                let stats = db_r.history_stats().unwrap();
                let day_sec: i64 = stats.by_day.iter().map(|d| d.total_sec).sum();
                let day_cnt: i64 = stats.by_day.iter().map(|d| d.entry_count).sum();
                assert_eq!(
                    stats.total_sec, day_sec,
                    "total_sec と by_day 合計が一致すること"
                );
                assert_eq!(
                    stats.entry_count, day_cnt,
                    "entry_count と by_day 件数合計が一致すること"
                );
                reads += 1;
            }
        }));
    }

    start.wait();
    for i in 0..50 {
        let vid = format!("rc09vid{i:04}");
        db.history_upsert(&vid).unwrap();
        db.history_update_progress(&vid, "RC09 Video", (30 + i) as f64, Some(120), false)
            .unwrap();
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }
}

/// RC-10 (Track E / E-5): `export_dump` が `with_read_tx` により書き込みロック保持中もブロックせず、
/// 単一 WAL スナップショット上でテーブル間の一貫した状態を並行読み取りできることを検証する。
#[test]
fn export_dump_reads_consistent_snapshot_concurrently_without_blocking_on_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rc10.db");
    let db = Db::connect(&path).unwrap();

    db.setting_set("rc10.phase", "0").unwrap();
    let pl = db.playlist_create("RC10 List").unwrap();
    db.playlist_add(
        pl.id,
        &crate::model::VideoRef {
            video_id: "rc10vid0000".to_string(),
            title: "Init Video".to_string(),
            channel_id: Some("UCrc100000000000000001".to_string()),
            channel_title: Some("RC10 CH".to_string()),
            thumbnail_url: None,
        },
    )
    .unwrap();

    // 1. 書き込み側が conn ロックと未コミットトランザクションを保持している間でも、
    //    export_dump は read_conn 経由でブロックせずに直前コミット済みスナップショットを読める
    {
        let mut wconn = db.lock().unwrap();
        let tx = wconn.transaction().unwrap();
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('rc10.phase', 'uncommitted')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO playlists (name, sort_order) VALUES ('Uncommitted', 99)",
            [],
        )
        .unwrap();

        let db_r = db.clone();
        let dump = std::thread::spawn(move || db_r.export_dump().unwrap())
            .join()
            .unwrap();
        assert_eq!(
            dump.settings
                .iter()
                .find(|s| s.key == "rc10.phase")
                .map(|s| s.value.as_str()),
            Some("0"),
            "未コミットの書き込みが export_dump に漏れないこと"
        );
        assert_eq!(dump.playlists.len(), 1);
        assert_eq!(dump.playlists[0].items.len(), 1);
        tx.rollback().unwrap();
    }

    // 2. 並行書き込みと並行 export_dump の実行中も常にスナップショット整合性を保つ
    const READERS: usize = 2;
    let start = Arc::new(Barrier::new(READERS + 1));
    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..READERS {
        let db_r = db.clone();
        let b = Arc::clone(&start);
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            b.wait();
            let mut reads = 0usize;
            while !d.load(Ordering::Acquire) || reads < 10 {
                let dump = db_r.export_dump().unwrap();
                let phase: usize = dump
                    .settings
                    .iter()
                    .find(|s| s.key == "rc10.phase")
                    .unwrap()
                    .value
                    .parse()
                    .unwrap();
                // 同一トランザクションで settings(rc10.phase=step) と playlist_items(+1件) を書くため、
                // playlist_items 件数は常に初期 1 件 + phase に一致する
                assert_eq!(dump.playlists.len(), 1);
                assert_eq!(
                    dump.playlists[0].items.len(),
                    1 + phase,
                    "settings の phase={phase} と playlist_items 件数が単一スナップショットで一致すること"
                );
                reads += 1;
            }
        }));
    }

    start.wait();
    for step in 1..=20 {
        let mut wconn = db.lock().unwrap();
        let tx = wconn.transaction().unwrap();
        let vid = format!("rc10vid{step:04}");
        Db::video_upsert(
            &tx,
            &crate::model::VideoRef {
                video_id: vid.clone(),
                title: format!("Video {step}"),
                channel_id: Some("UCrc100000000000000001".to_string()),
                channel_title: Some("RC10 CH".to_string()),
                thumbnail_url: None,
            },
        )
        .unwrap();
        tx.execute(
            "INSERT INTO playlist_items (playlist_id, video_id, position) VALUES (?1, ?2, ?3)",
            rusqlite::params![pl.id, vid, step as i64],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('rc10.phase', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [step.to_string()],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }
}
