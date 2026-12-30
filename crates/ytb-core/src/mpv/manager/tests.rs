use std::sync::Arc;

use super::emitter::has_other_video_by;

fn has_other_video_id<'a>(
    entries: impl IntoIterator<Item = (u32, &'a str)>,
    video_id: &str,
    exclude_instance: Option<u32>,
) -> bool {
    has_other_video_by(entries, exclude_instance, |vid| vid == video_id)
}

/// DB-CP-11: 同動画残存プレイヤー判定の自己インスタンス除外（FR-93、仕様決定 DV）。
/// 遷移元自身を除外したうえで他インスタンスの有無を正しく判定する。
#[test]
fn has_other_video_id_excludes_self() {
    let entries = [(1_u32, "vidA"), (2_u32, "vidB")];
    assert!(has_other_video_id(entries, "vidA", None));
    assert!(!has_other_video_id(entries, "vidA", Some(1)));

    let multi = [(1_u32, "vidA"), (2_u32, "vidA")];
    assert!(has_other_video_id(multi, "vidA", Some(1)));
    assert!(!has_other_video_id(multi, "vidC", None));
}

/// P2A-06: `EmitterState` の一時停止時 1 回フラッシュ＋タイマー停止および `state_dirty` 駆動を検証する。
#[tokio::test(start_paused = true)]
async fn p2a_06_emitter_state_pause_flush_and_dirty_wake() {
    use super::emitter::{EmitterState, PERSIST_INTERVAL};
    use crate::model::{PlayStatus, PlayerState};
    use std::time::Duration;
    use tokio::time::Instant;

    let make_snap = |pause: bool, pos: f64, vol: f64| PlayerState {
        instance_id: 1,
        video_id: "vid00000001".to_string(),
        pause,
        position: pos,
        duration: 300.0,
        fps: 30.0,
        state: if pause {
            PlayStatus::Paused
        } else {
            PlayStatus::Playing
        },
        volume: vol,
        mute: false,
        speed: 1.0,
        media_title: "Test".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: "auto".to_string(),
        is_live: false,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };

    let t0 = Instant::now();
    let mut st = EmitterState::new(t0);

    // 再生中ティック（PERSIST_INTERVAL 未満）: emit=true, persist=false, paused_mode=false
    assert!(st.needs_snapshot_on_active_tick(1, t0));
    let (emit, persist) = st.on_active_tick(&make_snap(false, 10.0, 100.0), 1, t0);
    assert!(emit);
    assert!(!persist);
    assert!(!st.paused_mode);

    // 同一世代かつ PERSIST_INTERVAL 未満: スナップショット取得自体をスキップできる
    let t0_5 = t0 + Duration::from_millis(300);
    assert!(!st.needs_snapshot_on_active_tick(1, t0_5));

    // 同一世代でも PERSIST_INTERVAL 経過時は 5 秒定期保存のためスナップショット取得・永続化
    let t_persist = t0 + PERSIST_INTERVAL;
    assert!(st.needs_snapshot_on_active_tick(1, t_persist));
    let (emit, persist) = st.on_active_tick(&make_snap(false, 10.0, 100.0), 1, t_persist);
    assert!(!emit);
    assert!(persist);
    assert!(!st.paused_mode);

    // pause == false -> true 遷移直後: PERSIST_INTERVAL 未満でも未保存位置を 1 回フラッシュし一時停止モードへ
    let t1 = t_persist + Duration::from_secs(1);
    let (emit, persist) = st.on_active_tick(&make_snap(true, 11.0, 100.0), 2, t1);
    assert!(emit);
    assert!(persist);
    assert!(st.paused_mode);

    // 一時停止モード入室直後（状態変化なし）: 送出も保存もせず待機継続
    assert!(!st.needs_snapshot_on_paused_check(2));
    let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 11.0, 100.0), 2, t1);
    assert!(!emit);
    assert!(!persist);
    assert!(!resumed);
    assert!(st.paused_mode);

    // 一時停止中の音量変更（位置変化なし）: 1 回だけ送出し、位置保存は行わない
    let t2 = t1 + PERSIST_INTERVAL + Duration::from_secs(10);
    assert!(st.needs_snapshot_on_paused_check(3));
    let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 11.0, 50.0), 3, t2);
    assert!(emit);
    assert!(!persist);
    assert!(!resumed);
    assert!(st.paused_mode);

    // 一時停止中のシーク（位置変化あり）: 1 回だけ送出し、位置を保存して待機へ戻る
    let t3 = t2 + Duration::from_secs(1);
    let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 42.0, 50.0), 4, t3);
    assert!(emit);
    assert!(persist);
    assert!(!resumed);
    assert!(st.paused_mode);

    // 再生再開（pause == false）: 1 回送出し、一時停止モードを解除して 300ms タイマーへ戻る
    let t4 = t3 + Duration::from_secs(1);
    let (emit, persist, resumed) = st.on_paused_check(&make_snap(false, 42.0, 50.0), 5, t4);
    assert!(emit);
    assert!(!persist);
    assert!(resumed);
    assert!(!st.paused_mode);
}

/// P2A-08: `close_on_eof=off` の EOF 保持直後に一時停止フラッシュが走っても、
/// `TerminalTracker::is_completed()` を伝播することで `watch_history.completed` と
/// `position_sec = 0.0` が上書きされないことを検証する。
#[tokio::test(start_paused = true)]
async fn p2a_08_eof_kept_pause_flush_preserves_completed_flag() {
    use super::emitter::{persist_snapshot, EmitterState};
    use crate::db::Db;
    use crate::model::{PlayStatus, PlayerState};
    use crate::mpv::terminal::TerminalTracker;
    use std::time::Duration;
    use tokio::time::Instant;

    let db = Db::connect_in_memory().unwrap();
    db.history_upsert("vid_eof_001").unwrap();

    let terminal = TerminalTracker::default();
    assert!(terminal.on_end_file("eof"));
    terminal.rearm_after_eof();
    assert!(terminal.completed());

    let snap_eof = PlayerState {
        instance_id: 1,
        video_id: "vid_eof_001".to_string(),
        pause: true,
        position: 299.5,
        duration: 300.0,
        fps: 30.0,
        state: PlayStatus::Ended,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "EOF Video".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: "auto".to_string(),
        is_live: false,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };

    // 1. Ended 経路での完了保存
    persist_snapshot(&db, &snap_eof, true);
    let h1 = db.history_get("vid_eof_001").unwrap().unwrap();
    assert!(h1.completed);
    assert_eq!(h1.position_sec, 0);

    // 2. 直後の 300ms ティックで pause=true による一時停止フラッシュが発火
    let t0 = Instant::now();
    let mut st = EmitterState::new(t0);
    let (_emit, persist) = st.on_active_tick(&snap_eof, 1, t0 + Duration::from_millis(300));
    assert!(persist);
    assert!(st.paused_mode);
    persist_snapshot(&db, &snap_eof, terminal.completed());

    let h2 = db.history_get("vid_eof_001").unwrap().unwrap();
    assert!(
        h2.completed,
        "EOF 保持中の一時停止フラッシュで completed が維持されるべき"
    );
    assert_eq!(h2.position_sec, 0);
}

/// CORE-OPT-14: 非 Tokio コンテキストから `PlayerManager::new` を呼んでも
/// `Handle::try_current()` 分岐によりパニックせず、現在 PID のログを保護しつつ古いログを掃除する。
#[test]
fn player_manager_new_prunes_logs_outside_tokio_without_panic() {
    use super::PlayerManager;
    use crate::db::Db;
    use crate::ports::{NoopEventSink, NoopMonitorProvider};
    use std::path::PathBuf;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let cur_log = dir.path().join(format!("mpv-{pid}-1-1.log"));
    std::fs::write(&cur_log, b"cur").unwrap();
    for i in 0..12 {
        let p = dir.path().join(format!("mpv-1-{i}-1.log"));
        std::fs::write(&p, b"old").unwrap();
    }

    let db = Db::connect_in_memory().unwrap();
    let http = crate::util::http::HttpClients::new().unwrap().standard;
    let _mgr = PlayerManager::new(
        Arc::new(NoopEventSink),
        Arc::new(NoopMonitorProvider),
        db,
        PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        Some(dir.path().to_path_buf()),
        http,
        Arc::new(|_, _, _, _| {}),
        Arc::new(|_| {}),
    );

    assert!(cur_log.exists());
    let old_count = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("mpv-1-"))
        .count();
    assert_eq!(old_count, super::MPV_LOG_KEEP);
}

/// CORE-OPT-14: Tokio ランタイムへ enter 済みのコンテキストから `PlayerManager::new` を呼ぶと、
/// `Handle::try_current()` が `Ok` となり `spawn_blocking` 経由で古いログが掃除され現在 PID ログが保護される。
#[tokio::test]
async fn player_manager_new_prunes_logs_async_when_tokio_entered() {
    use super::PlayerManager;
    use crate::db::Db;
    use crate::ports::{NoopEventSink, NoopMonitorProvider};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let cur_log = dir.path().join(format!("mpv-{pid}-2-1.log"));
    std::fs::write(&cur_log, b"cur").unwrap();
    for i in 0..12 {
        let p = dir.path().join(format!("mpv-2-{i}-1.log"));
        std::fs::write(&p, b"old").unwrap();
    }

    let db = Db::connect_in_memory().unwrap();
    let http = crate::util::http::HttpClients::new().unwrap().standard;
    let _mgr = PlayerManager::new(
        Arc::new(NoopEventSink),
        Arc::new(NoopMonitorProvider),
        db,
        PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        Some(dir.path().to_path_buf()),
        http,
        Arc::new(|_, _, _, _| {}),
        Arc::new(|_| {}),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let old_count = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("mpv-2-"))
            .count();
        if old_count == super::MPV_LOG_KEEP {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "spawn_blocking によるログ掃除が完了しませんでした (old_count={old_count})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cur_log.exists());
}

/// CORE-OPT-14: `persist_snapshot_async` は必要スカラーのみ抽出して `spawn_blocking(...).await` で
/// 直列保存し、完了フラグと最終位置の順序逆転・巻き戻りを起こさない。
#[tokio::test]
async fn persist_snapshot_async_serializes_progress_and_completed_flag() {
    use super::emitter::persist_snapshot_async;
    use crate::db::Db;
    use crate::model::{PlayStatus, PlayerState};

    let db = Db::connect_in_memory().unwrap();
    db.history_upsert("vid_async_01").unwrap();

    let mut snap = PlayerState {
        instance_id: 1,
        video_id: "vid_async_01".to_string(),
        pause: false,
        position: 120.0,
        duration: 300.0,
        fps: 30.0,
        state: PlayStatus::Playing,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "https://www.youtube.com/watch?v=vid_async_01".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: "no".to_string(),
        is_live: false,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };
    persist_snapshot_async(&db, &snap, false).await;
    let h1 = db.history_get("vid_async_01").unwrap().unwrap();
    assert_eq!(h1.position_sec, 120);
    assert!(!h1.completed);
    assert!(h1.title.is_empty());

    snap.media_title = "Valid Title".to_string();
    snap.position = 299.0;
    persist_snapshot_async(&db, &snap, true).await;
    let h2 = db.history_get("vid_async_01").unwrap().unwrap();
    assert!(h2.completed);
    assert_eq!(h2.position_sec, 0);
    assert_eq!(h2.title, "Valid Title");
}

/// CORE-OPT-15 Option A: 一時停止中はウォッチドッグ間隔を 60 秒へ伸長し、
/// 再開時に即 15 秒へ復帰することを検証する（停止 Option B は禁止）。
#[test]
fn watchdog_interval_adapts_for_pause_and_resume() {
    use super::emitter::{watchdog_interval_for, WATCHDOG_INTERVAL, WATCHDOG_PAUSED_INTERVAL};
    use std::time::Duration;

    assert_eq!(WATCHDOG_INTERVAL, Duration::from_secs(15));
    assert_eq!(WATCHDOG_PAUSED_INTERVAL, Duration::from_secs(60));
    assert_eq!(watchdog_interval_for(false), Duration::from_secs(15));
    assert_eq!(watchdog_interval_for(true), Duration::from_secs(60));
}

fn build_test_manager(
    on_video_end: super::VideoEndHook,
    on_video_start: super::VideoStartHook,
) -> super::PlayerManager {
    use crate::db::Db;
    use crate::ports::{NoopEventSink, NoopMonitorProvider};
    use std::path::PathBuf;

    let db = Db::connect_in_memory().unwrap();
    // テスト中に SponsorBlock へ外部通信させない
    db.setting_set(crate::sponsor::SETTING_CATEGORIES, "{}")
        .unwrap();
    let http = crate::util::http::HttpClients::new().unwrap().standard;
    super::PlayerManager::new(
        Arc::new(NoopEventSink),
        Arc::new(NoopMonitorProvider),
        db,
        PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        None,
        http,
        on_video_end,
        on_video_start,
    )
}

/// CR-01: 登録直前に終端通知が積まれていても、`spawn_emitter` と `insert` の原子化により
/// 管理表に死んだエントリが残留しない。
#[tokio::test]
async fn cr01_early_end_before_insert_does_not_leak_dead_entry() {
    use super::super::player::MpvPlayer;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    let end_seen = Arc::new(AtomicBool::new(false));
    let end_notify = Arc::new(Notify::new());
    let mgr = build_test_manager(
        {
            let end_seen = Arc::clone(&end_seen);
            let end_notify = Arc::clone(&end_notify);
            Arc::new(move |_vid, closed, _changed, _has_other| {
                assert!(closed);
                end_seen.store(true, Ordering::SeqCst);
                end_notify.notify_one();
            })
        },
        Arc::new(|_| {}),
    );

    let player = MpvPlayer::new_for_replay_test(1, "vid_cr01_early", 0.0, false).await;
    let ended_rx = player.subscribe_ended();
    player.end_terminal_only("error");

    mgr.register_player_and_start(player, ended_rx, "vid_cr01_early");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = end_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if end_seen.load(Ordering::SeqCst) {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("即時終端の on_video_end が完了すること");

    assert!(!mgr.has_active_players());
    assert!(mgr.list().is_empty());
}

/// CR-01: 即時終端が `on_video_start` 実行中に到着しても、開始ゲートにより
/// `on_video_start` の完了後にのみ `on_video_end` が呼ばれる。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cr01_on_video_start_completes_before_on_video_end_on_immediate_end() {
    use super::super::player::MpvPlayer;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::{oneshot, Notify};

    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let (start_entered_tx, start_entered_rx) = oneshot::channel::<()>();
    let start_entered_tx = Arc::new(Mutex::new(Some(start_entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let end_seen = Arc::new(AtomicBool::new(false));
    let end_notify = Arc::new(Notify::new());

    let mgr = Arc::new(build_test_manager(
        {
            let order = Arc::clone(&order);
            let end_seen = Arc::clone(&end_seen);
            let end_notify = Arc::clone(&end_notify);
            Arc::new(move |_vid, closed, _changed, _has_other| {
                assert!(closed);
                order.lock().unwrap().push("end");
                end_seen.store(true, Ordering::SeqCst);
                end_notify.notify_one();
            })
        },
        {
            let order = Arc::clone(&order);
            let start_entered_tx = Arc::clone(&start_entered_tx);
            let release_rx = Arc::clone(&release_rx);
            Arc::new(move |_vid| {
                order.lock().unwrap().push("start_begin");
                if let Some(tx) = start_entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = release_rx.lock().unwrap().take().unwrap();
                rx.recv().unwrap();
                order.lock().unwrap().push("start_end");
            })
        },
    ));

    let player = MpvPlayer::new_for_replay_test(2, "vid_cr01_order", 0.0, false).await;
    let ended_rx = player.subscribe_ended();
    player.end_terminal_only("error");

    // 同期フック `on_video_start` 内で意図的に待機するため、Tokio ワーカースレッドの
    // LIFO スロットに `emitter` を滞留させないよう `spawn_blocking` 上から登録する。
    let handle = tokio::runtime::Handle::current();
    let reg_task = tokio::task::spawn_blocking({
        let mgr = Arc::clone(&mgr);
        let player = Arc::clone(&player);
        move || {
            let _guard = handle.enter();
            mgr.register_player_and_start(player, ended_rx, "vid_cr01_order");
        }
    });

    tokio::time::timeout(Duration::from_secs(5), start_entered_rx)
        .await
        .expect("on_video_start への進入待機がタイムアウト")
        .unwrap();

    // emitter が即時終端を処理して管理表から外し、開始ゲートで待機していることを保証する
    tokio::time::timeout(Duration::from_secs(5), async {
        let changed = mgr.players_changed();
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !mgr.has_active_players() {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("emitter がエントリを除去すること");

    assert_eq!(*order.lock().unwrap(), vec!["start_begin"]);
    assert!(!end_seen.load(Ordering::SeqCst));

    release_tx.send(()).unwrap();
    reg_task.await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = end_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if end_seen.load(Ordering::SeqCst) {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("開始ゲート解放後に on_video_end が完了すること");

    assert_eq!(
        *order.lock().unwrap(),
        vec!["start_begin", "start_end", "end"]
    );
    assert!(!mgr.has_active_players());
}

/// CR-03: `close` および `close_all` は `emitter.abort()` 後に `emitter.await` を完了してから
/// `abort_pump`・永続化・`shutdown`・`on_video_end` へ進む。
#[tokio::test]
async fn cr03_close_and_close_all_await_emitter_before_shutdown() {
    use super::super::player::MpvPlayer;
    use super::PlayerEntry;
    use crate::util::lock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    struct DropObserver {
        player: Arc<MpvPlayer>,
        initial_load_gen: u64,
        dropped: Arc<AtomicBool>,
        dropped_before_abort_pump: Arc<AtomicBool>,
    }
    impl Drop for DropObserver {
        fn drop(&mut self) {
            let unchanged = self.player.load_gen_for_test() == self.initial_load_gen;
            self.dropped_before_abort_pump
                .store(unchanged, Ordering::SeqCst);
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    let close_dropped = Arc::new(AtomicBool::new(false));
    let close_before_abort_pump = Arc::new(AtomicBool::new(false));
    let end_saw_dropped = Arc::new(AtomicBool::new(false));
    let mgr = build_test_manager(
        {
            let close_dropped = Arc::clone(&close_dropped);
            let end_saw_dropped = Arc::clone(&end_saw_dropped);
            Arc::new(move |_vid, closed, _changed, _has_other| {
                assert!(closed);
                end_saw_dropped.store(close_dropped.load(Ordering::SeqCst), Ordering::SeqCst);
            })
        },
        Arc::new(|_| {}),
    );

    let p1 = MpvPlayer::new_for_replay_test(11, "vid_cr03_close", 12.0, false).await;
    let started1 = Arc::new(Notify::new());
    let emitter1 = {
        let observer = DropObserver {
            player: Arc::clone(&p1),
            initial_load_gen: p1.load_gen_for_test(),
            dropped: Arc::clone(&close_dropped),
            dropped_before_abort_pump: Arc::clone(&close_before_abort_pump),
        };
        let started = Arc::clone(&started1);
        tokio::spawn(async move {
            let _observer = observer;
            started.notify_one();
            std::future::pending::<()>().await;
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started1.notified())
        .await
        .expect("close 用 emitter が開始すること");
    lock(&mgr.players).insert(
        p1.instance_id(),
        PlayerEntry {
            player: Arc::clone(&p1),
            emitter: emitter1,
        },
    );

    mgr.close(p1.instance_id()).await.unwrap();
    assert!(close_dropped.load(Ordering::SeqCst));
    assert!(
        close_before_abort_pump.load(Ordering::SeqCst),
        "close は abort_pump 前に emitter 終了を待機すること"
    );
    assert!(end_saw_dropped.load(Ordering::SeqCst));

    let close_all_dropped = Arc::new(AtomicBool::new(false));
    let close_all_before_abort_pump = Arc::new(AtomicBool::new(false));
    let p2 = MpvPlayer::new_for_replay_test(12, "vid_cr03_close_all", 34.0, false).await;
    let started2 = Arc::new(Notify::new());
    let emitter2 = {
        let observer = DropObserver {
            player: Arc::clone(&p2),
            initial_load_gen: p2.load_gen_for_test(),
            dropped: Arc::clone(&close_all_dropped),
            dropped_before_abort_pump: Arc::clone(&close_all_before_abort_pump),
        };
        let started = Arc::clone(&started2);
        tokio::spawn(async move {
            let _observer = observer;
            started.notify_one();
            std::future::pending::<()>().await;
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started2.notified())
        .await
        .expect("close_all 用 emitter が開始すること");
    lock(&mgr.players).insert(
        p2.instance_id(),
        PlayerEntry {
            player: Arc::clone(&p2),
            emitter: emitter2,
        },
    );

    mgr.close_all().await;
    assert!(close_all_dropped.load(Ordering::SeqCst));
    assert!(
        close_all_before_abort_pump.load(Ordering::SeqCst),
        "close_all は abort_pump 前に emitter 終了を待機すること"
    );
    assert!(!mgr.has_active_players());
}

#[test]
fn persist_snapshot_treats_twitch_live_and_live_vod_as_position_zero_uncompleted() {
    use super::emitter;
    use crate::db::Db;
    use crate::model::{PlayStatus, PlayerState};

    let db = Db::connect_in_memory().unwrap();
    let live_snap = PlayerState {
        instance_id: 1,
        video_id: "tw:live:shroud".to_string(),
        pause: false,
        position: 555.0,
        duration: 7200.0,
        fps: 60.0,
        state: PlayStatus::Playing,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "Live Title".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: "no".to_string(),
        is_live: true,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };
    emitter::persist_snapshot(&db, &live_snap, true);
    let row = db.history_get("tw:live:shroud").unwrap().unwrap();
    assert_eq!(row.position_sec, 0);
    assert_eq!(row.duration_sec, None);
    assert!(!row.completed);

    let mut live_vod = live_snap.clone();
    live_vod.video_id = "tw:vod:999888777".to_string();
    live_vod.media_title = "Streaming VOD".to_string();
    emitter::persist_snapshot(&db, &live_vod, true);
    let vod_row = db.history_get("tw:vod:999888777").unwrap().unwrap();
    assert_eq!(vod_row.position_sec, 0);
    assert_eq!(vod_row.duration_sec, None);
    assert!(!vod_row.completed);

    let mut archive_vod = live_vod;
    archive_vod.is_live = false;
    archive_vod.position = 240.0;
    archive_vod.duration = 3600.0;
    emitter::persist_snapshot(&db, &archive_vod, false);
    let arch_row = db.history_get("tw:vod:999888777").unwrap().unwrap();
    assert_eq!(arch_row.position_sec, 240);
    assert_eq!(arch_row.duration_sec, Some(3600));
    assert!(!arch_row.completed);

    // オフライン失敗時に外部 mpv が URL 末尾片（login）を media-title へ置いても既存実タイトルを保護する
    emitter::persist_snapshot(&db, &live_snap, false);
    assert_eq!(
        db.history_get("tw:live:shroud").unwrap().unwrap().title,
        "Live Title"
    );
    let mut offline_live = live_snap;
    offline_live.media_title = "shroud".to_string();
    emitter::persist_snapshot(&db, &offline_live, false);
    assert_eq!(
        db.history_get("tw:live:shroud").unwrap().unwrap().title,
        "Live Title"
    );
}

#[test]
fn wave2a_resolve_initial_ytdl_format_aligns_with_global_setting() {
    use super::lifecycle::resolve_initial_ytdl_format;
    use crate::mpv::DEFAULT_YTDL_FORMAT;

    let (explicit, launch) =
        resolve_initial_ytdl_format(None, Some("bv*[height<=720]+ba/b".to_string()));
    assert_eq!(explicit, None);
    assert_eq!(launch, "bv*[height<=720]+ba/b");

    let (explicit, launch) = resolve_initial_ytdl_format(None, None);
    assert_eq!(explicit, None);
    assert_eq!(launch, DEFAULT_YTDL_FORMAT);

    let (explicit, launch) = resolve_initial_ytdl_format(
        Some(" bv*[height<=480]+ba/b "),
        Some("bv*[height<=720]+ba/b".to_string()),
    );
    assert_eq!(explicit.as_deref(), Some("bv*[height<=480]+ba/b"));
    assert_eq!(launch, "bv*[height<=480]+ba/b");

    let (explicit, launch) = resolve_initial_ytdl_format(
        Some("bv*[height<=720]+ba/b"),
        Some("bv*[height<=720]+ba/b".to_string()),
    );
    assert_eq!(explicit, None);
    assert_eq!(launch, "bv*[height<=720]+ba/b");
}
