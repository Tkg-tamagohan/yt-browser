use super::{mpv_args, ArmedQueue, LoadRetryState, SpawnOptions};
use crate::model::QueueArmItem;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

/// mpv_args 検証用の既定 SpawnOptions。各テストで必要なフィールドだけ
/// 上書きして使う。
fn base_spawn_opts() -> SpawnOptions {
    SpawnOptions {
        backend: crate::mpv::PlayerBackend::Mpv,
        worker_program: std::path::PathBuf::from("mpv"),
        video_id: "vid00000000".to_string(),
        start_sec: 0.0,
        ytdl_format: "best".to_string(),
        ytdlp_path: None,
        po_token: None,
        js_runtime_deno: None,
        wheel_script: None,
        wheel_volume_delta: None,
        window_geometry: super::DEFAULT_PIP_GEOMETRY.to_string(),
        tone_mapping: None,
        hdr_compute_peak: None,
        extra_args: None,
        screen: None,
        network_timeout_ms: 0,
        hwdec: "auto-safe".to_string(),
        demuxer_max_bytes: Some("48MiB".to_string()),
        demuxer_max_back_bytes: Some("16MiB".to_string()),
        log_dir: None,
        initial_speed: 1.0,
        initial_volume: 100.0,
        smtc_enabled: true,
    }
}

fn arm(uid: i64, video_id: &str) -> QueueArmItem {
    QueueArmItem {
        uid,
        video_id: video_id.to_string(),
    }
}

/// 武装キュー: 取り出しは uid＋video_id の対をそのまま返す
/// （BG-10、仕様決定 BK。同一動画でも uid で区別できる）。
#[test]
fn armed_queue_take_next_returns_uid_pair() {
    let mut q = ArmedQueue::default();
    assert!(q.set(vec![arm(1, "a"), arm(2, "a")], false, None, None));
    let first = q.take_next().unwrap();
    assert_eq!((first.uid, first.video_id.as_str()), (1, "a"));
    let second = q.take_next().unwrap();
    assert_eq!((second.uid, second.video_id.as_str()), (2, "a"));
    assert!(q.take_next().is_none());
}

/// 武装キュー: loop_all は取り出した項目を同一 uid のまま末尾へ戻す。
#[test]
fn armed_queue_loop_requeues_same_item() {
    let mut q = ArmedQueue::default();
    assert!(q.set(vec![arm(7, "x")], true, None, None));
    for _ in 0..3 {
        let item = q.take_next().unwrap();
        assert_eq!((item.uid, item.video_id.as_str()), (7, "x"));
    }
    assert_eq!(q.items.len(), 1);
}

/// 武装キュー: base_seq が現在世代と食い違う置き換えは拒否され、
/// 一致すれば適用される（仕様決定 AD）。空からの取り出しは世代を進めない。
#[test]
fn armed_queue_set_respects_base_seq() {
    let mut q = ArmedQueue::default();
    assert!(q.set(vec![arm(1, "a"), arm(2, "b")], false, Some(0), None));
    q.take_next().unwrap();
    // seq は 1 へ進み、古い世代に基づく置き換えは拒否
    assert!(!q.set(vec![arm(9, "z")], false, Some(0), None));
    assert_eq!(q.items.len(), 1);
    // 現在世代に基づく置き換えは適用（seq はリセットしない）
    assert!(q.set(vec![arm(9, "z")], false, Some(1), None));
    assert_eq!(q.items.len(), 1);
    assert_eq!(q.seq, 1);
}

/// ロード失敗の自動再送: 1 ロードにつき 1 回だけ予約できる（BG-9、仕様決定 BJ）。
#[test]
fn load_retry_allows_one_retry_per_load() {
    let mut s = LoadRetryState::default();
    s.arm("u1", json!({}));
    assert!(s.begin_retry().is_some());
    // 同じロードへの 2 回目の予約はできない（無限再試行の防止）
    assert!(s.begin_retry().is_none());
}

/// ロード失敗の自動再送: 新しい loadfile の発行で再送回数がリセットされる。
#[test]
fn load_retry_rearms_on_new_load() {
    let mut s = LoadRetryState::default();
    s.arm("u1", json!({}));
    assert!(s.begin_retry().is_some());
    s.arm("u2", json!({}));
    assert!(s.begin_retry().is_some());
}

/// ロード失敗の自動再送: 世代が違う古い予約の再送対象は返さない。
#[test]
fn load_retry_rejects_stale_generation() {
    let mut s = LoadRetryState::default();
    s.arm("u1", json!({"start": "1"}));
    let gen = s.begin_retry().unwrap();
    // 遅延中に別のロードが発行されたら、古い世代の再送は成立しない
    s.arm("u2", json!({"start": "2"}));
    assert!(s.spec_for(gen).is_none());
    // 同じ世代なら記録したパラメータを返す
    let gen2 = s.begin_retry().unwrap();
    let (url, opts) = s.spec_for(gen2).unwrap();
    assert_eq!(url, "u2");
    assert_eq!(opts["start"], "2");
}

/// ロード失敗の自動再送: loadfile を一度も発行していなければ予約できない。
#[test]
fn load_retry_requires_armed_spec() {
    let mut s = LoadRetryState::default();
    assert!(s.begin_retry().is_none());
}

/// スクリーンショットのファイル名規約（FR-38、仕様決定 BN）。
/// `ytb-<videoId>-<yyyymmddHHMMSS>.png`。
#[test]
fn screenshot_file_name_format() {
    assert_eq!(
        super::screenshot_file_name("dQw4w9WgXcQ", "20260115143022"),
        "ytb-dQw4w9WgXcQ-20260115143022.png"
    );
    assert_eq!(
        super::screenshot_file_name("tw:live:shroud", "20260115143022"),
        "ytb-tw_live_shroud-20260115143022.png"
    );
    assert_eq!(
        super::screenshot_file_name("tw:vod:123456789", "20260115143022"),
        "ytb-tw_vod_123456789-20260115143022.png"
    );
    assert_eq!(
        super::screenshot_file_name("tw:clip:FunSlug-1", "20260115143022"),
        "ytb-tw_clip_FunSlug-1-20260115143022.png"
    );
    assert_eq!(
        super::screenshot_file_name("a<b>c:\"d/e\\f|g?h*i\nj", "20260115143022"),
        "ytb-a_b_c__d_e_f_g_h_i_j-20260115143022.png"
    );
}

/// 字幕トラックの抽出（FR-40、仕様決定 BP）。
/// `type=sub` だけを残し、id の取れないエントリは落とす。
#[test]
fn sub_tracks_filters_sub_only() {
    let list = json!([
        {"id": 1, "type": "video", "title": "v", "lang": null},
        {"id": 2, "type": "audio", "lang": "ja"},
        {"id": 3, "type": "sub", "title": "English", "lang": "en"},
        {"id": 4, "type": "sub", "lang": "ja"},
        {"id": 5, "type": "sub"},
        {"type": "sub", "title": "no id"}
    ]);
    let subs = super::sub_tracks_of(&list);
    assert_eq!(subs.len(), 3);
    assert_eq!(subs[0].id, 3);
    assert_eq!(subs[0].title.as_deref(), Some("English"));
    assert_eq!(subs[0].lang.as_deref(), Some("en"));
    assert_eq!(subs[1].id, 4);
    assert_eq!(subs[1].title, None);
    assert_eq!(subs[1].lang.as_deref(), Some("ja"));
    assert_eq!(subs[2].id, 5);
    assert_eq!(subs[2].title, None);
    assert_eq!(subs[2].lang, None);
}

/// 字幕トラックの抽出: 配列でない・空の入力は空を返す（FR-40）。
#[test]
fn sub_tracks_of_handles_bad_input() {
    assert!(super::sub_tracks_of(&json!(null)).is_empty());
    assert!(super::sub_tracks_of(&json!([])).is_empty());
    assert!(super::sub_tracks_of(&json!("x")).is_empty());
}

/// `sid` プロパティ値の正規化（FR-40）。
/// false→"no"、文字列はそのまま、数値は ID 文字列、取れない入力は空。
#[test]
fn sid_normalizes_values() {
    assert_eq!(super::sid_of(&json!(false)), "no");
    assert_eq!(super::sid_of(&json!(null)), "no");
    assert_eq!(super::sid_of(&json!("auto")), "auto");
    assert_eq!(super::sid_of(&json!("no")), "no");
    assert_eq!(super::sid_of(&json!(3)), "3");
    assert_eq!(super::sid_of(&json!({})), "");
}

/// `sub_track` アクションの sid 文字列の解釈（FR-40）。
/// "no"/"auto" は文字列、数字は ID 数値、その他は None。
#[test]
fn parse_sid_values() {
    assert_eq!(super::parse_sid("no"), Some(json!("no")));
    assert_eq!(super::parse_sid("auto"), Some(json!("auto")));
    assert_eq!(super::parse_sid("3"), Some(json!(3)));
    assert_eq!(super::parse_sid("abc"), None);
    assert_eq!(super::parse_sid("-1"), None);
    assert_eq!(super::parse_sid(""), None);
    assert_eq!(super::parse_sid("1.5"), None);
}

/// DB-PO-03: PO Token の mpv 起動引数への構成（FR-86、仕様決定 DK）。
/// `ytdlp.po_token` 設定値は `--ytdl-raw-options=extractor-args=youtube:po_token=<値>`
/// として mpv へ渡り、ytdl_hook 経由の yt-dlp 呼び出しへ伝達される。
/// 既存引数（--ytdl-format・--script-opts 等）との併存と、
/// 未設定時に引数を付けないことを確認する。トークン値は仮値で検証する。
#[test]
fn mpv_args_passes_po_token_via_ytdl_raw_options() {
    let socket = Path::new("sock");
    // 設定あり: ytdl-raw-options に extractor-args が載る
    let mut opts = base_spawn_opts();
    opts.po_token = Some("TOKEN_VALUE".to_string());
    opts.ytdlp_path = Some("yt-dlp".to_string());
    let args = mpv_args(&opts, socket, None);
    assert!(args
        .contains(&"--ytdl-raw-options=extractor-args=youtube:po_token=TOKEN_VALUE".to_string()));
    // 既存の ytdl 系引数と併存する
    assert!(args.iter().any(|a| a.starts_with("--ytdl-format=")));
    assert!(args
        .iter()
        .any(|a| a.starts_with("--script-opts=") && a.contains("ytdl_hook-ytdl_path=")));
    // 未設定・空・空白のみなら ytdl-raw-options を付けない
    for token in [None, Some(String::new()), Some("   ".to_string())] {
        let mut opts = base_spawn_opts();
        opts.po_token = token;
        let args = mpv_args(&opts, socket, None);
        assert!(args.iter().all(|a| !a.starts_with("--ytdl-raw-options=")));
    }
}

/// SponsorBlock シーク: EOF 直前に予約されたスキップが load_video による切替後に
/// 実行機会を得た場合、世代不一致でシーク送信を抑止する。
#[tokio::test]
async fn sponsor_skip_aborts_after_eof_video_switch() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let sponsor = Arc::new(Mutex::new(super::SponsorState::default()));
    let sponsor_gen = Arc::new(AtomicU64::new(0));
    let switch_op = Arc::new(tokio::sync::Mutex::new(()));

    // 切替開始（load_video 相当）が先に世代を進め、ロックを保持している状態を作る
    let switch_guard = switch_op.lock().await;
    sponsor_gen.fetch_add(1, Ordering::SeqCst);

    let seek_sent = Arc::new(AtomicBool::new(false));
    let skip_task = {
        let sponsor = Arc::clone(&sponsor);
        let sponsor_gen = Arc::clone(&sponsor_gen);
        let switch_op = Arc::clone(&switch_op);
        let seek_sent = Arc::clone(&seek_sent);
        tokio::spawn(async move {
            super::execute_sponsor_skip(&sponsor, &sponsor_gen, &switch_op, 0, 0, || async move {
                seek_sent.store(true, Ordering::SeqCst);
                Ok::<(), &'static str>(())
            })
            .await
        })
    };

    // 切替を完了してロックを解放したあと、予約済みスキップは stale 終了する
    *super::lock(&sponsor) = super::SponsorState::default();
    drop(switch_guard);

    let outcome = skip_task.await.unwrap();
    assert_eq!(outcome, super::SponsorSkipOutcome::Stale);
    assert!(!seek_sent.load(Ordering::SeqCst));
    assert!(super::lock(&sponsor).fired.is_empty());
}

/// SponsorBlock シーク: 先行してシーク IPC 送信に入ったスキップがある場合、
/// load_video の loadfile 相当処理はスキップシーク完了まで待機する。
#[tokio::test]
async fn sponsor_skip_inflight_finishes_before_video_switch_load() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let sponsor = Arc::new(Mutex::new(super::SponsorState::default()));
    let sponsor_gen = Arc::new(AtomicU64::new(0));
    let switch_op = Arc::new(tokio::sync::Mutex::new(()));

    let seek_entered = Arc::new(tokio::sync::Notify::new());
    let allow_seek_finish = Arc::new(tokio::sync::Notify::new());
    let loadfile_ran = Arc::new(AtomicBool::new(false));
    let seek_finished_before_load = Arc::new(AtomicBool::new(false));

    let skip_task = {
        let sponsor = Arc::clone(&sponsor);
        let sponsor_gen = Arc::clone(&sponsor_gen);
        let switch_op = Arc::clone(&switch_op);
        let seek_entered = Arc::clone(&seek_entered);
        let allow_seek_finish = Arc::clone(&allow_seek_finish);
        let loadfile_ran = Arc::clone(&loadfile_ran);
        let seek_finished_before_load = Arc::clone(&seek_finished_before_load);
        tokio::spawn(async move {
            super::execute_sponsor_skip(&sponsor, &sponsor_gen, &switch_op, 0, 0, || async move {
                seek_entered.notify_one();
                allow_seek_finish.notified().await;
                seek_finished_before_load
                    .store(!loadfile_ran.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok::<(), &'static str>(())
            })
            .await
        })
    };

    seek_entered.notified().await;

    let switch_task = {
        let sponsor_gen = Arc::clone(&sponsor_gen);
        let switch_op = Arc::clone(&switch_op);
        let loadfile_ran = Arc::clone(&loadfile_ran);
        tokio::spawn(async move {
            sponsor_gen.fetch_add(1, Ordering::SeqCst);
            let _g = switch_op.lock().await;
            loadfile_ran.store(true, Ordering::SeqCst);
        })
    };

    tokio::task::yield_now().await;
    assert!(!loadfile_ran.load(Ordering::SeqCst));

    allow_seek_finish.notify_one();
    let outcome = skip_task.await.unwrap();
    switch_task.await.unwrap();

    assert!(seek_finished_before_load.load(Ordering::SeqCst));
    assert!(loadfile_ran.load(Ordering::SeqCst));
    assert_eq!(outcome, super::SponsorSkipOutcome::Stale);
}

/// SponsorBlock 取得: 動画切替中は `video_id` 更新前でも世代不一致により
/// 旧動画の取得結果が `SponsorState` へ混入しない（ループで同 ID に戻った場合も弾く）。
#[test]
fn sponsor_fetch_rejected_while_video_switch_in_progress() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    let sponsor = Mutex::new(super::SponsorState::default());
    let sponsor_gen = AtomicU64::new(0);
    let gen_old = sponsor_gen.load(Ordering::Acquire);

    // load_video("vid_new") が sponsor 初期化・世代更新まで進め、
    // loadfile_replace().await 待機中で video_id はまだ "vid_old" の状態
    sponsor_gen.fetch_add(1, Ordering::SeqCst);
    {
        let mut sp = super::lock(&sponsor);
        sponsor_gen.fetch_add(1, Ordering::SeqCst);
        *sp = super::SponsorState::default();
    }
    let gen_new = sponsor_gen.load(Ordering::Acquire);

    let old_seg = vec![crate::sponsor::ActiveSegment {
        category: "sponsor".to_string(),
        start: 10.0,
        end: 20.0,
        action: crate::sponsor::CategoryAction::Skip,
    }];
    let new_seg = vec![crate::sponsor::ActiveSegment {
        category: "sponsor".to_string(),
        start: 30.0,
        end: 40.0,
        action: crate::sponsor::CategoryAction::Skip,
    }];

    // video_id がまだ旧動画でも、世代不一致で旧取得結果は拒否される
    assert!(!super::apply_sponsor_segments_if_current(
        &sponsor,
        &sponsor_gen,
        "vid_old",
        gen_old,
        "vid_old",
        old_seg.clone(),
    ));
    assert!(super::lock(&sponsor).segments.is_empty());

    // 切替後の正しい動画・世代では反映される
    assert!(super::apply_sponsor_segments_if_current(
        &sponsor,
        &sponsor_gen,
        "vid_new",
        gen_new,
        "vid_new",
        new_seg,
    ));
    assert_eq!(super::lock(&sponsor).segments.len(), 1);
    assert_eq!(super::lock(&sponsor).segments[0].start, 30.0);

    // ループ等で再度 "vid_old" へ戻った場合でも古い gen_old の取得結果は拒否される
    assert!(!super::apply_sponsor_segments_if_current(
        &sponsor,
        &sponsor_gen,
        "vid_old",
        gen_old,
        "vid_old",
        old_seg,
    ));
    assert_eq!(super::lock(&sponsor).segments[0].start, 30.0);
}

/// DB-ED-11: 終端印待機ヘルパの非同期挙動（FR-95、仕様決定 EA）。
/// 終端印の先行到着・遅延到着・新規読み込みによる世代切替打ち切り・切断即時終了を検証する。
#[tokio::test]
async fn wait_for_load_error_snapshot_handles_marker_generation_and_disconnect() {
    use super::super::error_diag::YtdlErrorBuffer;
    use super::wait_for_load_error_snapshot;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::watch;

    // 1. 終端印が先行到着済みなら待機せず即座にスナップショットを返す
    let buf = Arc::new(Mutex::new(YtdlErrorBuffer::default()));
    let (sig_tx, _) = watch::channel(0u64);
    let gen = Arc::new(AtomicU64::new(1));
    {
        let mut g = super::lock(&buf);
        g.push_log_message("ytdl_hook", "ERROR: Requested format is not available\n");
        g.push_log_message(
            "ytdl_hook",
            "youtube-dl failed: unexpected error occurred\n",
        );
    }
    let snap = wait_for_load_error_snapshot(&buf, &sig_tx, &gen, 1, Duration::from_secs(5))
        .await
        .expect("終端印到着済みなのでスナップショットを返すべき");
    assert_eq!(snap.len(), 2);

    // 2. 終端印が遅延到着した場合、到着通知で起床して追加行を含めて返す
    let buf2 = Arc::new(Mutex::new(YtdlErrorBuffer::default()));
    let (sig_tx2, _) = watch::channel(0u64);
    let gen2 = Arc::new(AtomicU64::new(2));
    let buf2_bg = buf2.clone();
    let sig_tx2_bg = sig_tx2.clone();
    let waiter = tokio::spawn(async move {
        wait_for_load_error_snapshot(&buf2, &sig_tx2, &gen2, 2, Duration::from_secs(5)).await
    });
    tokio::task::yield_now().await;
    {
        let mut g = super::lock(&buf2_bg);
        g.push_log_message(
            "ytdl_hook",
            "[debug] WARNING: [youtube] abcdefghijk: n challenge solving failed\n",
        );
        assert!(g.push_log_message(
            "ytdl_hook",
            "youtube-dl failed: unexpected error occurred\n"
        ));
    }
    sig_tx2_bg.send_modify(|v| *v = v.wrapping_add(1));
    let snap2 = waiter
        .await
        .unwrap()
        .expect("遅延終端印の到着でスナップショットを返すべき");
    assert_eq!(snap2.len(), 2);

    // 3. 待機中に新規ロードで load_gen が進んだら None を返して打ち切る（旧動画の終端送出防止）
    let buf3 = Arc::new(Mutex::new(YtdlErrorBuffer::default()));
    let (sig_tx3, _) = watch::channel(0u64);
    let gen3 = Arc::new(AtomicU64::new(10));
    let gen3_bg = gen3.clone();
    let sig_tx3_bg = sig_tx3.clone();
    let waiter3 = tokio::spawn(async move {
        wait_for_load_error_snapshot(&buf3, &sig_tx3, &gen3, 10, Duration::from_secs(5)).await
    });
    tokio::task::yield_now().await;
    gen3_bg.fetch_add(1, Ordering::SeqCst);
    sig_tx3_bg.send_modify(|v| *v = v.wrapping_add(1));
    assert!(
        waiter3.await.unwrap().is_none(),
        "世代切替時は旧ロードの分類を打ち切って None を返すべき"
    );

    // 4. 待機中に IPC 切断が起きたらタイムアウトを待たず現時点の行を返す
    let buf4 = Arc::new(Mutex::new(YtdlErrorBuffer::default()));
    let (sig_tx4, _) = watch::channel(0u64);
    let gen4 = Arc::new(AtomicU64::new(20));
    super::lock(&buf4).push_log_message("ytdl_hook", "ERROR: Unable to download webpage\n");
    let buf4_bg = buf4.clone();
    let sig_tx4_bg = sig_tx4.clone();
    let waiter4 = tokio::spawn(async move {
        wait_for_load_error_snapshot(&buf4, &sig_tx4, &gen4, 20, Duration::from_secs(5)).await
    });
    tokio::task::yield_now().await;
    super::lock(&buf4_bg).mark_disconnected();
    sig_tx4_bg.send_modify(|v| *v = v.wrapping_add(1));
    let snap4 = waiter4.await.unwrap().expect("切断時は既存行を返すべき");
    assert_eq!(snap4, vec!["ERROR: Unable to download webpage"]);
    assert!(super::lock(&buf4_bg).is_disconnected());
}

/// DB-ED-12: 初回と自動再送で異なる原因の行が出たとき、再送時の終端印リセット後に
/// 両方の行を合算して優先順位どおりに分類される（受け入れ基準 4）。
#[tokio::test]
async fn retry_combines_first_and_second_attempt_logs() {
    use super::super::error_diag::{classify, PlaybackErrorKind, YtdlErrorBuffer};
    use super::{should_retry_load_error, wait_for_load_error_snapshot};
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::watch;

    let buf = Arc::new(Mutex::new(YtdlErrorBuffer::default()));
    let (sig_tx, _) = watch::channel(0u64);
    let gen = Arc::new(AtomicU64::new(1));
    let mut retry = LoadRetryState::default();
    retry.arm("https://www.youtube.com/watch?v=jNQXAC9IVRw", json!({}));

    // 初回失敗: network エラー
    {
        let mut g = super::lock(&buf);
        g.push_log_message(
            "ytdl_hook",
            "ERROR: Unable to download API page: timed out\n",
        );
        g.push_log_message(
            "ytdl_hook",
            "youtube-dl failed: unexpected error occurred\n",
        );
    }
    let first_snap = wait_for_load_error_snapshot(&buf, &sig_tx, &gen, 1, Duration::from_secs(1))
        .await
        .unwrap();
    let first = classify(&first_snap);
    assert_eq!(first.kind, PlaybackErrorKind::Network);
    assert!(should_retry_load_error(first.kind));

    // 1 回目の再送予約: 行は保持したまま終端印だけリセット
    let retry_gen = retry.begin_retry().expect("初回失敗は再送予約できるべき");
    assert!(retry.spec_for(retry_gen).is_some());
    super::lock(&buf).reset_end_marker_for_retry();
    assert!(!super::lock(&buf).is_ready_to_classify());

    // 再送失敗: JS チャレンジ失敗警告 + フォーマットなし
    {
        let mut g = super::lock(&buf);
        g.push_log_message(
            "ytdl_hook",
            "[debug] WARNING: [youtube] jNQXAC9IVRw: n challenge solving failed\n",
        );
        g.push_log_message("ytdl_hook", "ERROR: Requested format is not available\n");
        g.push_log_message(
            "ytdl_hook",
            "youtube-dl failed: unexpected error occurred\n",
        );
    }
    let combined_snap =
        wait_for_load_error_snapshot(&buf, &sig_tx, &gen, 1, Duration::from_secs(1))
            .await
            .unwrap();
    // 初回の network 行と再送の js_challenge/no_format 行が両方含まれる
    assert!(combined_snap.iter().any(|l| l.contains("timed out")));
    assert!(combined_snap
        .iter()
        .any(|l| l.contains("challenge solving failed")));
    assert_eq!(
        classify(&combined_snap).kind,
        PlaybackErrorKind::JsChallenge
    );
    // 2 回目の再送予約は拒否され最終失敗となる
    assert!(retry.begin_retry().is_none());
}

/// DB-ED-13: `video_unavailable` では自動再送を省略し、他の 6 カテゴリでは再送を許容する（受け入れ基準 4、仕様決定 EA）。
#[test]
fn video_unavailable_skips_auto_retry_while_other_kinds_retry() {
    use super::super::error_diag::PlaybackErrorKind;
    use super::should_retry_load_error;

    assert!(!should_retry_load_error(
        PlaybackErrorKind::VideoUnavailable
    ));
    for kind in [
        PlaybackErrorKind::CookieFailed,
        PlaybackErrorKind::Blocked,
        PlaybackErrorKind::JsChallenge,
        PlaybackErrorKind::NoFormat,
        PlaybackErrorKind::Network,
        PlaybackErrorKind::Unknown,
    ] {
        assert!(
            should_retry_load_error(kind),
            "{kind:?} は自動再送の対象であるべき"
        );
    }
}

/// DB-ED-14: 連続再生キューの 3 経路（連続失敗、`--keep-open=yes` の `eof-reached` 経由の
/// 正常 → 失敗 → 正常、および `--keep-open=no` の `end-file(eof)` 経由の正常 → 失敗 → 正常）で、
/// `prepare_terminal_for_continue` を通して置換予約が次項目の読み込み失敗を誤吸収せず、
/// いずれのエラー終端も診断とキュー進行へ届く（FR-95）。
#[test]
fn consecutive_error_queue_items_both_trigger_terminal() {
    use super::super::terminal::TerminalTracker;
    use super::prepare_terminal_for_continue;

    // 1. エラー → エラー（連続失敗）
    let tracker = TerminalTracker::default();
    assert!(tracker.on_end_file("error"));
    assert!(!tracker.completed());
    assert!(!prepare_terminal_for_continue(&tracker, "error", false));
    assert!(tracker.on_end_file("error"));
    assert!(!tracker.completed());

    // 2. --keep-open=yes: eof-reached(kept_open=true) → 旧 end-file(stop) → 次項目エラー → 正常
    let t2 = TerminalTracker::default();
    assert!(t2.on_eof());
    assert!(t2.completed());
    assert!(prepare_terminal_for_continue(&t2, "eof", true));
    // 旧ファイルアンロード時の end-file(stop) は replace 予約で吸収される
    assert!(!t2.on_end_file("stop"));
    // 次項目が file-loaded 前にエラー終端 → 抑止されず受理される
    assert!(t2.on_end_file("error"));
    assert!(!t2.completed());
    assert!(!prepare_terminal_for_continue(&t2, "error", false));
    // 3 件目が正常にロードされて EOF 到達
    t2.on_file_loaded();
    assert!(t2.on_eof());
    assert!(t2.completed());

    // 3. --keep-open=no（mpv.extra_args 等）: end-file(eof, kept_open=false) → 次項目エラー → 正常
    // 旧ファイルは既にアンロード済みのため replace 予約を張らず、次項目のエラーが吸収されない
    let t3 = TerminalTracker::default();
    assert!(t3.on_end_file("eof"));
    assert!(t3.completed());
    assert!(!prepare_terminal_for_continue(&t3, "eof", false));
    // end-file(stop) を挟まず次項目の end-file(error) が届いても即座に受理される
    assert!(t3.on_end_file("error"));
    assert!(!t3.completed());
    assert!(!prepare_terminal_for_continue(&t3, "error", false));
    t3.on_file_loaded();
    assert!(t3.on_end_file("eof"));
    assert!(t3.completed());
}

/// DB-ED-16: `ArmedQueue::take_next_for_end` が uid ベースで現行ループ項目の失敗のみを数え、
/// 1 項目ループ・全項目失敗ループ・単独ループモード切替後の失敗での無限再読み込みを防ぎつつ、
/// 初回ロード中や遷移後の削除で残る 1 件（同一動画 ID の別 uid を含む）、部分成功ループ、
/// 非ループ有限キューでは継続を保つ（FR-95、仕様決定 EA）。
#[test]
fn armed_queue_stops_infinite_error_loop_on_loop_all() {
    // 1. 1 項目ループ（[A], loop_all=true）で A がエラー終端 → 即座に None（追加 loadfile なし）
    let mut one = ArmedQueue::default();
    assert!(one.set(vec![arm(1, "vidA")], true, None, Some("vidA")));
    assert!(one.take_next_for_end("error", "vidA").is_none());
    assert_eq!(one.seq, 0);

    // 2. 2 項目ループ（[B, A], loop_all=true、A 再生中）で全項目が連続失敗 → B だけ試して 2 回目で停止
    let mut all_bad = ArmedQueue::default();
    assert!(all_bad.set(
        vec![arm(2, "vidB"), arm(1, "vidA")],
        true,
        None,
        Some("vidA")
    ));
    let first = all_bad
        .take_next_for_end("error", "vidA")
        .expect("1 回目のエラーでは別項目 B へ進むべき");
    assert_eq!((first.uid, first.video_id.as_str()), (2, "vidB"));
    assert!(
        all_bad.take_next_for_end("error", "vidB").is_none(),
        "全項目が連続失敗したら無限ループを止めるべき"
    );

    // 3. 全体ループ中に読み込み中の項目 A を削除して残り 1 件 B になった後で A が失敗
    //    → 削除済み A の失敗は B へ数えず、未再生の B へ進む
    let mut deleted_loading = ArmedQueue::default();
    assert!(deleted_loading.set(
        vec![arm(2, "vidB"), arm(1, "vidA")],
        true,
        None,
        Some("vidA")
    ));
    assert!(deleted_loading.set(vec![arm(2, "vidB")], true, Some(0), Some("vidA")));
    let next_b = deleted_loading
        .take_next_for_end("error", "vidA")
        .expect("削除された項目 A の失敗で残り 1 件 B を打ち切ってはいけない");
    assert_eq!((next_b.uid, next_b.video_id.as_str()), (2, "vidB"));
    // その後 B 自身も失敗した場合は現行ループ全件失敗として停止する
    assert!(deleted_loading.take_next_for_end("error", "vidB").is_none());

    // 4. 初回ロード中に同一動画 ID の重複登録（uid=1 と uid=2）から uid=1 を削除して uid=2 が残った場合
    //    → 初回 set で捕捉した current_uid=1 の失敗は残存 uid=2 へ誤算入されず、uid=2 を試してから停止する
    let mut init_dup_deleted = ArmedQueue::default();
    assert!(init_dup_deleted.set(
        vec![arm(2, "vidA"), arm(1, "vidA")],
        true,
        None,
        Some("vidA")
    ));
    assert!(init_dup_deleted.set(vec![arm(2, "vidA")], true, Some(0), Some("vidA")));
    let next_init_dup = init_dup_deleted
        .take_next_for_end("error", "vidA")
        .expect("初回ロード中に削除された uid=1 の失敗で残存 uid=2 を打ち切ってはいけない");
    assert_eq!(next_init_dup.uid, 2);
    assert!(init_dup_deleted
        .take_next_for_end("error", "vidA")
        .is_none());

    // 5. 遷移後の同一動画 ID 重複登録で uid=1 を削除して uid=2 が残った場合も uid=2 を試してから停止する
    let mut dup_deleted = ArmedQueue::default();
    assert!(dup_deleted.set(
        vec![arm(1, "vidA"), arm(2, "vidA")],
        true,
        None,
        Some("vid0")
    ));
    let cur = dup_deleted.take_next_for_end("eof", "vid0").unwrap();
    assert_eq!(cur.uid, 1);
    assert!(dup_deleted.set(vec![arm(2, "vidA")], true, Some(1), Some("vidA")));
    let next_dup = dup_deleted
        .take_next_for_end("error", "vidA")
        .expect("削除された uid=1 の失敗で残存 uid=2 を打ち切ってはいけない");
    assert_eq!(next_dup.uid, 2);
    assert!(dup_deleted.take_next_for_end("error", "vidA").is_none());

    // 6. 単独ループで一周後に全体ループ → 1 項目ループへ切り替えても同一 uid(10) が維持され、
    //    直後の画質変更失敗でもう一巡再読み込みせず即停止する
    let mut standalone = ArmedQueue::default();
    assert!(standalone.set(vec![arm(10, "vidA")], true, None, Some("vidA")));
    let looped = standalone.take_next_for_end("eof", "vidA").unwrap();
    assert_eq!(looped.uid, 10);
    // 1 項目ループ切替後も同一 uid=10 で再武装される（QS-05 と対になる）
    assert!(standalone.set(vec![arm(10, "vidA")], true, Some(1), Some("vidA")));
    assert!(
        standalone.take_next_for_end("error", "vidA").is_none(),
        "同一 uid を維持した単独ループの失敗は再読み込みせず即停止すべき"
    );

    // 7. 2 項目ループで A 失敗 → B ロード成功（reset_error_streak）→ B 正常終了 → A 失敗 → 再度 B へ進める
    let mut partial = ArmedQueue::default();
    assert!(partial.set(
        vec![arm(2, "vidB"), arm(1, "vidA")],
        true,
        None,
        Some("vidA")
    ));
    let b = partial.take_next_for_end("error", "vidA").unwrap();
    assert_eq!(b.video_id, "vidB");
    partial.reset_error_streak();
    let a = partial.take_next_for_end("eof", "vidB").unwrap();
    assert_eq!(a.video_id, "vidA");
    let b2 = partial
        .take_next_for_end("error", "vidA")
        .expect("直前に正常再生を挟んでいれば再び B へ進めるべき");
    assert_eq!(b2.video_id, "vidB");

    // 8. 非ループ（loop_all=false）の有限キューは全項目を順に消化して空で終了する
    let mut finite = ArmedQueue::default();
    assert!(finite.set(vec![arm(2, "vidB"), arm(3, "vidC")], false, None, None));
    assert_eq!(
        finite.take_next_for_end("error", "vidA").unwrap().video_id,
        "vidB"
    );
    assert_eq!(
        finite.take_next_for_end("error", "vidB").unwrap().video_id,
        "vidC"
    );
    assert!(finite.take_next_for_end("error", "vidC").is_none());
}

/// DB-ED-15: `prepare_mpv_log_file` が親ディレクトリを用意し、Unix 環境では
/// 他ユーザーから読めない `0600` 権限で mpv ログファイルを事前作成・引き締めする（FR-95）。
#[test]
fn prepare_mpv_log_file_restricts_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("mpv-1-1-1.log");
    super::prepare_mpv_log_file(&path);
    assert!(path.parent().unwrap().is_dir());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "新規作成された mpv ログは 0600 であるべき");

        // 既に 0644 で存在していても 0600 へ引き締める
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::prepare_mpv_log_file(&path);
        let mode2 = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode2, 0o600, "既存の mpv ログも 0600 へ引き締めるべき");
    }
}

/// DB-ED-17: `handle_load_error` の 200ms 待機中や自動再送の 1.5 秒待機中に `switch` や画質変更で
/// `prepare_replace` が呼ばれても、アンロード済み mpv に対して不要な `pending_replaces` を積まず
/// 旧 `ended_reason` も解除し、差し替え先の `end-file(error)` / `Disconnected` を飲み込まない（FR-95）。
#[test]
fn prepare_replace_handles_unloaded_error_and_retry_windows() {
    use super::super::terminal::TerminalTracker;

    // 1. handle_load_error の 200ms 待機中（end-file(error) 受理直後・ended_reason=Some("error")）に
    //    switch / 画質変更が割り込んだ場合
    let t1 = TerminalTracker::default();
    assert!(t1.on_end_file("error"));
    assert!(
        !t1.prepare_replace(),
        "既に end-file(error) でアンロード済みのため pending_replaces を積んではいけない"
    );
    assert!(
        t1.on_end_file("error"),
        "差し替え先動画の読み込み失敗が飲み込まれず受理されるべき"
    );

    // 2. 自動再送の 1.5 秒待機中（ended_reason は解除済みだが未だ loadfile 再送前）に
    //    switch / 画質変更が割り込んだ場合
    let t2 = TerminalTracker::default();
    assert!(t2.on_end_file("error"));
    t2.clear_ended_reason();
    assert!(
        !t2.prepare_replace(),
        "再送待機中で旧ファイル未ロードのため pending_replaces を積んではいけない"
    );
    assert!(
        t2.on_disconnect(),
        "差し替え後の切断イベントも旧 ended_reason に阻まれず受理されるべき"
    );

    // 3. 自動再送の loadfile を実際に送った後（mark_loading_started）や再生中・keep-open EOF 後は
    //    従来どおり pending_replaces を 1 積み、旧 end-file(stop) を消化して次失敗を受理する
    let t3 = TerminalTracker::default();
    assert!(t3.on_end_file("error"));
    t3.clear_ended_reason();
    t3.mark_loading_started();
    assert!(
        t3.prepare_replace(),
        "再送開始後はアクティブ読み込み中のため pending_replaces を積むべき"
    );
    assert!(!t3.on_end_file("stop"));
    assert!(t3.on_end_file("error"));

    // 4. prepare_replace 後に loadfile_replace 自体が失敗したときのロールバック
    let t4 = TerminalTracker::default();
    assert!(t4.on_end_file("error"));
    let armed = t4.prepare_replace();
    assert!(!armed);
    t4.cancel_prepared_replace(armed);
    assert!(
        !t4.prepare_replace(),
        "アンロード済み状態へのロールバック後も不要な pending_replaces を積まないべき"
    );

    // 5. --keep-open=no の EOF 後に画質変更して初回ロードが失敗した場合の一連の遷移:
    //    end-file(eof) → rearm_after_eof → prepare_replace(false) → arm → 初回失敗
    //    → 1 回だけ再送予約・実行許可（can_execute_load_retry + spec_for）→ 2 回目は再送打ち切り
    let t5 = TerminalTracker::default();
    let mut retry = super::LoadRetryState::default();
    assert!(t5.on_end_file("eof"));
    t5.rearm_after_eof();
    assert!(
        !t5.prepare_replace(),
        "--keep-open=no の EOF 後はアンロード済みのため pending_replaces を積まない"
    );
    let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let opts = serde_json::json!({ "start": "0" });
    retry.arm(url, opts.clone());
    assert!(t5.on_end_file("error"));
    let retry_gen = retry
        .begin_retry()
        .expect("初回ロード失敗で 1 回だけ自動再送を予約できるべき");
    t5.clear_ended_reason();
    assert!(super::can_execute_load_retry(3, 3, false));
    assert_eq!(retry.spec_for(retry_gen), Some((url.to_string(), opts)));
    t5.mark_loading_started();
    // 世代不一致または IPC 切断時は再送を実行しない
    assert!(!super::can_execute_load_retry(4, 3, false));
    assert!(!super::can_execute_load_retry(3, 3, true));
    // 再送も失敗した場合は 2 回目の再送を行わず終端へ進む
    assert!(t5.on_end_file("error"));
    assert!(retry.begin_retry().is_none());
}

/// 全インスタンス既定で `--ontop=yes`・`--border=no`・`--geometry=...`・
/// `--auto-window-resize=no`・`--force-window=yes` が起動引数へ付与される。
#[test]
fn mpv_args_includes_auto_window_resize_no_and_force_window_for_all_instances() {
    let socket = Path::new("sock");

    let opts = base_spawn_opts();
    let args = mpv_args(&opts, socket, None);
    assert!(args.contains(&"--ontop=yes".to_string()));
    assert!(args.contains(&"--border=no".to_string()));
    assert!(args.contains(&"--geometry=480x270-40-40".to_string()));
    assert!(args.contains(&"--auto-window-resize=no".to_string()));
    assert!(args.contains(&"--force-window=yes".to_string()));

    let mut custom_geo = base_spawn_opts();
    custom_geo.window_geometry = "640x360+100+100".to_string();
    let custom_args = mpv_args(&custom_geo, socket, None);
    assert!(custom_args.contains(&"--geometry=640x360+100+100".to_string()));

    // extra_args は末尾に置かれ、必要なら上書きできる
    let mut override_opts = base_spawn_opts();
    override_opts.extra_args = Some("--auto-window-resize=yes".to_string());
    let override_args = mpv_args(&override_opts, socket, None);
    let pos_default = override_args
        .iter()
        .position(|a| a == "--auto-window-resize=no")
        .unwrap();
    let pos_override = override_args
        .iter()
        .position(|a| a == "--auto-window-resize=yes")
        .unwrap();
    assert!(pos_override > pos_default);
}

/// DEMUX-03（Issue #241・仕様決定 C）: `--demuxer-max-bytes` / `--demuxer-max-back-bytes` と
/// 常時付与の `--load-stats-overlay=no` が展開され、`None`（`"mpv"` 相当）時は上限引数を省略し、
/// `mpv.extra_args` が末尾に置かれて後勝ち上書きできる。
#[test]
fn mpv_args_demuxer_limits_and_stats_overlay_before_extra_args() {
    let socket = Path::new("sock");

    // 既定値（48MiB / 16MiB）と常時 --load-stats-overlay=no
    let default_args = mpv_args(&base_spawn_opts(), socket, None);
    assert!(default_args.contains(&"--demuxer-max-bytes=48MiB".to_string()));
    assert!(default_args.contains(&"--demuxer-max-back-bytes=16MiB".to_string()));
    assert!(default_args.contains(&"--load-stats-overlay=no".to_string()));

    // "mpv" 相当（None）ではデマクサ上限引数を省略しつつ --load-stats-overlay=no は維持
    let mut mpv_default_opts = base_spawn_opts();
    mpv_default_opts.demuxer_max_bytes = None;
    mpv_default_opts.demuxer_max_back_bytes = None;
    let mpv_default_args = mpv_args(&mpv_default_opts, socket, None);
    assert!(
        !mpv_default_args
            .iter()
            .any(|a| a.starts_with("--demuxer-max-bytes=")),
        "None 時は --demuxer-max-bytes を省略すべき"
    );
    assert!(
        !mpv_default_args
            .iter()
            .any(|a| a.starts_with("--demuxer-max-back-bytes=")),
        "None 時は --demuxer-max-back-bytes を省略すべき"
    );
    assert!(mpv_default_args.contains(&"--load-stats-overlay=no".to_string()));

    // extra_args はデマクサ上限と --load-stats-overlay=no より後ろに配置される（後勝ち上書き）
    let mut override_opts = base_spawn_opts();
    override_opts.extra_args = Some(
        "--demuxer-max-bytes=512MiB --demuxer-max-back-bytes=256MiB --load-stats-overlay=yes"
            .to_string(),
    );
    let override_args = mpv_args(&override_opts, socket, None);
    let pos_max = override_args
        .iter()
        .position(|a| a == "--demuxer-max-bytes=48MiB")
        .unwrap();
    let pos_max_override = override_args
        .iter()
        .position(|a| a == "--demuxer-max-bytes=512MiB")
        .unwrap();
    let pos_back = override_args
        .iter()
        .position(|a| a == "--demuxer-max-back-bytes=16MiB")
        .unwrap();
    let pos_back_override = override_args
        .iter()
        .position(|a| a == "--demuxer-max-back-bytes=256MiB")
        .unwrap();
    let pos_stats = override_args
        .iter()
        .position(|a| a == "--load-stats-overlay=no")
        .unwrap();
    let pos_stats_override = override_args
        .iter()
        .position(|a| a == "--load-stats-overlay=yes")
        .unwrap();
    assert!(pos_max_override > pos_max);
    assert!(pos_back_override > pos_back);
    assert!(pos_stats_override > pos_stats);
}

/// FR-103（仕様決定 EJ）: `OBSERVED_PROPERTIES` に `fullscreen` が重複なし ID で含まれる。
#[test]
fn observed_properties_includes_fullscreen() {
    let mut ids = std::collections::HashSet::new();
    let mut has_fullscreen = false;
    for (id, name) in super::OBSERVED_PROPERTIES {
        assert!(
            ids.insert(*id),
            "OBSERVED_PROPERTIES の ID {id} が重複している"
        );
        if *name == "fullscreen" {
            has_fullscreen = true;
        }
    }
    assert!(has_fullscreen, "OBSERVED_PROPERTIES に fullscreen が必要");
}

/// 自動再起動（`respawn`）の実行時復元プロパティ一覧に、
/// 再起動前がフルスクリーンだった場合のみ `fullscreen=true` が含まれる。
#[test]
fn respawn_restore_properties_includes_fullscreen_only_when_active() {
    let snap = crate::model::PlayerState {
        instance_id: 1,
        video_id: "vid00000000".to_string(),
        pause: false,
        position: 12.0,
        duration: 120.0,
        fps: 30.0,
        state: crate::model::PlayStatus::Playing,
        volume: 80.0,
        mute: false,
        speed: 1.25,
        media_title: "title".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: "auto".to_string(),
        is_live: false,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };

    let mut st = super::FullscreenTrackState {
        active: true,
        explicit_exit_gen: 0,
    };
    let was_fs = st.take_for_respawn();
    assert!(was_fs);

    let props_fs = super::respawn_restore_properties(&snap, was_fs);
    assert!(props_fs.contains(&("fullscreen", json!(true))));

    let props_normal = super::respawn_restore_properties(&snap, false);
    assert!(props_normal.iter().all(|(name, _)| *name != "fullscreen"));
}

/// `load_video_inner` がフルスクリーン状態のスナップショットを取得した後に
/// 一括整列（`Tile`）等の明示的なフルスクリーン解除が割り込んだ場合、明示解除世代の不一致により
/// `load_video_inner` 側のフルスクリーン再保証を抑止する。
#[test]
fn fullscreen_reassert_suppressed_when_explicit_exit_interrupts() {
    let mut st = super::FullscreenTrackState {
        active: true,
        explicit_exit_gen: 0,
    };

    // 1. 割り込みなし、またはワーカー側の自動解除通知だけなら再保証を許可する
    let (was_fs, exit_gen) = st.snapshot_for_load();
    assert!(was_fs);
    assert!(st.should_reassert_fullscreen(was_fs, exit_gen));
    st.on_fullscreen_change(false);
    assert!(st.should_reassert_fullscreen(was_fs, exit_gen));

    // 2. スナップショット取得後に明示解除が割り込んだら再保証を抑止する
    st.active = true;
    let (was_fs2, exit_gen2) = st.snapshot_for_load();
    st.mark_explicit_exit();
    assert!(!st.active);
    assert!(!st.should_reassert_fullscreen(was_fs2, exit_gen2));

    // 3. もともとフルスクリーンでなかった場合は再保証しない
    let (was_fs3, exit_gen3) = st.snapshot_for_load();
    assert!(!was_fs3);
    assert!(!st.should_reassert_fullscreen(was_fs3, exit_gen3));
}

/// V41-PERF-002: `frame-drop-count` IPC 応答値のパース（非負整数・浮動小数・負数/非数除外）。
#[test]
fn v41_perf_002_parse_frame_drop_count_handles_integer_float_and_invalid() {
    assert_eq!(super::parse_frame_drop_count(&json!(0)), Some(0));
    assert_eq!(super::parse_frame_drop_count(&json!(42)), Some(42));
    assert_eq!(super::parse_frame_drop_count(&json!(3.0)), Some(3));
    assert_eq!(super::parse_frame_drop_count(&json!(-1)), None);
    assert_eq!(super::parse_frame_drop_count(&json!(-0.5)), None);
    assert_eq!(super::parse_frame_drop_count(&json!(null)), None);
    assert_eq!(super::parse_frame_drop_count(&json!("12")), None);
}

/// V41-CANCEL-001: `SpawnPumpGuard` は Drop 時に `event_pump` 相当タスクを中断して強参照サイクルを断ち、
/// `disarm()` 後は Drop してもタスクを中断しない。
#[tokio::test]
async fn v41_cancel_001_spawn_pump_guard_aborts_on_drop_and_disarms_on_success() {
    // 1. disarm せず Drop された場合: タスクが中断され強参照保持中の Arc が解放される
    let token = std::sync::Arc::new(());
    let weak = std::sync::Arc::downgrade(&token);
    let handle = tokio::spawn(async move {
        let _held = token;
        std::future::pending::<()>().await;
    });
    {
        let _guard = super::SpawnPumpGuard::new(handle.abort_handle());
    }
    let join_err = handle.await.expect_err("Drop によりタスクが中断されること");
    assert!(join_err.is_cancelled());
    assert!(
        weak.upgrade().is_none(),
        "中断後に強参照が解放されて循環参照が残らないこと"
    );

    // 2. disarm 後に Drop された場合: タスクは継続して正常完了できる
    let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
    let handle2 = tokio::spawn(async move { rx.await.unwrap_or(0) });
    {
        let mut guard = super::SpawnPumpGuard::new(handle2.abort_handle());
        guard.disarm();
    }
    let _ = tx.send(77);
    assert_eq!(handle2.await.expect("正常完了すること"), 77);
}

/// V42-FALLBACK-001: `load-manifest` 初回失敗時は待機なし `loadfile` フォールバックを
/// 最大 1 回だけ許可し、その後の `loadfile` 失敗では `load-manifest` へ戻らず無限ループしない。
#[test]
fn v42_fallback_001_manifest_failure_falls_back_once_to_loadfile_without_loop() {
    let mut retry = LoadRetryState::default();
    retry.arm_manifest(
        "https://www.youtube.com/watch?v=abc",
        json!({"start": "12.5"}),
    );
    assert!(retry.is_prefetched_manifest());

    // 1 回目失敗: 即時 loadfile フォールバック（true）
    let (gen1, is_manifest_fallback) = retry
        .begin_retry_or_fallback()
        .expect("load-manifest 初回失敗は loadfile へフォールバックすること");
    assert!(is_manifest_fallback);
    assert!(!retry.is_prefetched_manifest());
    assert_eq!(
        retry.spec_for(gen1),
        Some((
            "https://www.youtube.com/watch?v=abc".to_string(),
            json!({"start": "12.5"}),
        ))
    );

    // 2 回目失敗（フォールバック先 loadfile 失敗）: 通常 BJ 再送（false）へ合流し、load-manifest へ戻らない
    let (gen2, is_manifest_fallback_2) = retry
        .begin_retry_or_fallback()
        .expect("フォールバック後 loadfile の通常 BJ 再送へ合流すること");
    assert_eq!(gen2, gen1);
    assert!(!is_manifest_fallback_2);

    // 3 回目失敗: 打ち切り（無限ループしない）
    assert!(retry.begin_retry_or_fallback().is_none());
}

#[derive(Clone, Copy)]
enum MockManifestBehavior {
    Succeed,
    /// `load-manifest` / `loadfile` で遅延 `end-file("eof")` + アンロード `end-file("stop")` + `file-loaded` を送る。
    SucceedWithStaleEofAndStop,
    Fail403Async,
    RejectInvalidParamWithEndFile,
    /// `loadfile` に対して mpv エラー応答（`IpcError::Mpv`）を返す（ワーカー生存）。
    FailLoadfileMpvError,
    /// `loadfile` 受信時に応答を返さず即座に IPC 接続を閉じる。
    DisconnectOnLoadfile,
}

/// テスト用のモック IPC サーバ（Windows Named Pipe / Unix Domain Socket 両対応）。
async fn spawn_mock_ipc_worker(
    manifest_behavior: MockManifestBehavior,
) -> (
    super::IpcClient,
    tokio::sync::mpsc::Receiver<super::IpcEvent>,
    std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    tokio::sync::mpsc::Sender<String>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let (push_tx, mut push_rx) = tokio::sync::mpsc::channel::<String>(64);

    #[cfg(windows)]
    let (endpoint, server_handle) = {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::net::windows::named_pipe::ServerOptions;

        static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);
        let pipe = std::path::PathBuf::from(format!(
            r"\\.\pipe\ytb-player-test-{}-{}",
            std::process::id(),
            PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let server = ServerOptions::new().create(&pipe).unwrap();
        let received_srv = std::sync::Arc::clone(&received);
        let handle = tokio::spawn(async move {
            server.connect().await.unwrap();
            let (r, mut w) = tokio::io::split(server);
            let mut lines = BufReader::new(r).lines();
            let mut had_media = false;
            loop {
                tokio::select! {
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let req_id = v["request_id"].as_u64().unwrap();
                        let cmd = v["command"].clone();
                        let cmd_name = cmd[0].as_str().unwrap_or("").to_string();
                        received_srv.lock().unwrap().push(cmd);
                        if cmd_name == "load-manifest"
                            && matches!(manifest_behavior, MockManifestBehavior::RejectInvalidParamWithEndFile)
                        {
                            // `ytb-player` の `handle_load_manifest` と同様、既ロード時のみ
                            // 先頭に `end-file("stop")` を送出してから診断行・`end-file("error")`・
                            // `invalid parameter` 応答を返す。
                            let mut events = Vec::new();
                            if had_media {
                                events.push(json!({"event":"end-file","reason":"stop"}));
                            }
                            events.extend([
                                json!({"event":"start-file"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"ERROR: load-manifest failed: invalid manifest\n"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"youtube-dl failed\n"}),
                                json!({"event":"end-file","reason":"error"}),
                            ]);
                            for ev in events {
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                            had_media = false;
                            let reply = json!({"request_id": req_id, "error": "invalid parameter"});
                            if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if cmd_name == "loadfile"
                            && matches!(manifest_behavior, MockManifestBehavior::DisconnectOnLoadfile)
                        {
                            break;
                        }
                        if cmd_name == "loadfile"
                            && matches!(manifest_behavior, MockManifestBehavior::FailLoadfileMpvError)
                        {
                            let reply = json!({"request_id": req_id, "error": "invalid parameter"});
                            if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let reply = json!({"request_id": req_id, "error": "success"});
                        if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                            break;
                        }
                        if cmd_name == "load-manifest"
                            && matches!(manifest_behavior, MockManifestBehavior::Fail403Async)
                        {
                            // 実機 ytb-player / mpv 同様、置換元の旧ファイル終了 (stop) を先に出してから
                            // 新規 load-manifest の 403 診断行・終端印・end-file(error) を送出する。
                            let events = [
                                json!({"event":"end-file","reason":"stop"}),
                                json!({"event":"start-file"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"ERROR: load-manifest failed: HTTP 403 Forbidden\n"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"youtube-dl failed\n"}),
                                json!({"event":"end-file","reason":"error"}),
                            ];
                            for ev in events {
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                        } else if cmd_name == "loadfile" || cmd_name == "load-manifest" {
                            if matches!(
                                manifest_behavior,
                                MockManifestBehavior::SucceedWithStaleEofAndStop
                            ) {
                                let events = [
                                    json!({"event":"end-file","reason":"eof"}),
                                    json!({"event":"end-file","reason":"stop"}),
                                    json!({"event":"file-loaded"}),
                                ];
                                for ev in events {
                                    let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                                }
                            } else {
                                had_media = true;
                                let ev = json!({"event":"file-loaded"});
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                        }
                    }
                    pushed = push_rx.recv() => {
                        let Some(ev) = pushed else { break };
                        if ev.contains("\"file-loaded\"") {
                            had_media = true;
                        }
                        if w.write_all((ev + "\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        (pipe, handle)
    };

    #[cfg(unix)]
    let (endpoint, server_handle) = {
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mock.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let received_srv = std::sync::Arc::clone(&received);
        let handle = tokio::spawn(async move {
            let _keep_dir = dir;
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = BufReader::new(r).lines();
            let mut had_media = false;
            loop {
                tokio::select! {
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let req_id = v["request_id"].as_u64().unwrap();
                        let cmd = v["command"].clone();
                        let cmd_name = cmd[0].as_str().unwrap_or("").to_string();
                        received_srv.lock().unwrap().push(cmd);
                        if cmd_name == "load-manifest"
                            && matches!(manifest_behavior, MockManifestBehavior::RejectInvalidParamWithEndFile)
                        {
                            let mut events = Vec::new();
                            if had_media {
                                events.push(json!({"event":"end-file","reason":"stop"}));
                            }
                            events.extend([
                                json!({"event":"start-file"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"ERROR: load-manifest failed: invalid manifest\n"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"youtube-dl failed\n"}),
                                json!({"event":"end-file","reason":"error"}),
                            ]);
                            for ev in events {
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                            had_media = false;
                            let reply = json!({"request_id": req_id, "error": "invalid parameter"});
                            if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if cmd_name == "loadfile"
                            && matches!(manifest_behavior, MockManifestBehavior::DisconnectOnLoadfile)
                        {
                            break;
                        }
                        if cmd_name == "loadfile"
                            && matches!(manifest_behavior, MockManifestBehavior::FailLoadfileMpvError)
                        {
                            let reply = json!({"request_id": req_id, "error": "invalid parameter"});
                            if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let reply = json!({"request_id": req_id, "error": "success"});
                        if w.write_all((reply.to_string() + "\n").as_bytes()).await.is_err() {
                            break;
                        }
                        if cmd_name == "load-manifest"
                            && matches!(manifest_behavior, MockManifestBehavior::Fail403Async)
                        {
                            // 実機 ytb-player / mpv 同様、置換元の旧ファイル終了 (stop) を先に出してから
                            // 新規 load-manifest の 403 診断行・終端印・end-file(error) を送出する。
                            let events = [
                                json!({"event":"end-file","reason":"stop"}),
                                json!({"event":"start-file"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"ERROR: load-manifest failed: HTTP 403 Forbidden\n"}),
                                json!({"event":"log-message","prefix":"ytdl_hook","level":"error","text":"youtube-dl failed\n"}),
                                json!({"event":"end-file","reason":"error"}),
                            ];
                            for ev in events {
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                        } else if cmd_name == "loadfile" || cmd_name == "load-manifest" {
                            if matches!(
                                manifest_behavior,
                                MockManifestBehavior::SucceedWithStaleEofAndStop
                            ) {
                                let events = [
                                    json!({"event":"end-file","reason":"eof"}),
                                    json!({"event":"end-file","reason":"stop"}),
                                    json!({"event":"file-loaded"}),
                                ];
                                for ev in events {
                                    let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                                }
                            } else {
                                had_media = true;
                                let ev = json!({"event":"file-loaded"});
                                let _ = w.write_all((ev.to_string() + "\n").as_bytes()).await;
                            }
                        }
                    }
                    pushed = push_rx.recv() => {
                        let Some(ev) = pushed else { break };
                        if ev.contains("\"file-loaded\"") {
                            had_media = true;
                        }
                        if w.write_all((ev + "\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        (sock, handle)
    };

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(32);
    let client = super::IpcClient::connect(&endpoint, ev_tx).await.unwrap();
    (client, ev_rx, received, push_tx, server_handle)
}

/// V42-E2E-001: ライブ配信（duration == 0.0）再生中の `InFlight` 合流による
/// `load-manifest`（`start_sec > 0.0`）送出、および 403 失敗時の
/// `LOAD_RETRY_DELAY`（1500ms）なし 1 回 `loadfile` フォールバックを実証する。
#[tokio::test]
async fn v42_e2e_inflight_coalesce_resume_and_403_zero_wait_loadfile_fallback() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let hook: super::PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let release = Arc::clone(&release);
        Arc::new(move |key, _timeout| {
            calls.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.notified().await;
                Ok(super::super::prefetch::PrefetchedManifest {
                    manifest: super::super::prefetch::IpcManifestPayload {
                        video: super::super::prefetch::IpcManifestStreamSource {
                            url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                            headers: BTreeMap::new(),
                            ext: "mp4".to_string(),
                            protocol: "https".to_string(),
                            codec: "av01".to_string(),
                            width: Some(1920),
                            height: Some(1080),
                            fps: Some(60.0),
                        },
                        audio: None,
                        duration_seconds: Some(120.0),
                        is_live: None,
                        subtitles: Vec::new(),
                        title: "Next".to_string(),
                        source_url: None,
                    },
                    expires_at: Instant::now() + Duration::from_secs(600),
                    vod_cacheable: true,
                    evicted: std::sync::Arc::default(),
                })
            })
        })
    };

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Fail403Async).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        Some(hook),
    )
    .await;

    // 1. file-loaded 前に set_queue しても先読みは起動しない（1 本目 TTFF 非干渉）
    assert!(player.set_queue(vec![arm(1, "VID_B")], false, None));
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. ライブ配信（duration == 0.0）の file-loaded 到達で先読みが InFlight 起動する
    let mut loaded_rx = player.subscribe_file_loaded();
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("1 本目 file-loaded 到達");
    assert_eq!(player.snapshot().duration, 0.0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. InFlight 中にレジューム位置付き switch_video を呼ぶと、二重起動せず合流して
    //    load-manifest (start=33.5) を送り、403 失敗後に LOAD_RETRY_DELAY(1500ms) なしで
    //    即座に loadfile へ 1 回フォールバックして file-loaded へ到達する
    let switch_start = Instant::now();
    let switch_task = {
        let p = Arc::clone(&player);
        tokio::spawn(async move { p.switch_video("VID_B", 33.5).await })
    };
    tokio::task::yield_now().await;
    release.notify_one();
    switch_task.await.unwrap().expect("switch_video 成功");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "InFlight 合流により switch 時点で yt-dlp 二重起動が起きないこと"
    );
    // PlayerManager::switch と同じく切替直後に旧武装キューを解除する
    assert!(player.set_queue(Vec::new(), false, None));

    // 403 フォールバック後の loadfile が file-loaded へ到達するまで待機
    tokio::time::timeout(Duration::from_millis(900), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("LOAD_RETRY_DELAY(1500ms) を挟まず即時 loadfile フォールバックで回復すること");
    assert!(
        switch_start.elapsed() < Duration::from_millis(1200),
        "403 フォールバックが LOAD_RETRY_DELAY なしで完了すること"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "InFlight 合流により yt-dlp 二重起動が起きないこと"
    );

    let cmds = received.lock().unwrap().clone();
    let manifest_cmd = cmds
        .iter()
        .find(|c| c[0] == "load-manifest")
        .expect("load-manifest が送出されていること");
    assert_eq!(manifest_cmd[2], json!("replace"));
    assert_eq!(manifest_cmd[3], json!({"start": "33.5"}));

    let loadfile_cmds: Vec<_> = cmds.iter().filter(|c| c[0] == "loadfile").collect();
    assert_eq!(
        loadfile_cmds.len(),
        1,
        "403 失敗時に loadfile フォールバックが厳密に 1 回だけ送出されること"
    );
    assert_eq!(
        loadfile_cmds[0][1],
        json!("https://www.youtube.com/watch?v=VID_B")
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// V42-E2E-002: `player.backend == "mpv"` 選択時は先読み `yt-dlp` を 0 回起動とし、
/// 従来どおり `loadfile` のみを送出する（M5・非対象契約の担保）。
#[tokio::test]
async fn v42_e2e_mpv_backend_never_prefetches_and_always_uses_loadfile() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let calls = Arc::new(AtomicUsize::new(0));
    let hook: super::PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_key, _timeout| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(super::super::prefetch::PrefetchError::Cancelled) })
        })
    };

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, ipc, ev_rx, None, Some(hook))
            .await;

    let mut loaded_rx = player.subscribe_file_loaded();
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    assert!(player.set_queue(vec![arm(1, "VID_B")], false, None));
    assert!(player.subscribe_prefetch_settled().is_none());
    player.switch_video("VID_B", 0.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let cmds = received.lock().unwrap().clone();
    assert!(cmds.iter().all(|c| c[0] != "load-manifest"));
    assert!(cmds.iter().any(|c| c[0] == "loadfile"));

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// V42-E2E-003: `--keep-open=yes` の短尺動画 EOF（`eof-reached=true` 直後に `pause=true`）で
/// 武装済み次項目の `InFlight` 先読みを殺さず、`continue_video` が合流して `load-manifest` を
/// 送出すること（非武装 EOF の `rearm_after_eof` では `InFlight` がキャンセルされること）を検証する。
#[tokio::test]
async fn v42_e2e_eof_keep_open_preserves_inflight_for_continue_video_coalescing() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let hook: super::PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let release = Arc::clone(&release);
        Arc::new(move |key, _timeout| {
            calls.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.notified().await;
                Ok(super::super::prefetch::PrefetchedManifest {
                    manifest: super::super::prefetch::IpcManifestPayload {
                        video: super::super::prefetch::IpcManifestStreamSource {
                            url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                            headers: BTreeMap::new(),
                            ext: "mp4".to_string(),
                            protocol: "https".to_string(),
                            codec: "av01".to_string(),
                            width: Some(1920),
                            height: Some(1080),
                            fps: Some(60.0),
                        },
                        audio: None,
                        duration_seconds: Some(60.0),
                        is_live: None,
                        subtitles: Vec::new(),
                        title: "Next".to_string(),
                        source_url: None,
                    },
                    expires_at: Instant::now() + Duration::from_secs(600),
                    vod_cacheable: true,
                    evicted: std::sync::Arc::default(),
                })
            })
        })
    };

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        Some(hook),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    let mut ended_rx = player.subscribe_ended();

    assert!(player.set_queue(vec![arm(1, "VID_B")], false, None));
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 実機マルチスレッド Tokio の最悪競合順序を再現:
    // 1. eof-reached=true 到着 -> ended_rx で即起床 -> sleep なしで take_next_for_end が VID_B をポップ
    // 2. continue_video 到達前に pause=true が到着（armed.peek_next() は既に None）
    // 3. それでも先行保護により InFlight(VID_B) が生存し、continue_video が load-manifest へ合流する
    push_tx
        .send(
            json!({"event":"property-change","id":1,"name":"eof-reached","data":true}).to_string(),
        )
        .await
        .unwrap();
    let sig = tokio::time::timeout(Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("eof 終端通知")
        .unwrap();
    assert_eq!(sig.reason, "eof");
    assert!(sig.kept_open);

    let next = player
        .take_next_for_end(&sig.reason, "VID_A")
        .expect("次項目が取り出せること");
    assert_eq!(next.video_id, "VID_B");

    // 武装キューが空になった後に pause=true が到着しても、合流予定の InFlight を潰さないこと
    push_tx
        .send(json!({"event":"property-change","id":2,"name":"pause","data":true}).to_string())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let continue_task = {
        let p = Arc::clone(&player);
        tokio::spawn(async move { p.continue_video("VID_B", 0.0, "eof", true).await })
    };
    tokio::task::yield_now().await;
    release.notify_one();
    continue_task
        .await
        .unwrap()
        .expect("continue_video が InFlight 合流で成功すること");

    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let cmds = received.lock().unwrap().clone();
    let manifest_cmd = cmds
        .iter()
        .find(|c| c[0] == "load-manifest")
        .expect("EOF 後の continue_video が InFlight へ合流して load-manifest を送出すること");
    assert_eq!(
        manifest_cmd[1]["source_url"],
        json!("https://www.youtube.com/watch?v=VID_B")
    );
    assert!(
        cmds.iter().all(|c| c[0] != "loadfile"),
        "合流成功時は loadfile へ落ちないこと"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// V42-E2E-004: ワーカーが `load-manifest` へ同期 `invalid parameter` と `end-file("error")` を
/// 返した場合でも、`switch_video` が誤終端・失敗せず待機なし `loadfile` フォールバックで回復すること。
#[tokio::test]
async fn v42_e2e_sync_invalid_parameter_on_load_manifest_recovers_via_loadfile_fallback() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let hook: super::PrefetchResolverHook = Arc::new(move |key, _timeout| {
        Box::pin(async move {
            Ok(super::super::prefetch::PrefetchedManifest {
                manifest: super::super::prefetch::IpcManifestPayload {
                    video: super::super::prefetch::IpcManifestStreamSource {
                        url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        headers: BTreeMap::new(),
                        ext: "mp4".to_string(),
                        protocol: "https".to_string(),
                        codec: "av01".to_string(),
                        width: Some(1920),
                        height: Some(1080),
                        fps: Some(60.0),
                    },
                    audio: None,
                    duration_seconds: Some(60.0),
                    is_live: None,
                    subtitles: Vec::new(),
                    title: "Rejected".to_string(),
                    source_url: None,
                },
                expires_at: Instant::now() + Duration::from_secs(600),
                vod_cacheable: true,
                evicted: std::sync::Arc::default(),
            })
        })
    });

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::RejectInvalidParamWithEndFile).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        Some(hook),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    let mut ended_rx = player.subscribe_ended();
    let mut prefetch_rx = player.subscribe_prefetch_settled().unwrap();

    assert!(player.set_queue(vec![arm(1, "VID_B")], false, None));
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
        while *prefetch_rx.borrow() != super::PrefetchStatus::Ready("VID_B".to_string()) {
            prefetch_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // `load-manifest` が同期 invalid parameter を返しても switch_video は成功し、
    // end-file("stop") を誤終端せず待機なし loadfile フォールバックで file-loaded へ到達する
    player
        .switch_video("VID_B", 0.0)
        .await
        .expect("同期 invalid parameter でもフォールバック委譲で switch_video が成功すること");
    tokio::time::timeout(Duration::from_millis(900), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("ゼロ待機 loadfile フォールバックで回復すること");

    assert!(
        ended_rx.try_recv().is_err(),
        "置換に伴う end-file(stop) が誤終端として送出されないこと"
    );
    let cmds = received.lock().unwrap().clone();
    assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 1);
    assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 1);

    // PO Token 更新記録で ytdl_verbose_enabled がリセットされることも確認
    player
        .ytdl_verbose_enabled
        .store(true, std::sync::atomic::Ordering::Release);
    player.record_worker_ytdl_applied(super::super::DEFAULT_YTDL_FORMAT, Some("web.gvs+TOK"));
    assert!(
        !player
            .ytdl_verbose_enabled
            .load(std::sync::atomic::Ordering::Acquire),
        "ytdl-raw-options set/clr 後は verbose 再付与フラグがリセットされること"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// V42-E2E-005: `/settings` 全体画質適用が `explicit_format` をラッチしないこと、
/// および `load-manifest` バッチ送信でワーカーへ最新 `ytdl-format` / `po_token` と `source_url` を同期すること。
#[tokio::test]
async fn v42_e2e_global_quality_no_latch_and_load_manifest_syncs_ytdl() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let db = crate::db::Db::connect_in_memory().expect("in-memory db");
    db.setting_set(crate::yt::SETTING_QUALITY_FORMAT, "bv*[height<=720]+ba/b")
        .unwrap();
    let seen_keys: Arc<Mutex<Vec<super::PrefetchKey>>> = Arc::new(Mutex::new(Vec::new()));
    let hook: super::PrefetchResolverHook = {
        let seen_keys = Arc::clone(&seen_keys);
        Arc::new(move |key, _timeout| {
            seen_keys.lock().unwrap().push(key.clone());
            Box::pin(async move {
                Ok(super::super::prefetch::PrefetchedManifest {
                    manifest: super::super::prefetch::IpcManifestPayload {
                        video: super::super::prefetch::IpcManifestStreamSource {
                            url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                            headers: BTreeMap::new(),
                            ext: "mp4".to_string(),
                            protocol: "https".to_string(),
                            codec: "av01".to_string(),
                            width: Some(854),
                            height: Some(480),
                            fps: Some(30.0),
                        },
                        audio: None,
                        duration_seconds: Some(60.0),
                        is_live: None,
                        subtitles: Vec::new(),
                        title: "Next Video".to_string(),
                        source_url: None,
                    },
                    expires_at: Instant::now() + Duration::from_secs(600),
                    vod_cacheable: true,
                    evicted: std::sync::Arc::default(),
                })
            })
        })
    };

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx = super::PrefetchContext {
        db: db.clone(),
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        Some(ctx),
        Some(hook),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    let mut prefetch_rx = player.subscribe_prefetch_settled().unwrap();

    // 1. `/settings` 全体画質適用では explicit_format をラッチしない
    player
        .apply_global_quality("bv*[height<=720]+ba/b")
        .await
        .expect("全体画質適用成功");
    assert!(
        player.explicit_format.lock().unwrap().is_none(),
        "全体画質適用で explicit_format がラッチされないこと"
    );

    // 2. 全体画質 + PO Token 更新後、先読みは最新の quality.format (480p) と po_token を使用すること
    db.setting_set(crate::yt::SETTING_QUALITY_FORMAT, "bv*[height<=480]+ba/b")
        .unwrap();
    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+NEXTTOKEN")
        .unwrap();
    player.reevaluate_prefetch();
    assert!(player.set_queue(vec![arm(1, "VID_NEXT")], false, None));
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
        while *prefetch_rx.borrow() != super::PrefetchStatus::Ready("VID_NEXT".to_string()) {
            prefetch_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    {
        let keys = seen_keys.lock().unwrap();
        let last = keys.last().expect("先読みキーが記録されていること");
        assert_eq!(last.ytdl_format, "bv*[height<=480]+ba/b");
        assert_eq!(last.po_token.as_deref(), Some("web.gvs+NEXTTOKEN"));
    }

    // 3. load-manifest 遷移バッチに ytdl-format / ytdl-raw-options 同期と source_url が含まれること
    received.lock().unwrap().clear();
    player
        .switch_video("VID_NEXT", 0.0)
        .await
        .expect("switch_video 成功");
    let cmds = received.lock().unwrap().clone();
    assert!(
        cmds.iter().any(|c| c[0] == "set_property"
            && c[1] == "ytdl-format"
            && c[2] == "bv*[height<=480]+ba/b"),
        "load-manifest 遷移で ytdl-format がワーカーへ同期されること: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| c[0] == "change-list" && c[1] == "ytdl-raw-options" && c[2] == "set"),
        "load-manifest 遷移で po_token がワーカーへ同期されること: {cmds:?}"
    );
    let manifest_cmd = cmds
        .iter()
        .find(|c| c[0] == "load-manifest")
        .expect("load-manifest が送出されること");
    assert_eq!(
        manifest_cmd[1]["source_url"],
        json!("https://www.youtube.com/watch?v=VID_NEXT")
    );

    // 4. 再度の `/settings` 全体画質適用でも explicit_format はラッチされず新画質でリロードされること
    received.lock().unwrap().clear();
    db.setting_set(crate::yt::SETTING_QUALITY_FORMAT, "bv*[height<=1080]+ba/b")
        .unwrap();
    player
        .apply_global_quality("bv*[height<=1080]+ba/b")
        .await
        .expect("全体画質再適用成功");
    assert!(player.explicit_format.lock().unwrap().is_none());
    let reload_cmds = received.lock().unwrap().clone();
    assert!(
        reload_cmds.iter().any(|c| c[0] == "set_property"
            && c[1] == "ytdl-format"
            && c[2] == "bv*[height<=1080]+ba/b"),
        "全体画質変更で新画質へリロードされること: {reload_cmds:?}"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// Issue #426 回帰テスト: `PrefetchSlot::Ready` ヒット時の `--keep-open=yes` 連続再生で
/// `eof-reached=true` → `load-manifest` → 遅延 `end-file("eof")` + アンロード `end-file("stop")`
/// が連続到着しても `end-file("stop")` が終端誤認されず、Track 1 → Track 2 → Track 3 が
/// 1 曲飛ばしなく順番に再生されることを検証する。
#[tokio::test]
async fn issue426_ready_prefetch_keep_open_eof_does_not_skip_track() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    let calls = Arc::new(AtomicUsize::new(0));
    let resolved_notify = Arc::new(Notify::new());
    let hook: super::PrefetchResolverHook = {
        let calls = Arc::clone(&calls);
        let resolved_notify = Arc::clone(&resolved_notify);
        Arc::new(move |key, _timeout| {
            calls.fetch_add(1, Ordering::SeqCst);
            let resolved_notify = Arc::clone(&resolved_notify);
            Box::pin(async move {
                let manifest = super::super::prefetch::PrefetchedManifest {
                    manifest: super::super::prefetch::IpcManifestPayload {
                        video: super::super::prefetch::IpcManifestStreamSource {
                            url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                            headers: BTreeMap::new(),
                            ext: "mp4".to_string(),
                            protocol: "https".to_string(),
                            codec: "av01".to_string(),
                            width: Some(1920),
                            height: Some(1080),
                            fps: Some(60.0),
                        },
                        audio: None,
                        duration_seconds: Some(60.0),
                        is_live: None,
                        subtitles: Vec::new(),
                        title: key.video_id.clone(),
                        source_url: None,
                    },
                    expires_at: Instant::now() + Duration::from_secs(600),
                    vod_cacheable: true,
                    evicted: std::sync::Arc::default(),
                };
                resolved_notify.notify_waiters();
                Ok(manifest)
            })
        })
    };

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::SucceedWithStaleEofAndStop).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        Some(hook),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    let mut ended_rx = player.subscribe_ended();

    // Track 1 再生中としてキューに Track 2 (VID_2) と Track 3 (VID_3) を武装する
    assert!(player.set_queue(vec![arm(2, "VID_2"), arm(3, "VID_3")], false, None));
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    // VID_2 の先読みが Ready 状態へ完了するまで待機する
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 1 {
            resolved_notify.notified().await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Track 1 の自然終端 (keep-open=yes)
    push_tx
        .send(
            json!({"event":"property-change","id":1,"name":"eof-reached","data":true}).to_string(),
        )
        .await
        .unwrap();
    let sig1 = tokio::time::timeout(Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("Track 1 の eof 終端通知")
        .unwrap();
    assert_eq!(sig1.reason, "eof");
    assert!(sig1.kept_open);

    let next1 = player
        .take_next_for_end(&sig1.reason, "VID_1")
        .expect("Track 2 が取り出せること");
    assert_eq!(next1.video_id, "VID_2");

    // Ready ヒットで load-manifest を送出（モックが遅延 end-file("eof") + end-file("stop") + file-loaded を返す）
    player
        .continue_video("VID_2", 0.0, &sig1.reason, sig1.kept_open)
        .await
        .expect("Track 2 の continue_video が成功すること");

    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    // end-file("stop") が誤って終端通知（1 曲飛ばし）を発火していないこと
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        ended_rx.try_recv().is_err(),
        "Track 2 遷移時の end-file(eof/stop) が誤終端として発火してはいけない"
    );

    // Track 2 の自然終端 (keep-open=yes) → Track 3 へ正しく遷移する
    push_tx
        .send(
            json!({"event":"property-change","id":1,"name":"eof-reached","data":true}).to_string(),
        )
        .await
        .unwrap();
    let sig2 = tokio::time::timeout(Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("Track 2 の eof 終端通知")
        .unwrap();
    assert_eq!(sig2.reason, "eof");
    assert!(sig2.kept_open);

    let next2 = player
        .take_next_for_end(&sig2.reason, "VID_2")
        .expect("Track 3 が取り出せること");
    assert_eq!(next2.video_id, "VID_3");

    player
        .continue_video("VID_3", 0.0, &sig2.reason, sig2.kept_open)
        .await
        .expect("Track 3 の continue_video が成功すること");

    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 3 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    let cmds = received.lock().unwrap().clone();
    let manifest_urls: Vec<&str> = cmds
        .iter()
        .filter(|c| c[0] == "load-manifest")
        .filter_map(|c| c[1]["source_url"].as_str())
        .collect();
    assert_eq!(
        manifest_urls,
        vec![
            "https://www.youtube.com/watch?v=VID_2",
            "https://www.youtube.com/watch?v=VID_3",
        ],
        "Track 2 と Track 3 が欠落せず順番に load-manifest で再生されること: {cmds:?}"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// ライブ配信（duration == 0.0）では `file-loaded` 後に `pause: true -> false` を受けても
/// `PlayStatus::Idle` へ戻らず `PlayStatus::Playing` へ復帰すること。
/// 未ロード時（`current_file_loaded == false`）は従来通り `PlayStatus::Idle` を維持する。
#[tokio::test]
async fn live_pause_resume_transitions_to_playing_when_file_loaded() {
    use std::time::Duration;

    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;

    // 1. 未ロード時は duration == 0.0 かつ pause=false で Idle のまま
    player.apply_property("pause", json!(true));
    assert_eq!(player.snapshot().state, crate::model::PlayStatus::Paused);
    player.apply_property("pause", json!(false));
    assert_eq!(player.snapshot().state, crate::model::PlayStatus::Idle);

    // 2. ライブ配信として file-loaded 到達（duration == 0.0 のまま）
    let mut loaded_rx = player.subscribe_file_loaded();
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("ライブ file-loaded 到達");
    assert_eq!(player.snapshot().duration, 0.0);

    // 3. 一時停止 -> 解除で Paused -> Playing へ遷移する
    player.apply_property("pause", json!(true));
    assert_eq!(player.snapshot().state, crate::model::PlayStatus::Paused);
    player.apply_property("pause", json!(false));
    assert_eq!(player.snapshot().state, crate::model::PlayStatus::Playing);

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// Issue #428: `respawn_restore_properties` と `respawn_sid_arg` は `"no"` を含め有効な `sid` を
/// すべて復元対象へ含め、不正値（`"invalid"` や起動引数で拒否される `"0"`）を除外すること。
#[test]
fn issue_428_respawn_restore_properties_and_sid_arg_restore_all_valid_sids() {
    let base_snap = |sid: &str| crate::model::PlayerState {
        instance_id: 1,
        video_id: "vid00000000".to_string(),
        pause: false,
        position: 12.0,
        duration: 120.0,
        fps: 30.0,
        state: crate::model::PlayStatus::Playing,
        volume: 80.0,
        mute: false,
        speed: 1.0,
        media_title: "title".to_string(),
        format: "best".to_string(),
        audio_device: "auto".to_string(),
        sub_tracks: Arc::from([]),
        sid: sid.to_string(),
        is_live: false,
        backend: crate::model::PlayerBackend::YtbPlayer,
    };

    let props_no = super::respawn_restore_properties(&base_snap("no"), false);
    assert!(
        props_no.contains(&("sid", json!("no"))),
        "extra_args に --sid=auto 等があっても自動再起動後に \"no\" を復元すること: {props_no:?}"
    );
    assert_eq!(super::respawn_sid_arg("no").as_deref(), Some("--sid=no"));

    let props_track = super::respawn_restore_properties(&base_snap("2"), false);
    assert!(
        props_track.contains(&("sid", json!(2))),
        "sid == \"2\" のときは数値 2 として復元すること: {props_track:?}"
    );
    assert_eq!(super::respawn_sid_arg("2").as_deref(), Some("--sid=2"));

    let props_auto = super::respawn_restore_properties(&base_snap("auto"), false);
    assert!(
        props_auto.contains(&("sid", json!("auto"))),
        "sid == \"auto\" のときは \"auto\" として復元すること: {props_auto:?}"
    );
    assert_eq!(
        super::respawn_sid_arg("auto").as_deref(),
        Some("--sid=auto")
    );

    let props_invalid = super::respawn_restore_properties(&base_snap("invalid"), false);
    assert!(
        props_invalid.iter().all(|(name, _)| *name != "sid"),
        "不正な sid 文字列は復元対象から除外すること: {props_invalid:?}"
    );
    assert_eq!(super::respawn_sid_arg("invalid"), None);
    assert_eq!(super::respawn_sid_arg("0"), None);
}

/// Issue #428: 初期 `sid == "no"`、同一動画の画質変更（`Quality`）での `sid` 維持、
/// および `switch_video` / `continue_video` での `"no"` リセットと外部 mpv への
/// `set_property("sid", "no")` 送出を検証する。
#[tokio::test]
async fn issue_428_sid_default_no_switch_reset_and_quality_reload_preserve() {
    use crate::model::PlayerAction;
    use std::time::Duration;

    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, ipc, ev_rx, None, None).await;

    // 1. 起動直後の既定値は "no"
    assert_eq!(player.snapshot().sid, "no");

    let mut loaded_rx = player.subscribe_file_loaded();
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 2. 字幕トラック 2 を選択した状態で同一動画の画質変更を行っても sid は維持される
    push_tx
        .send(json!({"event":"property-change","id":1,"name":"sid","data":2}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while player.snapshot().sid != "2" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    received.lock().unwrap().clear();
    player
        .control(&PlayerAction::Quality {
            format: "bestvideo[height<=720]+bestaudio/best".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        player.snapshot().sid,
        "2",
        "同一動画の画質変更では選択中の字幕を維持すること"
    );
    let quality_cmds = received.lock().unwrap().clone();
    assert!(
        !quality_cmds
            .iter()
            .any(|c| c == &json!(["set_property", "sid", "no"])),
        "画質変更リロードでは set_property(sid, no) を送出しないこと: {quality_cmds:?}"
    );

    // 3. switch_video では外部 mpv へ set_property("sid", "no") を送り、状態も "no" へ戻す
    received.lock().unwrap().clear();
    player.switch_video("VID_B", 0.0).await.unwrap();
    assert_eq!(player.snapshot().sid, "no");
    let switch_cmds = received.lock().unwrap().clone();
    assert!(
        switch_cmds
            .iter()
            .any(|c| c == &json!(["set_property", "sid", "no"])),
        "switch_video で外部 mpv へ set_property(sid, no) を送出すること: {switch_cmds:?}"
    );

    // 4. continue_video（連続再生遷移）でも同様に "no" へリセットする
    push_tx
        .send(json!({"event":"property-change","id":1,"name":"sid","data":3}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while player.snapshot().sid != "3" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    received.lock().unwrap().clear();
    player
        .continue_video("VID_C", 0.0, "eof", true)
        .await
        .unwrap();
    assert_eq!(player.snapshot().sid, "no");
    let continue_cmds = received.lock().unwrap().clone();
    assert!(
        continue_cmds
            .iter()
            .any(|c| c == &json!(["set_property", "sid", "no"])),
        "continue_video で外部 mpv へ set_property(sid, no) を送出すること: {continue_cmds:?}"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// Issue #453 (JTL-CORE-01): `observed_properties_for_backend` は ID 重複がなく、
/// `YtbPlayer` のみ `(14, "is-live")` を含み、外部 `Mpv` には含めないこと。
#[test]
fn jtl_core_01_observed_properties_include_is_live_only_for_ytb_player_without_duplicate_ids() {
    let ytb_props = super::observed_properties_for_backend(super::PlayerBackend::YtbPlayer);
    let mut ytb_ids = std::collections::HashSet::new();
    for (id, _) in &ytb_props {
        assert!(ytb_ids.insert(*id), "YtbPlayer 監視 ID {id} が重複している");
    }
    assert!(
        ytb_props.contains(&(14, "is-live")),
        "YtbPlayer 監視一覧に (14, \"is-live\") が含まれること"
    );

    let mpv_props = super::observed_properties_for_backend(super::PlayerBackend::Mpv);
    let mut mpv_ids = std::collections::HashSet::new();
    for (id, name) in &mpv_props {
        assert!(mpv_ids.insert(*id), "Mpv 監視 ID {id} が重複している");
        assert_ne!(
            *name, "is-live",
            "外部 mpv の必須監視バッチへ is-live を混ぜないこと"
        );
    }
}

/// Issue #453 (JTL-CORE-02): `apply_property("is-live", ...)`、動画切替リセット、
/// および `isLive` 欠落の旧形式 JSON からの `PlayerState` デシリアライズ既定値を検証する。
#[tokio::test]
async fn jtl_core_02_apply_property_is_live_and_video_switch_reset_and_legacy_json_default() {
    let legacy_json = json!({
        "instanceId": 1,
        "videoId": "VID_LEGACY",
        "pause": false,
        "position": 10.0,
        "duration": 100.0,
        "fps": 30.0,
        "state": "playing",
        "volume": 100.0,
        "speed": 1.0,
        "mediaTitle": "Legacy",
        "format": "best",
        "audioDevice": "auto",
        "subTracks": [],
        "sid": "no"
    });
    let deserialized: crate::model::PlayerState =
        serde_json::from_value(legacy_json).expect("isLive 欠落 JSON がデシリアライズできること");
    assert!(!deserialized.is_live);

    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;

    assert!(!player.snapshot().is_live);
    player.apply_property("is-live", json!(true));
    assert!(player.snapshot().is_live);
    player.apply_property("is-live", json!(false));
    assert!(!player.snapshot().is_live);

    // ライブ再生中から別動画へ切り替えた直後に is_live が false へリセットされること
    player.apply_property("is-live", json!(true));
    assert!(player.snapshot().is_live);
    player.switch_video("VID_B", 0.0).await.unwrap();
    assert!(
        !player.snapshot().is_live,
        "動画切替時に is_live が false へリセットされること"
    );

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// Issue #453 (JTL-CORE-03): `PlayerAction::JumpToLive` が `YtbPlayer` では `["jump-to-live"]`、
/// 外部 `Mpv` では `["seek", 100, "absolute-percent"]` を送信すること。
#[tokio::test]
async fn jtl_core_03_jump_to_live_action_dispatches_per_backend() {
    use crate::model::PlayerAction;

    // 1. YtbPlayer バックエンド
    let (ipc_ytb, ev_rx_ytb, received_ytb, push_tx_ytb, server_ytb) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ytb_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc_ytb,
        ev_rx_ytb,
        None,
        None,
    )
    .await;
    received_ytb.lock().unwrap().clear();
    ytb_player.control(&PlayerAction::JumpToLive).await.unwrap();
    let ytb_cmds = received_ytb.lock().unwrap().clone();
    assert_eq!(ytb_cmds, vec![json!(["jump-to-live"])]);
    ytb_player.abort_pump().await;
    drop(push_tx_ytb);
    server_ytb.abort();

    // 2. 外部 Mpv バックエンド
    let (ipc_mpv, ev_rx_mpv, received_mpv, push_tx_mpv, server_mpv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let mpv_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::Mpv,
        ipc_mpv,
        ev_rx_mpv,
        None,
        None,
    )
    .await;
    received_mpv.lock().unwrap().clear();
    mpv_player.control(&PlayerAction::JumpToLive).await.unwrap();
    let mpv_cmds = received_mpv.lock().unwrap().clone();
    assert_eq!(mpv_cmds, vec![json!(["seek", 100, "absolute-percent"])]);
    mpv_player.abort_pump().await;
    drop(push_tx_mpv);
    server_mpv.abort();
}

/// Issue #453 (JTL-CORE-04): `--keep-open=yes` のライブ配信が `eof-reached=true`（`PlayStatus::Ended`）
/// へ遷移した後、「ライブ先頭へ」復帰に伴う `eof-reached=false` + `pause=false` 通知で
/// `PlayStatus::Ended` に固着せず `PlayStatus::Playing` へ復帰すること。
#[tokio::test]
async fn jtl_core_04_eof_reached_false_after_ended_restores_playing_state_for_live_jump() {
    use crate::model::PlayStatus;

    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;

    // 1. ライブ配信としてロード済み（duration == 0.0, is_live == true）
    let mut loaded_rx = player.subscribe_file_loaded();
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    player.apply_property("is-live", json!(true));
    player.apply_property("duration", json!(0.0));

    // 2. 一時切断上限到達などで EOF + pause=true -> Ended へ遷移
    player.apply_property("eof-reached", json!(true));
    player.apply_property("pause", json!(true));
    assert_eq!(player.snapshot().state, PlayStatus::Ended);
    assert!(player.snapshot().pause);

    // 3. ライブ復帰通知（eof-reached=false の直後に pause=false が届く順）で Playing へ戻る
    player.apply_property("eof-reached", json!(false));
    assert_eq!(
        player.snapshot().state,
        PlayStatus::Paused,
        "eof-reached=false 時点で pause=true なら Paused へ解除されること"
    );
    player.apply_property("pause", json!(false));
    assert_eq!(
        player.snapshot().state,
        PlayStatus::Playing,
        "続く pause=false で Ended に固着せず Playing へ復帰すること"
    );

    // 4. pause=false が先、eof-reached=false が後の順でも Playing へ戻る
    player.apply_property("eof-reached", json!(true));
    player.apply_property("pause", json!(true));
    assert_eq!(player.snapshot().state, PlayStatus::Ended);
    player.apply_property("pause", json!(false));
    player.apply_property("eof-reached", json!(false));
    assert_eq!(player.snapshot().state, PlayStatus::Playing);

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// Issue #454: `mute` の双方向同期（`OBSERVED_PROPERTIES` 一意性、`PlayerState.mute` serde 既定値、
/// `apply_property("mute", ...)`、`PlayerAction::Mute` の IPC 送信）を検証する。
#[tokio::test]
async fn issue_454_mute_observed_property_apply_and_control_sync() {
    use crate::model::PlayerAction;

    // 1. 両バックエンドの監視一覧に (15, "mute") が重複なく含まれること
    for backend in [super::PlayerBackend::YtbPlayer, super::PlayerBackend::Mpv] {
        let props = super::observed_properties_for_backend(backend);
        let mut ids = std::collections::HashSet::new();
        for (id, _) in &props {
            assert!(ids.insert(*id), "監視 ID {id} が重複している");
        }
        assert!(props.contains(&(15, "mute")));
    }

    // 2. mute 欠落 JSON のデシリアライズ既定値が false であること
    let legacy_json = json!({
        "instanceId": 1,
        "videoId": "VID_LEGACY",
        "pause": false,
        "position": 0.0,
        "duration": 60.0,
        "fps": 30.0,
        "state": "playing",
        "volume": 100.0,
        "speed": 1.0,
        "mediaTitle": "Legacy",
        "format": "best",
        "audioDevice": "auto",
        "subTracks": [],
        "sid": "no"
    });
    let deserialized: crate::model::PlayerState = serde_json::from_value(legacy_json).unwrap();
    assert!(!deserialized.mute);

    // 3. apply_property("mute", ...) と PlayerAction::Mute { value } の IPC 送出
    let (ipc, ev_rx, received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;

    assert!(!player.snapshot().mute);
    player.apply_property("mute", json!(true));
    assert!(player.snapshot().mute);
    player.apply_property("mute", json!(false));
    assert!(!player.snapshot().mute);

    received.lock().unwrap().clear();
    player
        .control(&PlayerAction::Mute { value: true })
        .await
        .unwrap();
    let cmds = received.lock().unwrap().clone();
    assert_eq!(cmds, vec![json!(["set_property", "mute", true])]);

    // 4. respawn_restore_properties が mute を volume より前に復元すること
    let mut snap_muted = player.snapshot();
    snap_muted.mute = true;
    snap_muted.volume = 80.0;
    let restored_muted = super::respawn_restore_properties(&snap_muted, false);
    let mute_pos = restored_muted
        .iter()
        .position(|(k, v)| *k == "mute" && *v == json!(true))
        .expect("mute=true が復元対象に含まれること");
    let vol_pos = restored_muted
        .iter()
        .position(|(k, _)| *k == "volume")
        .expect("volume が復元対象に含まれること");
    assert!(
        mute_pos < vol_pos,
        "再起動復元時は発音防止のため mute が volume より先に適用されること"
    );
    snap_muted.mute = false;
    let restored_unmuted = super::respawn_restore_properties(&snap_muted, false);
    assert!(restored_unmuted.contains(&("mute", json!(false))));

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

#[tokio::test]
async fn i474_p4_02_event_pump_routes_log_messages_exclusively_and_preserves_runtime_diag_on_post_load_error(
) {
    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;
    let mut ended_rx = player.subscribe_ended();

    // 1. ロード中（loading_age().is_some()）の log-message は ytdl_errors のみへ振り分けられる
    player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
    push_tx
        .send(
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "ERROR: initial load warning\n"
            })
            .to_string(),
        )
        .await
        .unwrap();
    // file-loaded 到達で loading 終了・runtime_errors クリア
    push_tx
        .send(json!({"event": "file-loaded"}).to_string())
        .await
        .unwrap();

    // file-loaded の反映（loading_age().is_none()）を待機する
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while player.loading_age().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("file-loaded should clear loading_since");
    assert_eq!(
        crate::util::lock(&player.ytdl_errors).snapshot(),
        vec!["ERROR: initial load warning".to_string()]
    );
    assert!(
        crate::util::lock(&player.runtime_errors)
            .snapshot()
            .is_empty(),
        "loading 中の log-message は runtime_errors へ混入してはならない"
    );

    // 2. file-loaded 後の log-message は runtime_errors のみへ入り、コロン表記メタデータが保持される
    let fake_sig = ["SIG", "PUMP", "321"].concat();
    push_tx
        .send(
            json!({
                "event": "log-message",
                "prefix": "ytb_player",
                "level": "error",
                "text": format!(
                    "ERROR: playback failed (source: video, stage: decode, pos: 45.6s): [backend: d3d11va-zero-copy, hwdec: d3d11va, output_started: true] open https://rr1.googlevideo.com/videoplayback?sig={fake_sig}\n"
                )
            })
            .to_string(),
        )
        .await
        .unwrap();
    push_tx
        .send(
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "ERROR: post-load retry failed\n"
            })
            .to_string(),
        )
        .await
        .unwrap();
    push_tx
        .send(json!({"event": "end-file", "reason": "error"}).to_string())
        .await
        .unwrap();

    // 3. FR-95 契約どおり EndedSignal::plain("error") が送出される
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("end-file should arrive")
        .expect("ended signal");
    assert_eq!(ended.reason, "error");
    assert!(ended.error_kind.is_none());
    assert!(ended.error_detail.is_none());

    // 4. runtime_errors にコロン表記診断行が保持され、ytdl_errors には混入していない
    let runtime_lines = crate::util::lock(&player.runtime_errors).snapshot();
    assert_eq!(runtime_lines.len(), 2);
    assert!(runtime_lines[0].contains("source: video, stage: decode, pos: 45.6s"));
    assert!(runtime_lines[0]
        .contains("[backend: d3d11va-zero-copy, hwdec: d3d11va, output_started: true]"));
    assert!(!runtime_lines[0].contains(&fake_sig));
    assert_eq!(
        runtime_lines[1],
        "[ytdl_hook] ERROR: post-load retry failed"
    );
    assert_eq!(
        crate::util::lock(&player.ytdl_errors).snapshot(),
        vec!["ERROR: initial load warning".to_string()],
        "file-loaded 後の ytdl_hook 行は ytdl_errors へ混入してはならない"
    );

    // 5. 次回 arm_load で runtime_errors がクリアされる
    player.arm_load("https://www.youtube.com/watch?v=VID_B", json!({}));
    assert!(crate::util::lock(&player.runtime_errors)
        .snapshot()
        .is_empty());

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// I475-01: `is_continuable_end_reason` は `"eof"` / `"error"` のみ許可し、
/// `ArmedQueue::take_next_for_end` は非継続理由（`process_exit`・`stop`・`quit`・`redirect`・`unknown` 等）で
/// キュー状態（`items`・`seq`・`current_uid`・`failed_uids`）を一切変更せず `None` を返す。
#[test]
fn i475_01_armed_queue_rejects_non_continuable_end_reasons_without_mutating_state() {
    use super::state::is_continuable_end_reason;

    for reason in ["eof", "error"] {
        assert!(
            is_continuable_end_reason(reason),
            "{reason} は継続再生対象であるべき"
        );
    }
    let non_continuable = ["process_exit", "stop", "quit", "redirect", "unknown", ""];
    for reason in non_continuable {
        assert!(
            !is_continuable_end_reason(reason),
            "{reason:?} は継続再生対象外であるべき"
        );
    }

    // 1. 非ループキュー: 非継続理由で消費されず、直後の eof で先頭が取れる
    let mut finite = ArmedQueue::default();
    assert!(finite.set(vec![arm(1, "vidB"), arm(2, "vidC")], false, None, None));
    for reason in non_continuable {
        assert!(
            finite.take_next_for_end(reason, "vidA").is_none(),
            "非ループキューで {reason:?} は None を返すべき"
        );
        assert_eq!(finite.seq, 0);
        assert_eq!(finite.current_uid(), None);
        assert_eq!(finite.items.len(), 2);
        assert!(finite.failed_uids().is_empty());
    }
    let next = finite
        .take_next_for_end("eof", "vidA")
        .expect("非継続理由の後でも eof では次項目が取れるべき");
    assert_eq!((next.uid, next.video_id.as_str()), (1, "vidB"));

    // 2. loop_all キュー（failed_uids 記録済み状態を含む）:
    //    非継続理由で items / seq / current_uid / failed_uids が一切変化しないこと
    let mut looped = ArmedQueue::default();
    assert!(looped.set(
        vec![arm(2, "vidB"), arm(1, "vidA")],
        true,
        None,
        Some("vidA")
    ));
    let b = looped
        .take_next_for_end("error", "vidA")
        .expect("初回 error では vidB へ進む");
    assert_eq!((b.uid, b.video_id.as_str()), (2, "vidB"));
    let items_before: Vec<(i64, String)> = looped
        .items
        .iter()
        .map(|it| (it.uid, it.video_id.clone()))
        .collect();
    let seq_before = looped.seq;
    let current_before = looped.current_uid();
    let failed_before = looped.failed_uids().clone();
    assert!(
        failed_before.contains(&1),
        "事前条件: vidA(uid=1) が failed_uids に記録されていること"
    );

    for reason in non_continuable {
        assert!(
            looped.take_next_for_end(reason, "vidB").is_none(),
            "loop_all キューで {reason:?} は None を返すべき"
        );
        let items_after: Vec<(i64, String)> = looped
            .items
            .iter()
            .map(|it| (it.uid, it.video_id.clone()))
            .collect();
        assert_eq!(items_after, items_before);
        assert_eq!(looped.seq, seq_before);
        assert_eq!(looped.current_uid(), current_before);
        assert_eq!(looped.failed_uids(), &failed_before);
    }

    // 境界内の有効対象: 直後に B も error なら全項目失敗で打ち切られる（failed_uids が消えていない証拠）
    assert!(
        looped.take_next_for_end("error", "vidB").is_none(),
        "非継続理由を挟んでも既存の failed_uids が保持され全項目失敗で停止すべき"
    );
}

/// I475-02: `EndedSignal` の各コンストラクタおよび `MpvPlayer::end_terminal_only` / `end_with` の
/// `allow_continue` 契約を検証する。
#[tokio::test]
async fn i475_02_ended_signal_allow_continue_contracts() {
    use super::state::EndedSignal;
    use crate::mpv::error_diag::{PlaybackErrorKind, PlaybackErrorSummary};

    assert!(EndedSignal::plain("eof").allow_continue);
    assert!(EndedSignal::plain("error").allow_continue);
    assert!(EndedSignal::eof_kept_open().allow_continue);

    for reason in ["process_exit", "stop", "quit", "redirect", "unknown"] {
        assert!(
            !EndedSignal::plain(reason).allow_continue,
            "EndedSignal::plain({reason:?}) は allow_continue=false であるべき"
        );
    }

    assert!(!EndedSignal::terminal_only("error").allow_continue);
    assert!(!EndedSignal::terminal_only("eof").allow_continue);

    let summary = PlaybackErrorSummary {
        kind: PlaybackErrorKind::VideoUnavailable,
        detail: Some("Video unavailable".to_string()),
    };
    assert!(EndedSignal::with_error(summary.clone(), true).allow_continue);
    assert!(!EndedSignal::with_error(summary, false).allow_continue);

    // MpvPlayer::end_terminal_only / end_with の送出値検証
    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, ipc, ev_rx, None, None).await;
    let mut ended_rx = player.subscribe_ended();

    player.end_terminal_only("error");
    let sig_term = ended_rx.recv().await.expect("terminal_only signal");
    assert_eq!(sig_term.reason, "error");
    assert!(!sig_term.allow_continue);

    player.end_with("error");
    let sig_err = ended_rx.recv().await.expect("plain error signal");
    assert_eq!(sig_err.reason, "error");
    assert!(sig_err.allow_continue);

    player.end_with("process_exit");
    let sig_exit = ended_rx.recv().await.expect("plain process_exit signal");
    assert_eq!(sig_exit.reason, "process_exit");
    assert!(!sig_exit.allow_continue);

    player.abort_pump().await;
    drop(push_tx);
    server_handle.abort();
}

/// I475-03: イベントポンプが `IpcEvent::Disconnected` を受理した際、
/// `reason="process_exit"` かつ `allow_continue=false` を送出し、
/// 武装キューも消費されないことを検証する。
#[tokio::test]
async fn i475_03_event_pump_process_exit_sets_allow_continue_false_and_preserves_armed_queue() {
    let (ipc, ev_rx, _received, push_tx, server_handle) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;
    let mut ended_rx = player.subscribe_ended();

    assert!(player.set_queue(vec![arm(2, "VID_B")], false, None));
    player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
    push_tx
        .send(json!({"event": "file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while player.loading_age().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("file-loaded should clear loading_since");

    // サーバ側を閉じて IPC 切断（process_exit）を発生させる
    drop(push_tx);
    let _ = server_handle.await;

    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("process_exit should arrive")
        .expect("ended signal");
    assert_eq!(ended.reason, "process_exit");
    assert!(!ended.allow_continue);
    assert!(
        player.take_next_for_end(&ended.reason, "VID_A").is_none(),
        "process_exit では take_next_for_end も None を返すべき"
    );
    // キューが破壊されずに残っていることを確認
    let preserved = player
        .take_next_for_end("eof", "VID_A")
        .expect("process_exit で消費されなかった武装項目が残っているべき");
    assert_eq!((preserved.uid, preserved.video_id.as_str()), (2, "VID_B"));

    player.abort_pump().await;
}

/// I475-04: `handle_load_error` 待機中に IPC が切断された場合は `reason="error"` かつ
/// `allow_continue=false` を送出し、未切断のロード失敗（`video_unavailable` 等）では
/// `allow_continue=true` を維持することを検証する。
#[tokio::test]
async fn i475_04_handle_load_error_disconnect_during_wait_disallows_continue() {
    // ケース B（先行）: 未切断のロード失敗（video_unavailable で再送スキップ）→ allow_continue=true
    {
        let (ipc, ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
        )
        .await;
        let mut ended_rx = player.subscribe_ended();

        player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
        for ev in [
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "ERROR: [youtube] VID_A: Video unavailable\n"
            }),
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "youtube-dl failed\n"
            }),
            json!({"event": "end-file", "reason": "error"}),
        ] {
            push_tx.send(ev.to_string()).await.unwrap();
        }

        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
            .await
            .expect("video_unavailable error signal should arrive")
            .expect("ended signal");
        assert_eq!(ended.reason, "error");
        assert_eq!(ended.error_kind.as_deref(), Some("video_unavailable"));
        assert!(
            ended.allow_continue,
            "ワーカー生存時の通常ロード失敗は allow_continue=true を維持すべき"
        );

        player.abort_pump().await;
        drop(push_tx);
        server_handle.abort();
    }

    // ケース A: インメモリ mpsc + tokio::time::pause() + receiver_count() バリアにより、
    // `wait_for_load_error_snapshot` の `sig_rx.changed().await` 待機突入を決定的に確定させてから
    // `IpcEvent::Disconnected` を投入し、`allow_continue=false` で即時起床することを検証する。
    {
        let (ipc, _unused_ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(16);
        let player = super::MpvPlayer::new_for_ipc_test(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
        )
        .await;
        let mut ended_rx = player.subscribe_ended();

        tokio::time::pause();
        player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
        ev_tx
            .send(super::IpcEvent::Event {
                name: "end-file".to_string(),
                data: json!({"reason": "error"}),
            })
            .await
            .unwrap();

        // handle_load_error -> wait_for_load_error_snapshot の subscribe() 到達を確定させる
        while player.ytdl_signal_tx.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        // sig_rx.changed().await の待機状態へ入らせる
        tokio::task::yield_now().await;
        assert!(
            ended_rx.try_recv().is_err(),
            "切断注入前は END_MARKER_WAIT 待機中であり終端通知が未送出であるべき"
        );

        // 待機中に IPC 切断を注入して即時起床させる
        ev_tx.send(super::IpcEvent::Disconnected).await.unwrap();

        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
            .await
            .expect("error signal should arrive on disconnect during handle_load_error")
            .expect("ended signal");
        assert_eq!(ended.reason, "error");
        assert!(ended.error_kind.is_some());
        assert!(
            !ended.allow_continue,
            "handle_load_error 待機中に IPC 切断された場合は allow_continue=false であるべき"
        );

        tokio::time::resume();
        player.abort_pump().await;
        drop(ev_tx);
        drop(push_tx);
        server_handle.abort();
    }
}

/// I475-05: `retry_failed_load` の `loadfile_replace` 失敗時、IPC 切断異常では
/// `allow_continue=false`、ワーカー生存時の `IpcError::Mpv(_)` では `allow_continue=true` を
/// 送出することを検証する。
#[tokio::test]
async fn i475_05_retry_failed_load_ipc_disconnect_vs_mpv_error_allow_continue() {
    use super::state::RetryAttempt;
    use std::sync::atomic::Ordering;

    // ケース A: loadfile 実行時に IPC 切断 → reason="error" かつ allow_continue=false
    {
        let (ipc, ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::DisconnectOnLoadfile).await;
        let player =
            super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, ipc, ev_rx, None, None)
                .await;
        let mut ended_rx = player.subscribe_ended();

        player.arm_load_manifest("https://www.youtube.com/watch?v=VID_A", json!({}));
        let load_gen = player.load_gen.load(Ordering::SeqCst);
        let retry_gen = match player.try_begin_load_retry(load_gen) {
            RetryAttempt::ManifestFallbackToLoadfile { retry_gen, .. } => retry_gen,
            other => panic!("ManifestFallbackToLoadfile を期待したが {other:?}"),
        };

        player.retry_failed_load(retry_gen, load_gen, true).await;
        let _ = server_handle.await;

        let mut saw_error = false;
        while let Ok(sig) = ended_rx.try_recv() {
            assert!(
                !sig.allow_continue,
                "IPC 切断時の終端シグナル {:?} は allow_continue=false であるべき",
                sig
            );
            if sig.reason == "error" {
                saw_error = true;
            }
        }
        assert!(
            saw_error,
            "retry_failed_load の IPC 切断失敗で reason=\"error\" が送出されるべき"
        );

        player.abort_pump().await;
        drop(push_tx);
    }

    // ケース B: ワーカー生存で loadfile が IpcError::Mpv(_) を返す → reason="error" かつ allow_continue=true
    {
        let (ipc, ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::FailLoadfileMpvError).await;
        let player =
            super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, ipc, ev_rx, None, None)
                .await;
        let mut ended_rx = player.subscribe_ended();

        player.arm_load_manifest("https://www.youtube.com/watch?v=VID_A", json!({}));
        let load_gen = player.load_gen.load(Ordering::SeqCst);
        let retry_gen = match player.try_begin_load_retry(load_gen) {
            RetryAttempt::ManifestFallbackToLoadfile { retry_gen, .. } => retry_gen,
            other => panic!("ManifestFallbackToLoadfile を期待したが {other:?}"),
        };

        player.retry_failed_load(retry_gen, load_gen, true).await;

        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
            .await
            .expect("retry_failed_load should send error signal")
            .expect("ended signal");
        assert_eq!(ended.reason, "error");
        assert!(
            ended.allow_continue,
            "ワーカー生存の IpcError::Mpv 失敗では allow_continue=true を維持すべき"
        );

        player.abort_pump().await;
        drop(push_tx);
        server_handle.abort();
    }
}

/// I475-06: `end-file("error")` / `eof-reached=true` 送出直後に IPC パイプが閉鎖された場合、
/// `IpcClient::is_disconnected()` / `MpvPlayer::is_ipc_disconnected()` が切断を検知し、
/// `EmitterWake::Ended` の判定（`allow_continue && !ipc_disconnected`）で武装キューを消費せず、
/// `close_on_eof=off` の `eof` 終端でも `close_instance == true` でゾンビ残留・誤再起動を防ぐことを検証する。
#[tokio::test]
async fn i475_06_ipc_disconnect_race_after_end_signal_blocks_continue_and_closes_eof() {
    // ケース A: file-loaded 後の end-file("error") とパイプ閉鎖が連続発生
    {
        let (ipc, ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
        )
        .await;
        let mut ended_rx = player.subscribe_ended();

        assert!(player.set_queue(vec![arm(2, "VID_B")], false, None));
        player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
        push_tx
            .send(json!({"event": "file-loaded"}).to_string())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while player.loading_age().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("file-loaded should clear loading_since");

        assert!(
            !player.is_ipc_disconnected().await,
            "切断前は is_ipc_disconnected() == false であるべき"
        );

        // end-file("error") を送出した直後にパイプを閉じる
        push_tx
            .send(json!({"event": "end-file", "reason": "error"}).to_string())
            .await
            .unwrap();
        drop(push_tx);
        let _ = server_handle.await;

        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
            .await
            .expect("error signal should arrive")
            .expect("ended signal");
        assert_eq!(ended.reason, "error");

        // reader タスクの切断確定を待機して消費時点の再確認を検証する
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !player.is_ipc_disconnected().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("IPC disconnect should be observed via IpcClient::is_disconnected");

        let ipc_disconnected = player.is_ipc_disconnected().await;
        assert!(ipc_disconnected);
        // EmitterWake::Ended と同一の二段ゲートにより武装キューは消費されない
        assert!(!(ended.allow_continue && !ipc_disconnected));
        assert_eq!(player.armed_seq(), 0);

        player.abort_pump().await;
    }

    // ケース B: --keep-open=yes の eof-reached=true 直後にウィンドウ手動終了（パイプ閉鎖）
    {
        let (ipc, ev_rx, _received, push_tx, server_handle) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
        )
        .await;
        let mut ended_rx = player.subscribe_ended();

        assert!(player.set_queue(vec![arm(2, "VID_B")], false, None));
        player.arm_load("https://www.youtube.com/watch?v=VID_A", json!({}));
        push_tx
            .send(json!({"event": "file-loaded"}).to_string())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while player.loading_age().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("file-loaded should clear loading_since");

        push_tx
            .send(
                json!({"event": "property-change", "name": "eof-reached", "data": true})
                    .to_string(),
            )
            .await
            .unwrap();
        drop(push_tx);
        let _ = server_handle.await;

        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), ended_rx.recv())
            .await
            .expect("eof signal should arrive")
            .expect("ended signal");
        assert_eq!(ended.reason, "eof");
        assert!(ended.kept_open);

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !player.is_ipc_disconnected().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("IPC disconnect after eof-reached should be observed");

        let ipc_disconnected = player.is_ipc_disconnected().await;
        assert!(ipc_disconnected);
        // 武装キューは消費せず、close_on_eof=false でも強制クローズ判定になる
        assert!(!(ended.allow_continue && !ipc_disconnected));
        assert_eq!(player.armed_seq(), 0);
        let close_instance =
            ipc_disconnected || crate::mpv::close_instance_on_end(&ended.reason, false, false);
        assert!(
            close_instance,
            "eof 直後に IPC 切断された場合は close_on_eof=off でも強制クローズし誤 respawn を防ぐべき"
        );

        player.abort_pump().await;
    }
}

/// CORE-OPT-16: `mutate_state` / `apply_property` が変化時のみ `state_gen` を単調増加させ、
/// `Arc<[SubTrack]>` のポインタ共有と serde 往復が維持されることを検証する。
#[tokio::test]
async fn core_opt_16_mutate_state_tracks_generation_and_arc_sub_tracks() {
    let player = super::MpvPlayer::new_for_replay_test(1, "VID_OPT16", 10.0, false).await;
    let gen0 = player.state_gen();
    assert!(gen0 >= 1);

    // 変化なしのプロパティ通知では state_gen が進まない
    player.apply_property("time-pos", json!(10.0));
    assert_eq!(player.state_gen(), gen0);

    // 変化ありの通知で state_gen が +1 される
    player.apply_property("time-pos", json!(12.5));
    let gen1 = player.state_gen();
    assert_eq!(gen1, gen0 + 1);

    // track-list 更新で Arc<[SubTrack]> が構築され、スナップショット複製でポインタ共有される
    let tracks = json!([
        {"id": 1, "type": "video"},
        {"id": 2, "type": "sub", "title": "Japanese", "lang": "ja"},
        {"id": 3, "type": "sub", "title": "English", "lang": "en"}
    ]);
    player.apply_property("track-list", tracks.clone());
    let gen2 = player.state_gen();
    assert_eq!(gen2, gen1 + 1);

    let (snap_a, snap_gen_a) = player.snapshot_with_gen();
    let (snap_b, snap_gen_b) = player.snapshot_with_gen();
    assert_eq!(snap_gen_a, gen2);
    assert_eq!(snap_gen_b, gen2);
    assert_eq!(snap_a.sub_tracks.len(), 2);
    assert!(Arc::ptr_eq(&snap_a.sub_tracks, &snap_b.sub_tracks));

    // 同一 track-list 再送時は state_gen が進まずポインタも不変
    player.apply_property("track-list", tracks);
    assert_eq!(player.state_gen(), gen2);

    // serde/rc による JSON 往復で PlayerState（Arc<[SubTrack]> 含む）が完全一致する
    let json_val = serde_json::to_value(&snap_a).expect("serialize PlayerState");
    let roundtrip: crate::model::PlayerState =
        serde_json::from_value(json_val).expect("deserialize PlayerState");
    assert_eq!(roundtrip, snap_a);
}

fn make_vod_cache_entry(
    video_id: &str,
    expires_in: std::time::Duration,
) -> std::sync::Arc<super::super::manifest_cache::PrefetchedManifest> {
    std::sync::Arc::new(super::super::manifest_cache::PrefetchedManifest {
        manifest: super::super::prefetch::IpcManifestPayload {
            video: super::super::prefetch::IpcManifestStreamSource {
                url: format!("https://rr1---sn-test.googlevideo.com/{video_id}"),
                headers: std::collections::BTreeMap::new(),
                ext: "mp4".to_string(),
                protocol: "https".to_string(),
                codec: "av01".to_string(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60.0),
            },
            audio: None,
            duration_seconds: Some(120.0),
            is_live: Some(false),
            subtitles: Vec::new(),
            title: video_id.to_string(),
            source_url: None,
        },
        expires_at: std::time::Instant::now() + expires_in,
        vod_cacheable: true,
        evicted: std::sync::Arc::default(),
    })
}

fn make_vod_cache_key(video_id: &str, format: &str) -> super::super::prefetch::PrefetchKey {
    super::super::prefetch::PrefetchKey {
        video_id: video_id.to_string(),
        ytdl_format: format.to_string(),
        po_token: None,
        ytdlp_program: "yt-dlp".to_string(),
        js_runtime_deno: None,
    }
}

/// MPV-MC-01: 共有 ManifestCache 経由で別プレイヤーインスタンスが yt-dlp 再起動なしに
/// `load-manifest`（`source_url` 必須）を送信でき、画質変更時はキー分離で `loadfile` に落ちる。
#[tokio::test]
async fn mpv_mc_01_shared_cache_cross_player_switch_and_quality_key_separation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let shared_cache = std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let hook: super::super::prefetch::PrefetchResolverHook = {
        let calls = std::sync::Arc::clone(&calls);
        std::sync::Arc::new(move |key, _timeout_ms| {
            let calls = std::sync::Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok((*make_vod_cache_entry(&key.video_id, Duration::from_secs(600))).clone())
            })
        })
    };

    let (ipc_a, ev_rx_a, _rec_a, push_tx_a, srv_a) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player_a = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc_a,
        ev_rx_a,
        None,
        Some(hook),
        std::sync::Arc::clone(&shared_cache),
    )
    .await;
    let mut loaded_a = player_a.subscribe_file_loaded();
    let mut prefetch_a = player_a.subscribe_prefetch_settled().unwrap();

    assert!(player_a.set_queue(vec![arm(1, "VID_B")], false, None));
    push_tx_a
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_a.borrow() < 1 {
            loaded_a.changed().await.unwrap();
        }
        while *prefetch_a.borrow() != super::PrefetchStatus::Ready("VID_B".to_string()) {
            prefetch_a.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 別プレイヤー B（resolver なし、共有キャッシュのみ）で VID_B へ切り替えると load-manifest が飛ぶ
    let (ipc_b, ev_rx_b, rec_b, _push_tx_b, srv_b) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player_b = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc_b,
        ev_rx_b,
        None,
        None,
        std::sync::Arc::clone(&shared_cache),
    )
    .await;
    player_b
        .switch_video("VID_B", 12.0)
        .await
        .expect("warm cache hit switch_video");

    let cmds = rec_b.lock().unwrap().clone();
    let manifest_cmd = cmds
        .iter()
        .find(|c| c[0] == "load-manifest")
        .expect("別インスタンス切替で load-manifest が送信されること");
    assert_eq!(
        manifest_cmd[1]["source_url"],
        json!("https://www.youtube.com/watch?v=VID_B")
    );
    assert_eq!(manifest_cmd[3]["start"], json!("12"));
    assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 画質変更キーは分離されてキャッシュミスし、loadfile へ落ちる
    *crate::util::lock(&player_b.explicit_format) = Some("bv*[height<=720]+ba/b".to_string());
    player_b
        .switch_video("VID_B", 0.0)
        .await
        .expect("quality change falls back to loadfile");
    let cmds_after = rec_b.lock().unwrap().clone();
    assert_eq!(
        cmds_after
            .iter()
            .filter(|c| c[0] == "load-manifest")
            .count(),
        1
    );
    assert_eq!(cmds_after.iter().filter(|c| c[0] == "loadfile").count(), 1);

    player_a.abort_pump().await;
    player_b.abort_pump().await;
    drop(push_tx_a);
    srv_a.abort();
    srv_b.abort();
}

/// MPV-MC-02: `dispatch_ytb_player_batch_load` がワーカー拒否 (`IpcError::Mpv`) を受けた場合、
/// 共有キャッシュの対象動画（全画質キー）だけを即座に Evict して他動画は温存し、
/// 以降の `switch_video` は `loadfile` へ落ちる。
#[tokio::test]
async fn mpv_mc_02_dispatch_worker_reject_evicts_target_video_only_and_falls_back() {
    use std::time::{Duration, Instant};

    let now = Instant::now();
    let shared_cache = std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
    let k_b_1080 = make_vod_cache_key("VID_B", super::super::DEFAULT_YTDL_FORMAT);
    let k_b_720 = make_vod_cache_key("VID_B", "bv*[height<=720]+ba/b");
    let k_other = make_vod_cache_key("VID_OTHER", super::super::DEFAULT_YTDL_FORMAT);
    assert!(shared_cache.insert_at(
        k_b_1080.clone(),
        make_vod_cache_entry("VID_B", Duration::from_secs(600)),
        now,
    ));
    assert!(shared_cache.insert_at(
        k_b_720.clone(),
        make_vod_cache_entry("VID_B", Duration::from_secs(600)),
        now,
    ));
    assert!(shared_cache.insert_at(
        k_other.clone(),
        make_vod_cache_entry("VID_OTHER", Duration::from_secs(600)),
        now,
    ));

    let (ipc, ev_rx, received, push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::RejectInvalidParamWithEndFile).await;
    let player = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        None,
        std::sync::Arc::clone(&shared_cache),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    // switch_video（置換前提）の実機前提どおり、既ロード済み状態にして had_media = true を確定させる
    push_tx
        .send(json!({"event":"file-loaded"}).to_string())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    player
        .switch_video("VID_B", 0.0)
        .await
        .expect("worker reject delegates to loadfile fallback");
    // ここでは player.video_id() ではなく引数 video_id ("VID_B") が確実に Evict される
    assert!(shared_cache.get_at(&k_b_1080, Instant::now()).is_none());
    assert!(shared_cache.get_at(&k_b_720, Instant::now()).is_none());
    assert!(shared_cache.get_at(&k_other, Instant::now()).is_some());

    tokio::time::timeout(Duration::from_millis(900), async {
        while *loaded_rx.borrow() < 2 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("loadfile fallback reaches file-loaded");

    // 再切替では Evict 済みのため load-manifest を再送せず loadfile のみ送る
    player
        .switch_video("VID_B", 0.0)
        .await
        .expect("second switch uses loadfile");
    let cmds = received.lock().unwrap().clone();
    assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 1);
    assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 2);

    player.abort_pump().await;
    drop(push_tx);
    srv.abort();
}

/// MPV-MC-03: 再生開始後エラー終了（`events.rs` の `loading_age().is_none()` 分岐）および
/// `file-loaded` 前の `load-manifest` 失敗 `ManifestFallbackToLoadfile` で対象動画キャッシュを即 Evict する。
#[tokio::test]
async fn mpv_mc_03_runtime_error_and_manifest_fallback_evict_target_video() {
    use std::time::{Duration, Instant};

    // ケース A: 再生開始後の end-file("error") で snap.video_id ("VID_A") のみ Evict
    {
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_a = make_vod_cache_key("VID_A", super::super::DEFAULT_YTDL_FORMAT);
        let k_other = make_vod_cache_key("VID_OTHER", super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_a.clone(),
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_other.clone(),
            make_vod_cache_entry("VID_OTHER", Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, received, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
            std::sync::Arc::clone(&shared_cache),
        )
        .await;
        let mut loaded_rx = player.subscribe_file_loaded();
        let mut ended_rx = player.subscribe_ended();
        let mut prefetch_rx = player.subscribe_prefetch_settled().unwrap();

        // 次項目に同一 VID_A がある状態で file-loaded 時に Ready 昇格させておく
        assert!(player.set_queue(vec![arm(1, "VID_A")], false, None));
        push_tx
            .send(json!({"event":"file-loaded"}).to_string())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while *loaded_rx.borrow() < 1 {
                loaded_rx.changed().await.unwrap();
            }
            while *prefetch_rx.borrow() != super::PrefetchStatus::Ready("VID_A".to_string()) {
                prefetch_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(player.loading_age().is_none());

        push_tx
            .send(json!({"event":"end-file","reason":"error"}).to_string())
            .await
            .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(2), ended_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ended.reason, "error");
        assert!(shared_cache.get_at(&k_a, Instant::now()).is_none());
        assert!(shared_cache.get_at(&k_other, Instant::now()).is_some());

        // Ready に昇格済みだった同一 VID_A も失効され、直後の continue_video は loadfile へ落ちる
        player
            .continue_video("VID_A", 0.0, "error", false)
            .await
            .expect("continue_video falls back to loadfile after eviction");
        let cmds = received.lock().unwrap().clone();
        assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 0);
        assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 1);

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }

    // ケース B: file-loaded 前の load-manifest 403 失敗 (ManifestFallbackToLoadfile) で対象動画を Evict
    {
        let vid_b = "dQw4w9WgXcQ";
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_a = make_vod_cache_key("VID_A", super::super::DEFAULT_YTDL_FORMAT);
        let k_b = make_vod_cache_key(vid_b, super::super::DEFAULT_YTDL_FORMAT);
        let k_other = make_vod_cache_key("VID_OTHER", super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_a.clone(),
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_b.clone(),
            make_vod_cache_entry(vid_b, Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_other.clone(),
            make_vod_cache_entry("VID_OTHER", Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, received, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::Fail403Async).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
            std::sync::Arc::clone(&shared_cache),
        )
        .await;
        let mut loaded_rx = player.subscribe_file_loaded();

        player
            .switch_video(vid_b, 0.0)
            .await
            .expect("switch_video sends load-manifest");
        tokio::time::timeout(Duration::from_millis(900), async {
            while *loaded_rx.borrow() < 1 {
                loaded_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("ManifestFallbackToLoadfile recovers via loadfile");

        assert!(shared_cache.get_at(&k_b, Instant::now()).is_none());
        assert!(shared_cache.get_at(&k_a, Instant::now()).is_some());
        assert!(shared_cache.get_at(&k_other, Instant::now()).is_some());
        let cmds = received.lock().unwrap().clone();
        assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 1);
        assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 1);

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }

    // ケース C: try_begin_load_retry 直後に別動画へ arm_load されても failed_video_id は元の動画 ID を保持する（TOCTOU 解消）
    {
        use super::state::RetryAttempt;
        use std::sync::atomic::Ordering;

        let vid_b = "dQw4w9WgXcQ";
        let vid_c = "aqz-KE-bpKQ";
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_b = make_vod_cache_key(vid_b, super::super::DEFAULT_YTDL_FORMAT);
        let k_c = make_vod_cache_key(vid_c, super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_b.clone(),
            make_vod_cache_entry(vid_b, Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_c.clone(),
            make_vod_cache_entry(vid_c, Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, _rec, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
            std::sync::Arc::clone(&shared_cache),
        )
        .await;
        player.arm_load_manifest(
            &format!("https://www.youtube.com/watch?v={vid_b}"),
            json!({}),
        );
        let load_gen = player.load_gen.load(Ordering::SeqCst);
        let failed_video_id = match player.try_begin_load_retry(load_gen) {
            RetryAttempt::ManifestFallbackToLoadfile {
                failed_video_id, ..
            } => failed_video_id,
            other => panic!("ManifestFallbackToLoadfile を期待したが {other:?}"),
        };
        // 別タスクがロック解放直後に別動画へ切替（arm_load）した状況を再現
        player.arm_load(
            &format!("https://www.youtube.com/watch?v={vid_c}"),
            json!({}),
        );
        player.mutate_state(|st| {
            st.video_id = vid_c.to_string();
            ((), true)
        });
        assert_eq!(failed_video_id.as_deref(), Some(vid_b));
        player
            .prefetch
            .evict_cached_video(failed_video_id.as_deref().unwrap());
        assert!(shared_cache.get_at(&k_b, Instant::now()).is_none());
        assert!(shared_cache.get_at(&k_c, Instant::now()).is_some());

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }
}

/// MPV-MC-04: `MpvPlayer::spawn` の初回ロード（`load_initial_media`）で、
/// (A) `YtbPlayer` ウォームヒット時の `load-manifest`（`source_url` 必須）送信、
/// (B) ワーカー拒否時の `evict_cached_key` と `loadfile` 即時フォールバック、
/// (C) 外部 `mpv` バックエンドでの非参照・`loadfile` 維持を検証する。
#[tokio::test]
async fn mpv_mc_04_load_initial_media_warm_hit_reject_evict_and_mpv_isolation() {
    use std::time::{Duration, Instant};

    // ケース A: YtbPlayer 初回ウォームヒット
    {
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_a = make_vod_cache_key("VID_A", super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_a,
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, received, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
            shared_cache,
        )
        .await;
        player
            .load_initial_media(super::PlayerBackend::YtbPlayer, 7.5)
            .await
            .expect("warm spawn load-manifest succeeds");
        let cmds = received.lock().unwrap().clone();
        let manifest_cmd = cmds
            .iter()
            .find(|c| c[0] == "load-manifest")
            .expect("初回起動で load-manifest が送信されること");
        assert_eq!(
            manifest_cmd[1]["source_url"],
            json!("https://www.youtube.com/watch?v=VID_A")
        );
        assert_eq!(manifest_cmd[3]["start"], json!("7.5"));
        assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 0);

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }

    // ケース B: YtbPlayer 初回ワーカー拒否時は event_pump のゼロ待機 ManifestFallbackToLoadfile へ一本化し、
    // 誤終端なし・同動画全キー Evict（他動画温存）・file-loaded 到達・LOAD_RETRY_DELAY 経過後も二重 loadfile 不発を検証
    {
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_a_default = make_vod_cache_key("VID_A", super::super::DEFAULT_YTDL_FORMAT);
        let k_a_720 = make_vod_cache_key("VID_A", "bv*[height<=720]+ba/b");
        let k_other = make_vod_cache_key("VID_OTHER", super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_a_default.clone(),
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_a_720.clone(),
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));
        assert!(shared_cache.insert_at(
            k_other.clone(),
            make_vod_cache_entry("VID_OTHER", Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, received, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::RejectInvalidParamWithEndFile).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::YtbPlayer,
            ipc,
            ev_rx,
            None,
            None,
            std::sync::Arc::clone(&shared_cache),
        )
        .await;
        let mut loaded_rx = player.subscribe_file_loaded();
        let mut ended_rx = player.subscribe_ended();

        // ワーカーとの ytdl 差分同期も load-manifest に前置送信されることを確認
        *crate::util::lock(&player.applied_ytdl_format) = "bv*[height<=480]+ba/b".to_string();

        player
            .load_initial_media(super::PlayerBackend::YtbPlayer, 0.0)
            .await
            .expect("worker reject delegates to event_pump fallback");
        tokio::time::timeout(Duration::from_millis(900), async {
            while *loaded_rx.borrow() < 1 {
                loaded_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("初回 load-manifest 拒否からゼロ待機 loadfile フォールバックで file-loaded に到達すること");

        // LOAD_RETRY_DELAY 超過後にも 2 回目の loadfile（誤予約された自動再送・強制巻き戻し）が走らないこと
        tokio::time::sleep(super::LOAD_RETRY_DELAY + Duration::from_millis(200)).await;

        assert!(
            ended_rx.try_recv().is_err(),
            "初回ロードの load-manifest 拒否が誤終端として送出されないこと"
        );
        assert!(shared_cache.get_at(&k_a_default, Instant::now()).is_none());
        assert!(shared_cache.get_at(&k_a_720, Instant::now()).is_none());
        assert!(shared_cache.get_at(&k_other, Instant::now()).is_some());
        assert_eq!(
            *crate::util::lock(&player.applied_ytdl_format),
            super::super::DEFAULT_YTDL_FORMAT
        );
        assert_eq!(player.snapshot().format, super::super::DEFAULT_YTDL_FORMAT);

        let cmds = received.lock().unwrap().clone();
        let sync_idx = cmds
            .iter()
            .position(|c| c[0] == "set_property" && c[1] == "ytdl-format")
            .expect("ytdl-format 同期コマンドが前置送信されること");
        let manifest_idx = cmds
            .iter()
            .position(|c| c[0] == "load-manifest")
            .expect("load-manifest が送信されること");
        assert!(sync_idx < manifest_idx);
        assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 1);
        assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 1);

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }

    // ケース C: 外部 mpv バックエンドはキャッシュにヒットがあっても loadfile のみ送信
    {
        let now = Instant::now();
        let shared_cache =
            std::sync::Arc::new(super::super::manifest_cache::ManifestCache::default());
        let k_a = make_vod_cache_key("VID_A", super::super::DEFAULT_YTDL_FORMAT);
        assert!(shared_cache.insert_at(
            k_a.clone(),
            make_vod_cache_entry("VID_A", Duration::from_secs(600)),
            now,
        ));

        let (ipc, ev_rx, received, push_tx, srv) =
            spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
        let player = super::MpvPlayer::new_for_ipc_test_with_cache(
            super::PlayerBackend::Mpv,
            ipc,
            ev_rx,
            None,
            None,
            std::sync::Arc::clone(&shared_cache),
        )
        .await;
        player
            .load_initial_media(super::PlayerBackend::Mpv, 0.0)
            .await
            .expect("mpv backend uses loadfile");
        let cmds = received.lock().unwrap().clone();
        assert_eq!(cmds.iter().filter(|c| c[0] == "load-manifest").count(), 0);
        assert_eq!(cmds.iter().filter(|c| c[0] == "loadfile").count(), 1);
        assert!(shared_cache.get_at(&k_a, Instant::now()).is_some());

        player.abort_pump().await;
        drop(push_tx);
        srv.abort();
    }
}

/// ウォームプレイヤーの `ytdl-raw-options` 差分同期で `js-runtimes="deno:<絶対パス>"` を
/// PO Token 追加・変更・クリア後も保持し、両方 `None` になったときのみ `clr` を送ること、
/// および `js_runtime_deno` 変更時に結合値で `set` して `ytdl_verbose_enabled` を戻すことを検証する。
#[tokio::test]
async fn build_worker_ytdl_sync_preserves_js_runtime_and_clears_only_when_both_none() {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    let deno_a = std::env::temp_dir().join("ytb-test-deno-a.exe");
    let deno_b = std::env::temp_dir().join("ytb-test-deno-b.exe");
    let deno_c = std::env::temp_dir().join("ytb-test-deno-c.exe");
    let js_opt_a = crate::yt::js_runtime_raw_option(Some(&deno_a)).expect("deno_a raw option");
    let js_opt_b = crate::yt::js_runtime_raw_option(Some(&deno_b)).expect("deno_b raw option");
    let js_opt_c = crate::yt::js_runtime_raw_option(Some(&deno_c)).expect("deno_c raw option");
    let fmt = super::super::DEFAULT_YTDL_FORMAT;

    let (ipc, ev_rx, _received, push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::YtbPlayer, ipc, ev_rx, None, None)
            .await;

    // (a) deno 設定ありで PO Token 追加・変更・クリアしても js-runtimes が残り clr にならない
    crate::util::lock(&player.spawn_opts).js_runtime_deno = Some(deno_a.clone());
    *crate::util::lock(&player.applied_js_runtime_raw) = Some(js_opt_a.clone());
    assert!(player.build_worker_ytdl_sync_commands(fmt, None).is_empty());

    let cmds = player.build_worker_ytdl_sync_commands(fmt, Some("web.gvs+TOK1"));
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(format!(
                "extractor-args=youtube:po_token=web.gvs+TOK1,{js_opt_a}"
            )),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, Some("web.gvs+TOK1"));

    let cmds = player.build_worker_ytdl_sync_commands(fmt, Some("web.gvs+TOK2"));
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(format!(
                "extractor-args=youtube:po_token=web.gvs+TOK2,{js_opt_a}"
            )),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, Some("web.gvs+TOK2"));

    let cmds = player.build_worker_ytdl_sync_commands(fmt, None);
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(js_opt_a),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, None);

    // (b) po_token と js_runtime_deno が両方 None のときだけ clr を送る
    crate::util::lock(&player.spawn_opts).js_runtime_deno = None;
    let cmds = player.build_worker_ytdl_sync_commands(fmt, None);
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("clr"),
            json!(""),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, None);

    // (c) js_runtime_deno 変更時に新しい結合値で set し、ytdl_verbose_enabled をリセットする
    player.ytdl_verbose_enabled.store(true, Ordering::Release);
    crate::util::lock(&player.spawn_opts).js_runtime_deno = Some(deno_b.clone());
    let cmds = player.build_worker_ytdl_sync_commands(fmt, None);
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(js_opt_b),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, None);
    assert!(!player.ytdl_verbose_enabled.load(Ordering::Acquire));

    player.record_worker_ytdl_applied(fmt, Some("web.gvs+TOK3"));
    player.ytdl_verbose_enabled.store(true, Ordering::Release);
    crate::util::lock(&player.spawn_opts).js_runtime_deno = Some(deno_c.clone());
    let cmds = player.build_worker_ytdl_sync_commands(fmt, Some("web.gvs+TOK3"));
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(format!(
                "extractor-args=youtube:po_token=web.gvs+TOK3,{js_opt_c}"
            )),
        ]]
    );
    player.record_worker_ytdl_applied(fmt, Some("web.gvs+TOK3"));
    assert!(!player.ytdl_verbose_enabled.load(Ordering::Acquire));

    player.abort_pump().await;
    drop(push_tx);
    srv.abort();

    // (d) PrefetchContext 接続時は DB の deno.path 変更を effective_js_runtime_deno が反映する
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let deno_file = dir.path().join("deno.exe");
    #[cfg(not(windows))]
    let deno_file = dir.path().join("deno");
    std::fs::write(&deno_file, b"stub").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&deno_file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let db = crate::db::Db::connect_in_memory().unwrap();
    db.setting_set(
        crate::yt::SETTING_DENO_PATH,
        &deno_file.display().to_string(),
    )
    .unwrap();
    let ctx = super::PrefetchContext {
        db: db.clone(),
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let (ipc, ev_rx, _received, push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        Some(ctx),
        None,
    )
    .await;
    assert_eq!(
        player.effective_js_runtime_deno(),
        Some(PathBuf::from(&deno_file))
    );
    let expected_raw = crate::yt::js_runtime_raw_option(Some(&deno_file)).unwrap();
    let cmds = player.build_worker_ytdl_sync_commands(fmt, Some("web.gvs+CTX"));
    assert_eq!(
        cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!(format!(
                "extractor-args=youtube:po_token=web.gvs+CTX,{expected_raw}"
            )),
        ]]
    );

    player.abort_pump().await;
    drop(push_tx);
    srv.abort();
}

#[test]
fn setting_player_smtc_defaults_on_and_respects_explicit_off() {
    assert_eq!(crate::mpv::SETTING_PLAYER_SMTC, "player.smtc");
    assert!(crate::mpv::parse_default_on_bool(None));
    assert!(crate::mpv::parse_default_on_bool(Some("on".into())));
    assert!(crate::mpv::parse_default_on_bool(Some("yes".into())));
    assert!(crate::mpv::parse_default_on_bool(Some(String::new())));
    for off in ["off", "OFF", "false", "0", "no", " no "] {
        assert!(
            !crate::mpv::parse_default_on_bool(Some(off.into())),
            "off 系文字列 {off:?} は false になること"
        );
    }
}

#[test]
fn parse_smtc_action_maps_next_previous_and_ignores_unknown() {
    use crate::ports::MediaTransportAction;
    assert_eq!(
        super::parse_smtc_action(&json!({ "event": "smtc-action", "action": "next" })),
        Some(MediaTransportAction::Next)
    );
    assert_eq!(
        super::parse_smtc_action(&json!({ "event": "smtc-action", "action": "previous" })),
        Some(MediaTransportAction::Previous)
    );
    for invalid in [
        json!({ "event": "smtc-action", "action": "pause" }),
        json!({ "event": "smtc-action", "action": "" }),
        json!({ "event": "smtc-action", "action": 1 }),
        json!({ "event": "smtc-action" }),
    ] {
        assert_eq!(
            super::parse_smtc_action(&invalid),
            None,
            "未知・不正ペイロードは無視すること: {invalid}"
        );
    }
}

/// P1-IPC-01: `player-action` の `"screenshot"` 変換と未知・不正値の無視、および
/// `event_pump` が `wake_host()` を呼ばずに `PlayerWindowAction::Screenshot` を送出すること。
#[tokio::test]
async fn p1_ipc_01_player_action_parses_screenshot_and_emits_without_wake_host() {
    use crate::ports::{AppEvent, EventSink, PlayerWindowAction};
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert_eq!(
        super::parse_player_action(&json!({ "event": "player-action", "action": "screenshot" })),
        Some(PlayerWindowAction::Screenshot)
    );
    for invalid in [
        json!({ "event": "player-action", "action": "Screenshot" }),
        json!({ "event": "player-action", "action": "unknown" }),
        json!({ "event": "player-action", "action": "" }),
        json!({ "event": "player-action", "action": 42 }),
        json!({ "event": "player-action" }),
    ] {
        assert_eq!(
            super::parse_player_action(&invalid),
            None,
            "未知・不正ペイロードは無視すること: {invalid}"
        );
    }

    struct RecordingSink {
        events: std::sync::Mutex<Vec<Arc<AppEvent>>>,
        wakes: AtomicUsize,
    }
    impl EventSink for RecordingSink {
        fn emit(&self, event: Arc<AppEvent>) {
            self.events.lock().unwrap().push(event);
        }
        fn wake_host(&self) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
    let sink = Arc::new(RecordingSink {
        events: std::sync::Mutex::new(Vec::new()),
        wakes: AtomicUsize::new(0),
    });
    let mut player = super::MpvPlayer::new_for_replay_test(1, "VID_P1_ACT", 0.0, false).await;
    // event_pump 起動前（単独所有状態）に Arc::get_mut で events を差し替える。
    let player_mut = Arc::get_mut(&mut player).expect("unique dummy player");
    player_mut.events = sink.clone();
    let player_id = player.instance_id();

    let pump = tokio::spawn(super::event_pump_boxed(player, ev_rx));
    ev_tx
        .send(crate::mpv::IpcEvent::Event {
            name: "player-action".to_string(),
            data: json!({ "event": "player-action", "action": "screenshot" }),
        })
        .await
        .unwrap();
    ev_tx
        .send(crate::mpv::IpcEvent::Event {
            name: "player-action".to_string(),
            data: json!({ "event": "player-action", "action": "invalid" }),
        })
        .await
        .unwrap();
    drop(ev_tx);
    pump.await.unwrap();

    assert_eq!(
        sink.wakes.load(Ordering::SeqCst),
        0,
        "player-action 配送時は wake_host() を呼ばないこと"
    );
    let captured = sink.events.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert!(matches!(
        captured[0].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::Screenshot,
        } if *instance_id == player_id
    ));
    assert_eq!(captured[0].event_name(), "player://window_action");
}

#[test]
fn build_set_smtc_meta_command_omits_unset_and_serializes_null_clear() {
    assert_eq!(
        super::build_set_smtc_meta_command(&super::SmtcMetaUpdate::default()),
        None
    );

    let full = super::SmtcMetaUpdate {
        title: Some(Some("動画タイトル".to_string())),
        artist: Some(None),
        can_next: Some(true),
        can_previous: Some(false),
        enabled: Some(true),
    };
    assert_eq!(
        super::build_set_smtc_meta_command(&full),
        Some(vec![
            json!("set-smtc-meta"),
            json!({
                "title": "動画タイトル",
                "artist": null,
                "can_next": true,
                "can_previous": false,
                "enabled": true,
            }),
        ])
    );

    let partial = super::SmtcMetaUpdate {
        enabled: Some(false),
        ..super::SmtcMetaUpdate::default()
    };
    assert_eq!(
        super::build_set_smtc_meta_command(&partial),
        Some(vec![json!("set-smtc-meta"), json!({ "enabled": false })])
    );
}

#[test]
fn respawn_smtc_meta_update_syncs_latest_enabled_only_for_ytb_player() {
    let empty = super::SmtcMetaUpdate::default();
    assert_eq!(
        super::respawn_smtc_meta_update(super::PlayerBackend::YtbPlayer, false, &empty),
        None
    );

    let last = super::SmtcMetaUpdate {
        title: Some(Some("再生中".into())),
        artist: Some(Some("投稿者".into())),
        can_next: Some(true),
        can_previous: Some(false),
        enabled: Some(true),
    };
    assert_eq!(
        super::respawn_smtc_meta_update(super::PlayerBackend::Mpv, false, &last),
        None
    );
    assert_eq!(
        super::respawn_smtc_meta_update(super::PlayerBackend::YtbPlayer, false, &last),
        Some(super::SmtcMetaUpdate {
            title: Some(Some("再生中".into())),
            artist: Some(Some("投稿者".into())),
            can_next: Some(true),
            can_previous: Some(false),
            enabled: Some(false),
        })
    );
}

/// OVM-CORE-01: OverlayMetaUpdate の is_empty / merge_from / build_set_overlay_meta_command /
/// respawn_overlay_meta_update / Mpv no-op を検証する。
#[tokio::test]
async fn ovm_core_01_overlay_meta_build_merge_respawn_and_backend_guard() {
    let empty = super::OverlayMetaUpdate::default();
    assert!(empty.is_empty());
    assert_eq!(super::build_set_overlay_meta_command(&empty), None);
    assert_eq!(
        super::respawn_overlay_meta_update(super::PlayerBackend::YtbPlayer, &empty),
        None
    );

    let mut merged = super::OverlayMetaUpdate::default();
    let quality_opts = vec![
        super::OverlayQualityOption {
            format: "bv*[height<=1080]+ba/b[height<=1080]".to_string(),
            label: "1080p".to_string(),
            selected: true,
        },
        super::OverlayQualityOption {
            format: "bv*+ba/b".to_string(),
            label: "最高".to_string(),
            selected: false,
        },
    ];
    let sponsor_segs = vec![super::OverlaySponsorSegment {
        start: 12.5,
        end: 34.0,
        color_rgb: 0x00D400,
        label: "スポンサー (スキップ)".to_string(),
    }];
    let patch_ja = super::OverlayMetaUpdate {
        lang: Some("ja".to_string()),
        quality_options: Some(quality_opts.clone()),
        loop_mode: Some("all".to_string()),
        can_bookmark: Some(true),
        sponsor_segments: Some(sponsor_segs.clone()),
        can_chat_popout: Some(true),
    };
    merged.merge_from(&patch_ja);
    merged.merge_from(&empty);
    assert_eq!(merged.lang.as_deref(), Some("ja"));
    assert_eq!(
        merged.quality_options.as_deref(),
        Some(quality_opts.as_slice())
    );
    assert_eq!(merged.loop_mode.as_deref(), Some("all"));
    assert_eq!(merged.can_bookmark, Some(true));
    assert_eq!(
        merged.sponsor_segments.as_deref(),
        Some(sponsor_segs.as_slice())
    );
    assert_eq!(merged.can_chat_popout, Some(true));
    assert_eq!(
        super::build_set_overlay_meta_command(&merged),
        Some(vec![
            json!("set-overlay-meta"),
            json!({
                "lang": "ja",
                "quality_options": [
                    { "format": "bv*[height<=1080]+ba/b[height<=1080]", "label": "1080p", "selected": true },
                    { "format": "bv*+ba/b", "label": "最高", "selected": false },
                ],
                "loop_mode": "all",
                "can_bookmark": true,
                "sponsor_segments": [
                    { "start": 12.5, "end": 34.0, "color_rgb": 0x00D400, "label": "スポンサー (スキップ)" }
                ],
                "can_chat_popout": true,
            })
        ])
    );
    // 差分マージ時に未指定フィールドが保持されること
    let patch_loop = super::OverlayMetaUpdate {
        loop_mode: Some("one".to_string()),
        ..super::OverlayMetaUpdate::default()
    };
    merged.merge_from(&patch_loop);
    assert_eq!(merged.lang.as_deref(), Some("ja"));
    assert_eq!(
        merged.quality_options.as_deref(),
        Some(quality_opts.as_slice())
    );
    assert_eq!(merged.loop_mode.as_deref(), Some("one"));
    assert_eq!(merged.can_bookmark, Some(true));
    assert_eq!(
        merged.sponsor_segments.as_deref(),
        Some(sponsor_segs.as_slice())
    );
    assert_eq!(merged.can_chat_popout, Some(true));
    assert_eq!(
        super::respawn_overlay_meta_update(super::PlayerBackend::Mpv, &merged),
        None
    );
    assert_eq!(
        super::respawn_overlay_meta_update(super::PlayerBackend::YtbPlayer, &merged),
        Some(merged.clone())
    );

    let (ytb_ipc, ytb_rx, ytb_received, ytb_push_tx, ytb_srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ytb_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ytb_ipc,
        ytb_rx,
        None,
        None,
    )
    .await;
    let patch_en = super::OverlayMetaUpdate {
        lang: Some("en".to_string()),
        can_bookmark: Some(false),
        ..super::OverlayMetaUpdate::default()
    };
    ytb_player.set_overlay_meta(&patch_en).await.expect("send");
    assert_eq!(*crate::util::lock(&ytb_player.last_overlay_meta), patch_en);
    assert_eq!(
        ytb_received.lock().expect("received").clone(),
        vec![json!(["set-overlay-meta", { "lang": "en", "can_bookmark": false }])]
    );
    ytb_player.abort_pump().await;
    drop(ytb_push_tx);
    ytb_srv.abort();

    let (mpv_ipc, mpv_rx, mpv_received, mpv_push_tx, mpv_srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let mpv_player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, mpv_ipc, mpv_rx, None, None)
            .await;
    mpv_player.set_overlay_meta(&patch_en).await.expect("noop");
    assert!(crate::util::lock(&mpv_player.last_overlay_meta).is_empty());
    assert!(mpv_received.lock().expect("received").is_empty());
    mpv_player.abort_pump().await;
    drop(mpv_push_tx);
    mpv_srv.abort();
}

/// P3-IPC-01: `player-action` の Phase 3 追加 4 種（`set-quality` / `cycle-loop` /
/// `copy-link` / `add-bookmark`）と不正 `format` 拒否・`wake_host()` 非呼び出しを検証する。
#[tokio::test]
async fn p3_ipc_01_player_action_parses_extended_actions_and_rejects_bad_format() {
    use crate::ports::{AppEvent, EventSink, PlayerWindowAction};
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert_eq!(
        super::parse_player_action(&json!({
            "event": "player-action",
            "action": "set-quality",
            "format": "  bv*[height<=1080]+ba/b  ",
        })),
        Some(PlayerWindowAction::SetQuality {
            format: "bv*[height<=1080]+ba/b".to_string(),
        })
    );
    assert_eq!(
        super::parse_player_action(&json!({ "event": "player-action", "action": "cycle-loop" })),
        Some(PlayerWindowAction::CycleLoop)
    );
    assert_eq!(
        super::parse_player_action(&json!({ "event": "player-action", "action": "copy-link" })),
        Some(PlayerWindowAction::CopyLink)
    );
    assert_eq!(
        super::parse_player_action(&json!({ "event": "player-action", "action": "add-bookmark" })),
        Some(PlayerWindowAction::AddBookmark)
    );

    let too_long = "a".repeat(crate::model::MAX_SETTING_VALUE_LEN + 1);
    let max_ok = "a".repeat(crate::model::MAX_SETTING_VALUE_LEN);
    assert_eq!(
        super::parse_player_action(&json!({
            "event": "player-action",
            "action": "set-quality",
            "format": max_ok,
        })),
        Some(PlayerWindowAction::SetQuality { format: max_ok })
    );
    for invalid in [
        json!({ "event": "player-action", "action": "set-quality" }),
        json!({ "event": "player-action", "action": "set-quality", "format": "" }),
        json!({ "event": "player-action", "action": "set-quality", "format": "   " }),
        json!({ "event": "player-action", "action": "set-quality", "format": 1080 }),
        json!({ "event": "player-action", "action": "set-quality", "format": "bv*\n+ba" }),
        json!({ "event": "player-action", "action": "set-quality", "format": "bv*+ba\r" }),
        json!({ "event": "player-action", "action": "set-quality", "format": "bv*\0+ba" }),
        json!({ "event": "player-action", "action": "set-quality", "format": too_long }),
    ] {
        assert_eq!(
            super::parse_player_action(&invalid),
            None,
            "不正な set-quality ペイロードを拒否すること: {invalid}"
        );
    }

    struct RecordingSink {
        events: std::sync::Mutex<Vec<Arc<AppEvent>>>,
        wakes: AtomicUsize,
    }
    impl EventSink for RecordingSink {
        fn emit(&self, event: Arc<AppEvent>) {
            self.events.lock().unwrap().push(event);
        }
        fn wake_host(&self) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(16);
    let sink = Arc::new(RecordingSink {
        events: std::sync::Mutex::new(Vec::new()),
        wakes: AtomicUsize::new(0),
    });
    let mut player = super::MpvPlayer::new_for_replay_test(1, "VID_P3_ACT", 0.0, false).await;
    Arc::get_mut(&mut player)
        .expect("unique dummy player")
        .events = sink.clone();
    let player_id = player.instance_id();

    let pump = tokio::spawn(super::event_pump_boxed(player, ev_rx));
    for data in [
        json!({ "event": "player-action", "action": "set-quality", "format": "bv*+ba/b" }),
        json!({ "event": "player-action", "action": "set-quality", "format": "   " }),
        json!({ "event": "player-action", "action": "cycle-loop" }),
        json!({ "event": "player-action", "action": "copy-link" }),
        json!({ "event": "player-action", "action": "add-bookmark" }),
    ] {
        ev_tx
            .send(crate::mpv::IpcEvent::Event {
                name: "player-action".to_string(),
                data,
            })
            .await
            .unwrap();
    }
    drop(ev_tx);
    pump.await.unwrap();

    assert_eq!(sink.wakes.load(Ordering::SeqCst), 0);
    let captured = sink.events.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert!(matches!(
        captured[0].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::SetQuality { format },
        } if *instance_id == player_id && format == "bv*+ba/b"
    ));
    assert!(matches!(
        captured[1].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::CycleLoop,
        } if *instance_id == player_id
    ));
    assert!(matches!(
        captured[2].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::CopyLink,
        } if *instance_id == player_id
    ));
    assert!(matches!(
        captured[3].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::AddBookmark,
        } if *instance_id == player_id
    ));
}

/// P4-CORE-01: `OverlaySponsorSegment` の正規化等値性・非有限値/0長区間フィルタ・
/// 24bit マスク・`can_chat_popout` 差分マージと `respawn` 再送を検証する。
#[test]
fn p4_core_01_overlay_sponsor_segments_sanitize_and_merge() {
    let neg_zero = super::OverlaySponsorSegment {
        start: -0.0,
        end: 10.0,
        color_rgb: 0x00FF00,
        label: "Sponsor (Skip)".to_string(),
    };
    let pos_zero = super::OverlaySponsorSegment {
        start: 0.0,
        end: 10.0,
        color_rgb: 0x00FF00,
        label: "Sponsor (Skip)".to_string(),
    };
    assert_eq!(neg_zero, pos_zero);

    let update = super::OverlayMetaUpdate {
        sponsor_segments: Some(vec![
            super::OverlaySponsorSegment {
                start: -0.0,
                end: 10.0,
                color_rgb: 0xFF12_3456,
                label: "Valid".to_string(),
            },
            super::OverlaySponsorSegment {
                start: f64::NAN,
                end: 10.0,
                color_rgb: 0x00FF00,
                label: "NaN".to_string(),
            },
            super::OverlaySponsorSegment {
                start: 1.0,
                end: f64::INFINITY,
                color_rgb: 0x00FF00,
                label: "Inf".to_string(),
            },
            super::OverlaySponsorSegment {
                start: -0.1,
                end: 5.0,
                color_rgb: 0x00FF00,
                label: "Neg".to_string(),
            },
            super::OverlaySponsorSegment {
                start: 5.0,
                end: 5.0,
                color_rgb: 0x00FF00,
                label: "ZeroLen".to_string(),
            },
            super::OverlaySponsorSegment {
                start: 8.0,
                end: 4.0,
                color_rgb: 0x00FF00,
                label: "Reversed".to_string(),
            },
        ]),
        can_chat_popout: Some(false),
        ..super::OverlayMetaUpdate::default()
    };
    assert!(!update.is_empty());
    let cmd = super::build_set_overlay_meta_command(&update).expect("command");
    assert_eq!(
        cmd,
        vec![
            json!("set-overlay-meta"),
            json!({
                "sponsor_segments": [
                    { "start": 0.0, "end": 10.0, "color_rgb": 0x12_3456, "label": "Valid" }
                ],
                "can_chat_popout": false,
            })
        ]
    );
    // -0.0 が +0.0 としてシリアライズされていることをビット表現で確認する。
    let start_val = cmd[1]["sponsor_segments"][0]["start"].as_f64().unwrap();
    assert_eq!(start_val.to_bits(), 0.0f64.to_bits());

    let only_popout = super::OverlayMetaUpdate {
        can_chat_popout: Some(true),
        ..super::OverlayMetaUpdate::default()
    };
    assert!(!only_popout.is_empty());
    let mut merged = update.clone();
    merged.merge_from(&only_popout);
    assert_eq!(merged.can_chat_popout, Some(true));
    assert_eq!(merged.sponsor_segments, update.sponsor_segments);
    assert_eq!(
        super::respawn_overlay_meta_update(super::PlayerBackend::YtbPlayer, &merged),
        Some(merged)
    );

    // 256 件上限（無効要素が上限枠を消費しないこと）・制御文字除去・空白のみ除外・UTF-8 安全な 256B 切り詰め
    let mut mixed = vec![
        super::OverlaySponsorSegment {
            start: 0.0,
            end: 5.0,
            color_rgb: 0x00FF00,
            label: "   \n\0\t  ".to_string(),
        },
        super::OverlaySponsorSegment {
            start: 0.0,
            end: 5.0,
            color_rgb: 0x00FF00,
            label: format!("  Sponsor\n\0 {}", "あ".repeat(100)),
        },
    ];
    for i in 0..300 {
        mixed.push(super::OverlaySponsorSegment {
            start: i as f64,
            end: (i + 1) as f64,
            color_rgb: 0x00D400,
            label: format!("Seg {i}"),
        });
    }
    let sanitized_cmd = super::build_set_overlay_meta_command(&super::OverlayMetaUpdate {
        sponsor_segments: Some(mixed),
        ..super::OverlayMetaUpdate::default()
    })
    .expect("sanitized command");
    let arr = sanitized_cmd[1]["sponsor_segments"].as_array().unwrap();
    assert_eq!(arr.len(), 256);
    let first_label = arr[0]["label"].as_str().unwrap();
    assert!(!first_label.chars().any(char::is_control));
    assert!(first_label.starts_with("Sponsor "));
    assert!(first_label.len() <= 256);
    assert_eq!(arr[255]["label"].as_str().unwrap(), "Seg 254");
}

/// P4-CORE-02: `player-action` の `chat-popout` 解析と `wake_host()` 非呼び出しを検証する。
#[tokio::test]
async fn p4_core_02_player_action_chat_popout_without_wake_host() {
    use crate::ports::{AppEvent, EventSink, PlayerWindowAction};
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert_eq!(
        super::parse_player_action(&json!({ "event": "player-action", "action": "chat-popout" })),
        Some(PlayerWindowAction::ChatPopout)
    );

    struct RecordingSink {
        events: std::sync::Mutex<Vec<Arc<AppEvent>>>,
        wakes: AtomicUsize,
    }
    impl EventSink for RecordingSink {
        fn emit(&self, event: Arc<AppEvent>) {
            self.events.lock().unwrap().push(event);
        }
        fn wake_host(&self) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(4);
    let sink = Arc::new(RecordingSink {
        events: std::sync::Mutex::new(Vec::new()),
        wakes: AtomicUsize::new(0),
    });
    let mut player = super::MpvPlayer::new_for_replay_test(1, "VID_P4_CHAT", 0.0, false).await;
    Arc::get_mut(&mut player)
        .expect("unique dummy player")
        .events = sink.clone();
    let player_id = player.instance_id();

    let pump = tokio::spawn(super::event_pump_boxed(player, ev_rx));
    ev_tx
        .send(crate::mpv::IpcEvent::Event {
            name: "player-action".to_string(),
            data: json!({ "event": "player-action", "action": "chat-popout" }),
        })
        .await
        .unwrap();
    drop(ev_tx);
    pump.await.unwrap();

    assert_eq!(sink.wakes.load(Ordering::SeqCst), 0);
    let captured = sink.events.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert!(matches!(
        captured[0].as_ref(),
        AppEvent::PlayerWindowAction {
            instance_id,
            action: PlayerWindowAction::ChatPopout,
        } if *instance_id == player_id
    ));
}

#[tokio::test]
async fn set_smtc_meta_sends_for_ytb_player_updates_state_and_is_noop_for_mpv() {
    let (ytb_ipc, ytb_rx, ytb_received, ytb_push_tx, ytb_srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ytb_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ytb_ipc,
        ytb_rx,
        None,
        None,
    )
    .await;

    let update = super::SmtcMetaUpdate {
        title: Some(Some("テスト動画".into())),
        artist: Some(Some("テスト投稿者".into())),
        can_next: Some(true),
        can_previous: Some(false),
        enabled: Some(false),
    };
    ytb_player.set_smtc_meta(&update).await.unwrap();
    let ytb_cmds = ytb_received.lock().unwrap().clone();
    assert_eq!(
        ytb_cmds,
        vec![json!([
            "set-smtc-meta",
            {
                "title": "テスト動画",
                "artist": "テスト投稿者",
                "can_next": true,
                "can_previous": false,
                "enabled": false
            }
        ])]
    );
    assert!(!crate::util::lock(&ytb_player.spawn_opts).smtc_enabled);
    assert_eq!(*crate::util::lock(&ytb_player.last_smtc_meta), update);
    ytb_player.abort_pump().await;
    drop(ytb_push_tx);
    ytb_srv.abort();

    let (mpv_ipc, mpv_rx, mpv_received, mpv_push_tx, mpv_srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let mpv_player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, mpv_ipc, mpv_rx, None, None)
            .await;
    mpv_player.set_smtc_meta(&update).await.unwrap();
    assert!(!mpv_player.record_smtc_enabled(false));
    assert!(mpv_received.lock().unwrap().is_empty());
    assert!(crate::util::lock(&mpv_player.last_smtc_meta).is_empty());
    mpv_player.abort_pump().await;
    drop(mpv_push_tx);
    mpv_srv.abort();
}

struct Cr04TestTracingCollector {
    messages: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl tracing::Subscriber for Cr04TestTracingCollector {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct MsgVisitor(String);
        impl tracing::field::Visit for MsgVisitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.0 = value.to_string();
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut visitor = MsgVisitor(String::new());
        event.record(&mut visitor);
        if !visitor.0.is_empty() {
            self.messages.lock().unwrap().push(visitor.0);
        }
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

async fn spawn_post_prop_error_ipc_worker(
    reject_manifest: bool,
    disconnect_after_loadfile: bool,
) -> (
    super::IpcClient,
    tokio::sync::mpsc::Receiver<super::IpcEvent>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(32);

    #[cfg(windows)]
    let (client, server_handle) = {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let pipe = std::path::PathBuf::from(format!(
            r"\\.\pipe\ytb-player-cr04-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let server = ServerOptions::new().create(&pipe).unwrap();
        let handle = tokio::spawn(async move {
            server.connect().await.unwrap();
            let (r, mut w) = tokio::io::split(server);
            if reject_manifest {
                let _ = w.write_all(b"{\"event\":\"file-loaded\"}\n").await;
            }
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let req_id = v["request_id"].as_u64().unwrap();
                let cmd = &v["command"];
                let cmd_name = cmd[0].as_str().unwrap_or("");
                let reply = if cmd_name == "load-manifest" && reject_manifest {
                    json!({"request_id": req_id, "error": "invalid parameter"})
                } else if cmd_name == "set_property"
                    && matches!(
                        cmd[1].as_str(),
                        Some("pause" | "fullscreen" | "ab-loop-a" | "ab-loop-b" | "sid")
                    )
                {
                    json!({"request_id": req_id, "error": "property error"})
                } else {
                    json!({"request_id": req_id, "error": "success"})
                };
                if w.write_all((reply.to_string() + "\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
                if cmd_name == "loadfile" && disconnect_after_loadfile {
                    break;
                }
            }
        });
        let client = ClientOptions::new().open(&pipe).unwrap();
        (super::IpcClient::from_stream(client, ev_tx), handle)
    };

    #[cfg(unix)]
    let (client, server_handle) = {
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("cr04.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = tokio::spawn(async move {
            let _keep_dir = dir;
            if let Ok((stream, _)) = listener.accept().await {
                let (r, mut w) = stream.into_split();
                if reject_manifest {
                    let _ = w.write_all(b"{\"event\":\"file-loaded\"}\n").await;
                }
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let req_id = v["request_id"].as_u64().unwrap();
                    let cmd = &v["command"];
                    let cmd_name = cmd[0].as_str().unwrap_or("");
                    let reply = if cmd_name == "load-manifest" && reject_manifest {
                        json!({"request_id": req_id, "error": "invalid parameter"})
                    } else if cmd_name == "set_property"
                        && matches!(
                            cmd[1].as_str(),
                            Some("pause" | "fullscreen" | "ab-loop-a" | "ab-loop-b" | "sid")
                        )
                    {
                        json!({"request_id": req_id, "error": "property error"})
                    } else {
                        json!({"request_id": req_id, "error": "success"})
                    };
                    if w.write_all((reply.to_string() + "\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if cmd_name == "loadfile" && disconnect_after_loadfile {
                        break;
                    }
                }
            }
        });
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        (super::IpcClient::from_stream(stream, ev_tx), handle)
    };

    (client, ev_rx, server_handle)
}

/// CR-04: `load-manifest` 拒否委譲時は後続 `pause` / `ab-loop-*` エラーへ進まず
/// 即座に `Ok(())` を返す。
#[tokio::test]
async fn cr04_manifest_rejection_returns_before_post_load_errors() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let hook: super::PrefetchResolverHook = Arc::new(move |key, _timeout| {
        Box::pin(async move {
            Ok(super::super::prefetch::PrefetchedManifest {
                manifest: super::super::prefetch::IpcManifestPayload {
                    video: super::super::prefetch::IpcManifestStreamSource {
                        url: format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        headers: BTreeMap::new(),
                        ext: "mp4".to_string(),
                        protocol: "https".to_string(),
                        codec: "av01".to_string(),
                        width: Some(1920),
                        height: Some(1080),
                        fps: Some(60.0),
                    },
                    audio: None,
                    duration_seconds: Some(60.0),
                    is_live: None,
                    subtitles: Vec::new(),
                    title: "Rejected".to_string(),
                    source_url: None,
                },
                expires_at: Instant::now() + Duration::from_secs(600),
                vod_cacheable: true,
                evicted: Arc::default(),
            })
        })
    });

    let (ipc, ev_rx, server_handle) = spawn_post_prop_error_ipc_worker(true, false).await;
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        Some(hook),
    )
    .await;
    let mut loaded_rx = player.subscribe_file_loaded();
    let mut prefetch_rx = player.subscribe_prefetch_settled().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *loaded_rx.borrow() < 1 {
            loaded_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(player.set_queue(vec![arm(1, "VID_CR04_REJ")], false, None));
    tokio::time::timeout(Duration::from_secs(2), async {
        while *prefetch_rx.borrow() != super::PrefetchStatus::Ready("VID_CR04_REJ".to_string()) {
            prefetch_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    let msgs = Arc::new(Mutex::new(Vec::<String>::new()));
    let subscriber = Cr04TestTracingCollector {
        messages: Arc::clone(&msgs),
    };
    let _guard = tracing::subscriber::set_default(subscriber);
    let res = player.switch_video("VID_CR04_REJ", 0.0).await;
    drop(_guard);

    assert!(res.is_ok(), "拒否委譲時は Ok(()) を返すこと: {res:?}");
    let captured = msgs.lock().unwrap().clone();
    assert!(
        captured
            .iter()
            .any(|m| m.contains("loadfile フォールバックへ委譲")),
        "拒否委譲の警告ログが記録されること: {captured:?}"
    );
    assert!(
        !captured
            .iter()
            .any(|m| m.contains("pause 解除に失敗") || m.contains("A-B リピート解除に失敗")),
        "拒否委譲時は後処理プロパティ警告へ進まないこと: {captured:?}"
    );

    player.abort_pump().await;
    server_handle.abort();
}

/// CR-04: `ytb-player`・外部 `mpv` のロード後プロパティ設定エラー（および後処理バッチ送信失敗）は
/// 警告ログのみに留めて `Ok(())` を返し、`video_id` 等の状態更新を完了させる。
#[tokio::test]
async fn cr04_post_load_property_errors_warn_and_update_video_state() {
    use std::sync::{Arc, Mutex};

    // ytb-player 経路
    let (ytb_ipc, ytb_rx, ytb_srv) = spawn_post_prop_error_ipc_worker(false, false).await;
    let ytb_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ytb_ipc,
        ytb_rx,
        None,
        None,
    )
    .await;
    let ytb_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
    let _guard = tracing::subscriber::set_default(Cr04TestTracingCollector {
        messages: Arc::clone(&ytb_msgs),
    });
    ytb_player.switch_video("VID_CR04_YTB", 0.0).await.unwrap();
    drop(_guard);
    assert_eq!(ytb_player.video_id(), "VID_CR04_YTB");
    let captured = ytb_msgs.lock().unwrap().clone();
    assert!(captured.iter().any(|m| m.contains("pause 解除に失敗")));
    assert!(captured
        .iter()
        .any(|m| m.contains("A-B リピート解除に失敗")));
    ytb_player.abort_pump().await;
    ytb_srv.abort();

    // 外部 mpv 経路（個別プロパティエラー）
    let (mpv_ipc, mpv_rx, mpv_srv) = spawn_post_prop_error_ipc_worker(false, false).await;
    let mpv_player =
        super::MpvPlayer::new_for_ipc_test(super::PlayerBackend::Mpv, mpv_ipc, mpv_rx, None, None)
            .await;
    let mpv_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
    let _guard = tracing::subscriber::set_default(Cr04TestTracingCollector {
        messages: Arc::clone(&mpv_msgs),
    });
    mpv_player.switch_video("VID_CR04_MPV", 0.0).await.unwrap();
    drop(_guard);
    assert_eq!(mpv_player.video_id(), "VID_CR04_MPV");
    assert!(mpv_msgs
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.contains("後処理プロパティ設定に失敗")));
    mpv_player.abort_pump().await;
    mpv_srv.abort();

    // 外部 mpv 経路（loadfile 成功後に後処理 command_batch 自体が失敗）
    let (disc_ipc, disc_rx, disc_srv) = spawn_post_prop_error_ipc_worker(false, true).await;
    let disc_player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::Mpv,
        disc_ipc,
        disc_rx,
        None,
        None,
    )
    .await;
    let disc_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
    let _guard = tracing::subscriber::set_default(Cr04TestTracingCollector {
        messages: Arc::clone(&disc_msgs),
    });
    disc_player
        .switch_video("VID_CR04_MPV_DISC", 0.0)
        .await
        .unwrap();
    drop(_guard);
    assert_eq!(disc_player.video_id(), "VID_CR04_MPV_DISC");
    assert!(disc_msgs
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.contains("後処理コマンド送信に失敗")));
    disc_player.abort_pump().await;
    disc_srv.abort();
}

#[tokio::test]
async fn load_initial_media_twitch_cache_hit_never_syncs_po_token() {
    let db = crate::db::Db::connect_in_memory().unwrap();
    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+SECRET")
        .unwrap();

    let shared_cache = Arc::new(super::super::manifest_cache::ManifestCache::default());
    let tw_id = "tw:vod:123456789";

    let (ipc, ev_rx, received, _push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx = super::PrefetchContext {
        db,
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        Some(ctx),
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    let params = player.prefetch.resolve_effective_params(None);
    assert_eq!(params.po_token.as_deref(), Some("web.gvs+SECRET"));
    let key = super::PrefetchKey {
        video_id: tw_id.to_string(),
        ytdl_format: params.ytdl_format,
        po_token: None,
        ytdlp_program: params.ytdlp_program,
        js_runtime_deno: params.js_runtime_deno,
    };
    assert!(shared_cache.insert_at(
        key,
        make_vod_cache_entry(tw_id, std::time::Duration::from_secs(600)),
        std::time::Instant::now(),
    ));
    player.mutate_state(|st| {
        st.video_id = tw_id.to_string();
        ((), true)
    });
    *crate::util::lock(&player.applied_po_token) = None;

    player
        .load_initial_media(super::PlayerBackend::YtbPlayer, 0.0)
        .await
        .expect("Twitch load_initial_media 成功");

    let cmds = received.lock().unwrap().clone();
    assert!(
        !cmds
            .iter()
            .any(|c| c[0] == "change-list" && c[1] == "ytdl-raw-options"),
        "Twitch 初回 ManifestCache ヒット時に po_token を同期しないこと: {cmds:?}"
    );
    let manifest_cmd = cmds
        .iter()
        .find(|c| c[0] == "load-manifest")
        .expect("load-manifest が送出されること");
    assert_eq!(
        manifest_cmd[1]["source_url"],
        json!("https://www.twitch.tv/videos/123456789")
    );
    assert_eq!(*crate::util::lock(&player.applied_po_token), None);

    player.abort_pump().await;
    srv.abort();
}

#[tokio::test]
async fn ytdl_sync_clears_po_token_on_twitch_and_restores_on_youtube() {
    let db = crate::db::Db::connect_in_memory().unwrap();
    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+SECRET")
        .unwrap();

    let (ipc, ev_rx, _received, _push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx = super::PrefetchContext {
        db,
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player = super::MpvPlayer::new_for_ipc_test(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        Some(ctx),
        None,
    )
    .await;

    // YouTube 再生済みで po_token が適用された状態から Twitch へ切り替えると clr が出る
    *crate::util::lock(&player.applied_po_token) = Some("web.gvs+SECRET".to_string());
    let tw_po = crate::mpv::effective_po_token_for_video("tw:live:shroud", Some("web.gvs+SECRET"));
    assert_eq!(tw_po, None);
    let clear_cmds =
        player.build_worker_ytdl_sync_commands(super::super::DEFAULT_YTDL_FORMAT, tw_po.as_deref());
    assert_eq!(
        clear_cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("clr"),
            json!(""),
        ]]
    );
    player.record_worker_ytdl_applied(super::super::DEFAULT_YTDL_FORMAT, tw_po.as_deref());
    assert_eq!(*crate::util::lock(&player.applied_po_token), None);

    // 続けて YouTube へ切り替えると再び po_token が set される
    let yt_po = crate::mpv::effective_po_token_for_video("dQw4w9WgXcQ", Some("web.gvs+SECRET"));
    let set_cmds =
        player.build_worker_ytdl_sync_commands(super::super::DEFAULT_YTDL_FORMAT, yt_po.as_deref());
    assert_eq!(
        set_cmds,
        vec![vec![
            json!("change-list"),
            json!("ytdl-raw-options"),
            json!("set"),
            json!("extractor-args=youtube:po_token=web.gvs+SECRET"),
        ]]
    );

    // Twitch 起動時の fallback_po_token が消えないことも確認（DB なし経路）
    let mut tw_opts = base_spawn_opts();
    tw_opts.video_id = "tw:live:shroud".to_string();
    tw_opts.po_token = Some("  web.gvs+FALLBACK  ".to_string());
    let raw_po = tw_opts
        .po_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ctrl = super::PrefetchController::new(
        super::PlayerBackend::YtbPlayer,
        None,
        tw_opts.ytdl_format.clone(),
        raw_po,
        0,
        None,
        None,
        None,
        Arc::new(super::super::manifest_cache::ManifestCache::default()),
    );
    assert_eq!(
        ctrl.resolve_effective_params(None).po_token.as_deref(),
        Some("web.gvs+FALLBACK")
    );

    player.abort_pump().await;
    srv.abort();
}

#[tokio::test]
async fn wave2a_record_resolved_manifest_event_matches_key_and_warms_shared_cache() {
    let db = crate::db::Db::connect_in_memory().unwrap();
    db.setting_set(crate::yt::SETTING_QUALITY_FORMAT, "best")
        .unwrap();
    let shared_cache = Arc::new(super::super::manifest_cache::ManifestCache::default());

    let (ipc1, ev_rx1, _received1, _push_tx1, srv1) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx1 = super::PrefetchContext {
        db: db.clone(),
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player1 = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc1,
        ev_rx1,
        Some(ctx1),
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    let params = player1.prefetch.resolve_effective_params(None);
    let vid = "dQw4w9WgXcQ";
    let src_url = format!("https://www.youtube.com/watch?v={vid}");
    let key = super::PrefetchKey {
        video_id: vid.to_string(),
        ytdl_format: params.ytdl_format.clone(),
        po_token: None,
        ytdlp_program: params.ytdlp_program.clone(),
        js_runtime_deno: params.js_runtime_deno.clone(),
    };
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let make_event = |url: &str, fmt: &str| {
        json!({
            "source_url": url,
            "format_expression": fmt,
            "manifest": {
                "video": {
                    "url": format!("https://rr1---sn-test.googlevideo.com/v?expire={}", now_unix + 3600),
                    "ext": "mp4",
                    "protocol": "https",
                    "codec": "avc1",
                    "width": 1920,
                    "height": 1080,
                    "fps": 60.0
                },
                "duration_seconds": 180.0,
                "raw_is_live": false,
                "raw_live_status": "not_live",
                "subtitles": [],
                "title": "Feedback VOD",
                "source_url": url
            }
        })
    };

    // arm_load_with_prefetch_key 後に URL / format 不一致の旧イベントが届いても消費せず拒否
    player1.arm_load_with_prefetch_key(&src_url, json!({}), Some(key.clone()));
    assert!(!player1.record_resolved_manifest_event(&make_event(
        "https://www.youtube.com/watch?v=OTHER_VIDEO",
        &params.ytdl_format
    )));
    assert!(!player1.record_resolved_manifest_event(&make_event(&src_url, "720p")));
    assert!(shared_cache
        .get_at(&key, std::time::Instant::now())
        .is_none());

    // 正しいイベントで共有 ManifestCache へ登録され、スロットは 1 回で消費される
    assert!(player1.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));
    assert!(shared_cache
        .get_at(&key, std::time::Instant::now())
        .is_some());
    assert!(!player1.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));

    // arm_load_manifest / clear_pending_loadfile_key 後は受理しない
    player1.arm_load_with_prefetch_key(&src_url, json!({}), Some(key.clone()));
    player1.arm_load_manifest(&src_url, json!({}));
    assert!(!player1.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));

    player1.arm_load_with_prefetch_key(&src_url, json!({}), Some(key.clone()));
    player1.clear_pending_loadfile_key();
    assert!(!player1.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));

    // load_gen 進行後の旧イベントは拒否
    player1.arm_load_with_prefetch_key(&src_url, json!({}), Some(key.clone()));
    player1
        .load_gen
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert!(!player1.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));

    // 別プレイヤーが共有 ManifestCache ヒットで初回 load-manifest を送出する
    let (ipc2, ev_rx2, received2, _push_tx2, srv2) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx2 = super::PrefetchContext {
        db: db.clone(),
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player2 = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc2,
        ev_rx2,
        Some(ctx2),
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    player2.mutate_state(|st| {
        st.video_id = vid.to_string();
        ((), true)
    });
    player2
        .load_initial_media(super::PlayerBackend::YtbPlayer, 0.0)
        .await
        .expect("cache hit load_initial_media");
    let cmds2 = received2.lock().unwrap().clone();
    assert!(
        cmds2.iter().any(|c| c[0] == "load-manifest"),
        "共有 ManifestCache ヒットで load-manifest を送出すること: {cmds2:?}"
    );
    assert!(
        !cmds2.iter().any(|c| c[0] == "loadfile"),
        "キャッシュヒット時に loadfile へ落ちないこと: {cmds2:?}"
    );

    // 外部 mpv バックエンドでは manifest-resolved を受理しない
    let (ipc3, ev_rx3, _received3, _push_tx3, srv3) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let mpv_player = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::Mpv,
        ipc3,
        ev_rx3,
        None,
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    mpv_player.arm_load_with_prefetch_key(&src_url, json!({}), Some(key));
    assert!(!mpv_player.record_resolved_manifest_event(&make_event(&src_url, &params.ytdl_format)));

    mpv_player.abort_pump().await;
    srv3.abort();
    player2.abort_pump().await;
    srv2.abort();
    player1.abort_pump().await;
    srv1.abort();
}

#[tokio::test]
async fn wave2a_load_error_evicts_pending_video_cache_and_clears_pending_key() {
    use std::time::Duration;

    let shared_cache = Arc::new(super::super::manifest_cache::ManifestCache::default());
    let (ipc, ev_rx, _received, push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let player = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        None,
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    let now = std::time::Instant::now();
    let k_fail = make_vod_cache_key("VID_FAIL001", "best");
    let k_keep = make_vod_cache_key("VID_KEEP002", "best");
    shared_cache.insert_at(
        k_fail.clone(),
        make_vod_cache_entry("VID_FAIL001", Duration::from_secs(300)),
        now,
    );
    shared_cache.insert_at(
        k_keep.clone(),
        make_vod_cache_entry("VID_KEEP002", Duration::from_secs(300)),
        now,
    );
    // 旧動画 VID_KEEP002 が state に残っている切替直後のエラーでも、
    // pending_loadfile_key の新動画 VID_FAIL001 だけ Evict され VID_KEEP002 は温存されること。
    player.mutate_state(|st| {
        st.video_id = "VID_KEEP002".to_string();
        ((), true)
    });
    let mut ended_rx = player.subscribe_ended();
    player.arm_load_with_prefetch_key(
        "https://www.youtube.com/watch?v=VID_FAIL001",
        json!({}),
        Some(k_fail.clone()),
    );
    push_tx
        .send(
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "ERROR: [youtube] VID_FAIL001: Video unavailable\n"
            })
            .to_string(),
        )
        .await
        .unwrap();
    push_tx
        .send(
            json!({
                "event": "log-message",
                "prefix": "ytdl_hook",
                "level": "error",
                "text": "youtube-dl failed\n"
            })
            .to_string(),
        )
        .await
        .unwrap();
    push_tx
        .send(json!({ "event": "end-file", "reason": "error" }).to_string())
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(2), ended_rx.recv())
        .await
        .expect("ended timeout")
        .expect("ended recv");
    assert_eq!(ended.reason, "error");
    assert!(
        shared_cache
            .get_at(&k_fail, std::time::Instant::now())
            .is_none(),
        "失敗した動画のキャッシュが Evict されること"
    );
    assert!(
        shared_cache
            .get_at(&k_keep, std::time::Instant::now())
            .is_some(),
        "無関係な旧動画のキャッシュは誤 Evict されないこと"
    );
    assert!(player
        .pending_loadfile_video_id(player.load_gen.load(std::sync::atomic::Ordering::SeqCst))
        .is_none());

    player.abort_pump().await;
    srv.abort();

    // dispatch_ytb_player_batch_load で loadfile が MpvError で失敗した際も pending_loadfile_key をクリアする
    let (ipc2, ev_rx2, _received2, _push_tx2, srv2) =
        spawn_mock_ipc_worker(MockManifestBehavior::FailLoadfileMpvError).await;
    let player2 = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc2,
        ev_rx2,
        None,
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    let key2 = make_vod_cache_key("VID_FAIL003", "best");
    player2.arm_load_with_prefetch_key(
        "https://www.youtube.com/watch?v=VID_FAIL003",
        json!({}),
        Some(key2),
    );
    let batch = super::manifest_load::build_ytb_player_load_batch(
        Vec::new(),
        crate::mpv::ipc::IpcBatchCommand::Json(vec![
            json!("loadfile"),
            json!("https://www.youtube.com/watch?v=VID_FAIL003"),
            json!("replace"),
            json!(-1),
            json!({}),
        ]),
        false,
    );
    let res = player2
        .dispatch_ytb_player_batch_load(batch, false, false, "VID_FAIL003", "best", None, None)
        .await;
    assert!(res.is_err());
    assert!(player2
        .pending_loadfile_video_id(player2.load_gen.load(std::sync::atomic::Ordering::SeqCst))
        .is_none());

    player2.abort_pump().await;
    srv2.abort();
}

#[tokio::test]
async fn wave2a_feedback_key_tracks_worker_applied_settings_after_db_change() {
    use super::super::player_args::effective_ytdlp_program;

    // 1. effective_ytdlp_program は format_ytdl_path_script_opt の受理可否と一致して正規化する
    assert_eq!(effective_ytdlp_program(None), "yt-dlp");
    assert_eq!(effective_ytdlp_program(Some("")), "yt-dlp");
    assert_eq!(
        effective_ytdlp_program(Some("C:\\bad\nytdlp.exe")),
        "yt-dlp"
    );
    assert_eq!(
        effective_ytdlp_program(Some(r#"C:\bad"quote\yt-dlp.exe"#)),
        "yt-dlp"
    );
    assert_eq!(
        effective_ytdlp_program(Some("/usr/local/bin/yt-dlp")),
        "/usr/local/bin/yt-dlp"
    );

    let tmp = tempfile::tempdir().unwrap();
    let make_dummy_exec = |name: &str| {
        let p = tmp.path().join(crate::yt::executable_file_name(name));
        std::fs::write(&p, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        p
    };
    let old_ytdlp = make_dummy_exec("ytdlp_old");
    let new_ytdlp = make_dummy_exec("ytdlp_new");
    let old_deno = make_dummy_exec("deno_old");
    let new_deno = make_dummy_exec("deno_new");

    let db = crate::db::Db::connect_in_memory().unwrap();
    db.setting_set(crate::yt::SETTING_QUALITY_FORMAT, "1080p")
        .unwrap();
    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+OLD")
        .unwrap();
    db.setting_set(crate::yt::SETTING_YTDLP_PATH, &old_ytdlp.to_string_lossy())
        .unwrap();
    db.setting_set(crate::yt::SETTING_DENO_PATH, &old_deno.to_string_lossy())
        .unwrap();

    let shared_cache = Arc::new(super::super::manifest_cache::ManifestCache::default());
    let (ipc, ev_rx, _received, _push_tx, srv) =
        spawn_mock_ipc_worker(MockManifestBehavior::Succeed).await;
    let ctx = super::PrefetchContext {
        db: db.clone(),
        ytdlp_resolver: crate::yt::YtDlpResolver::new(None),
    };
    let player = super::MpvPlayer::new_for_ipc_test_with_cache(
        super::PlayerBackend::YtbPlayer,
        ipc,
        ev_rx,
        Some(ctx),
        None,
        Arc::clone(&shared_cache),
    )
    .await;
    let vid = "dQw4w9WgXcQ";
    let src_url = format!("https://www.youtube.com/watch?v={vid}");
    player.mutate_state(|st| {
        st.video_id = vid.to_string();
        ((), true)
    });
    *crate::util::lock(&player.applied_ytdl_format) = "1080p".to_string();
    *crate::util::lock(&player.applied_po_token) = Some("web.gvs+OLD".to_string());
    *crate::util::lock(&player.applied_ytdlp_program) = old_ytdlp.to_string_lossy().to_string();
    *crate::util::lock(&player.applied_js_runtime_deno) = Some(old_deno.clone());
    *crate::util::lock(&player.applied_js_runtime_raw) =
        crate::yt::js_runtime_raw_option(Some(old_deno.as_path()));

    // DB 上の po_token / ytdlp.path / deno.path を新値へ変更（ワーカーは旧条件のまま継続稼働）
    db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+NEW")
        .unwrap();
    db.setting_set(crate::yt::SETTING_YTDLP_PATH, &new_ytdlp.to_string_lossy())
        .unwrap();
    db.setting_set(crate::yt::SETTING_DENO_PATH, &new_deno.to_string_lossy())
        .unwrap();

    // 2. apply_global_quality (-> reload_with_quality) は ytdl-format のみ更新するため、
    // 還流キーは旧 po_token / ytdlp / deno を維持する
    player
        .apply_global_quality("720p")
        .await
        .expect("apply_global_quality 成功");
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ev_720 = json!({
        "source_url": src_url,
        "format_expression": "720p",
        "manifest": {
            "video": {
                "url": format!("https://rr1---sn-test.googlevideo.com/v?expire={}", now_unix + 3600),
                "ext": "mp4",
                "protocol": "https",
                "codec": "avc1"
            },
            "duration_seconds": 120.0,
            "raw_is_live": false,
            "raw_live_status": "not_live",
            "subtitles": [],
            "title": "Reload VOD",
            "source_url": src_url
        }
    });
    assert!(player.record_resolved_manifest_event(&ev_720));

    let old_applied_key_720 = super::PrefetchKey {
        video_id: vid.to_string(),
        ytdl_format: "720p".to_string(),
        po_token: Some("web.gvs+OLD".to_string()),
        ytdlp_program: old_ytdlp.to_string_lossy().to_string(),
        js_runtime_deno: Some(old_deno.clone()),
    };
    let stale_db_key_720 = super::PrefetchKey {
        video_id: vid.to_string(),
        ytdl_format: "720p".to_string(),
        po_token: Some("web.gvs+NEW".to_string()),
        ytdlp_program: new_ytdlp.to_string_lossy().to_string(),
        js_runtime_deno: Some(new_deno.clone()),
    };
    assert!(
        shared_cache
            .get_at(&old_applied_key_720, std::time::Instant::now())
            .is_some(),
        "reload_with_quality の還流はワーカー実適用キーへ登録されること"
    );
    assert!(
        shared_cache
            .get_at(&stale_db_key_720, std::time::Instant::now())
            .is_none(),
        "未適用の新 DB 条件キーへ誤登録されないこと"
    );

    // 3. switch_video (load_video_inner) で sync_cmds が成功すると po_token / deno は新値へ追従するが、
    // IPC 更新不可の ytdlp_program は起動時の旧値を維持する
    let vid2 = "M7lc1UVf-VE";
    let src_url2 = format!("https://www.youtube.com/watch?v={vid2}");
    player
        .switch_video(vid2, 0.0)
        .await
        .expect("switch_video 成功");
    let ev_vid2 = json!({
        "source_url": src_url2,
        "format_expression": "1080p",
        "manifest": {
            "video": {
                "url": format!("https://rr1---sn-test.googlevideo.com/v2?expire={}", now_unix + 3600),
                "ext": "mp4",
                "protocol": "https",
                "codec": "avc1"
            },
            "duration_seconds": 120.0,
            "raw_is_live": false,
            "raw_live_status": "not_live",
            "subtitles": [],
            "title": "Switch VOD",
            "source_url": src_url2
        }
    });
    assert!(player.record_resolved_manifest_event(&ev_vid2));

    let expected_switch_key = super::PrefetchKey {
        video_id: vid2.to_string(),
        ytdl_format: "1080p".to_string(),
        po_token: Some("web.gvs+NEW".to_string()),
        ytdlp_program: old_ytdlp.to_string_lossy().to_string(),
        js_runtime_deno: Some(new_deno.clone()),
    };
    let wrong_ytdlp_switch_key = super::PrefetchKey {
        video_id: vid2.to_string(),
        ytdl_format: "1080p".to_string(),
        po_token: Some("web.gvs+NEW".to_string()),
        ytdlp_program: new_ytdlp.to_string_lossy().to_string(),
        js_runtime_deno: Some(new_deno),
    };
    assert!(
        shared_cache
            .get_at(&expected_switch_key, std::time::Instant::now())
            .is_some(),
        "switch_video の還流は実適用 ytdlp + 同期済み po_token / deno キーへ登録されること"
    );
    assert!(
        shared_cache
            .get_at(&wrong_ytdlp_switch_key, std::time::Instant::now())
            .is_none(),
        "IPC 更新不可の未適用 ytdlp_program で誤登録されないこと"
    );
    assert_eq!(
        player.prefetch.resolve_ytdlp_path_sync().flatten(),
        Some(new_ytdlp.to_string_lossy().to_string()),
        "respawn 用の resolve_ytdlp_path_sync は新 DB 値を返すこと"
    );

    player.abort_pump().await;
    srv.abort();
}
