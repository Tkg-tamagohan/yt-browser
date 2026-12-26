use super::is_live_continuation_ended;
use crate::innertube::next_continuation;

/// DB-CP-09: `next_continuation` と連携したライブ継続の終了判定（FR-93、仕様決定 DV）。
/// `Live` 継続のみ続行（false）とし、継続欠落および `Replay` への遷移は終了（true）とする。
#[test]
fn live_continuation_ended_classification() {
    let live_json = serde_json::json!({
        "continuations": [{
            "timedContinuationData": {
                "continuation": "live-tok",
                "timeoutMs": 5000
            }
        }]
    });
    let live_next = next_continuation(&live_json).map(|(_, _, k)| k);
    assert!(!is_live_continuation_ended(live_next));

    let empty_json = serde_json::json!({ "continuations": [] });
    let none_next = next_continuation(&empty_json).map(|(_, _, k)| k);
    assert!(is_live_continuation_ended(none_next));

    let missing_json = serde_json::json!({});
    let missing_next = next_continuation(&missing_json).map(|(_, _, k)| k);
    assert!(is_live_continuation_ended(missing_next));

    let replay_json = serde_json::json!({
        "continuations": [{
            "liveChatReplayContinuationData": {
                "continuation": "replay-tok"
            }
        }]
    });
    let replay_next = next_continuation(&replay_json).map(|(_, _, k)| k);
    assert!(is_live_continuation_ended(replay_next));
}

/// B-4 回帰テスト: 旧セッションの `SessionDropGuard` が後から Drop されても、
/// 既に新世代で張り直された `sessions` エントリを誤って削除しないことを検証する。
#[tokio::test]
async fn session_drop_guard_only_removes_matching_generation() {
    use crate::db::Db;
    use crate::ports::{EventSink, NoopEventSink, NoopMonitorProvider, NoopPopupWindow};

    let db = Db::connect_in_memory().unwrap();
    let clients = crate::util::http::HttpClients::new().unwrap();
    let tube = std::sync::Arc::new(crate::innertube::InnerTube::with_client(
        clients.standard.clone(),
    ));
    let events: std::sync::Arc<dyn EventSink> = std::sync::Arc::new(NoopEventSink);
    let players = std::sync::Arc::new(crate::mpv::PlayerManager::new(
        events.clone(),
        std::sync::Arc::new(NoopMonitorProvider),
        db.clone(),
        std::path::PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        None,
        clients.standard,
        std::sync::Arc::new(|_, _, _, _| {}),
        std::sync::Arc::new(|_| {}),
    ));
    let ng = std::sync::Arc::new(crate::filter::NgMatcher::new(db.clone(), events.clone()));
    let poller = std::sync::Arc::new(super::ChatPoller::new(
        events,
        db,
        players,
        std::sync::Arc::new(NoopPopupWindow),
        tube,
        ng,
    ));

    // 世代 1 と世代 2 を模したダミータスクを登録
    let h1 = tokio::spawn(std::future::pending::<()>());
    let h2 = tokio::spawn(std::future::pending::<()>());
    {
        let mut st = super::lock(&poller.state);
        st.sessions.insert(
            "vid_b4".to_string(),
            super::SessionEntry { gen: 2, handle: h2 },
        );
    }

    // 世代 1 の Drop ガードが落ちても世代 2 は残る
    drop(super::SessionDropGuard {
        poller: std::sync::Arc::clone(&poller),
        video_id: "vid_b4".to_string(),
        gen: 1,
    });
    assert!(super::lock(&poller.state).sessions.contains_key("vid_b4"));

    // 世代 2 の Drop ガードが落ちると削除される
    drop(super::SessionDropGuard {
        poller: std::sync::Arc::clone(&poller),
        video_id: "vid_b4".to_string(),
        gen: 2,
    });
    assert!(!super::lock(&poller.state).sessions.contains_key("vid_b4"));
    h1.abort();
}

#[test]
fn append_replay_events_sorts_only_when_out_of_order() {
    use crate::model::{ChatEvent, ChatKind};
    let mk = |id: &str, offset_ms: i64| ChatEvent {
        video_id: "v".to_string(),
        item_id: id.to_string(),
        kind: ChatKind::Text,
        author_name: None,
        author_channel_id: None,
        message: id.to_string(),
        amount_display: None,
        posted_at_usec: 0,
        video_offset_ms: Some(offset_ms),
        ng: false,
        hl: false,
    };

    let mut items = std::collections::VecDeque::new();
    let mut dropped_upto = None;
    super::append_replay_events(
        &mut items,
        0,
        &mut dropped_upto,
        vec![mk("a", 1000), mk("b", 2000)],
        500,
    );
    assert_eq!(
        items
            .iter()
            .map(|(o, e)| (*o, e.item_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(500, "a"), (1500, "b")]
    );

    // 順序逆転あり（既存末尾 1500 より前の 1000 を含む）
    super::append_replay_events(
        &mut items,
        0,
        &mut dropped_upto,
        vec![mk("d", 3000), mk("c", 1500)],
        500,
    );
    assert_eq!(
        items
            .iter()
            .map(|(o, e)| (*o, e.item_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(500, "a"), (1000, "c"), (1500, "b"), (2500, "d")]
    );
    assert_eq!(dropped_upto, None);
}

/// CD-02: 既送出区間 `items[0..fixed_len]` を不変に保ち、境界前の遅着は破棄して
/// `dropped_upto` を `max` 更新、境界後（および同値境界）の逆転は未送出区間のみ整列する。
#[test]
fn cd02_append_replay_events_preserves_emitted_prefix_and_tracks_dropped() {
    use crate::model::{ChatEvent, ChatKind};
    let mk = |id: &str, offset_ms: i64| ChatEvent {
        video_id: "v".to_string(),
        item_id: id.to_string(),
        kind: ChatKind::Text,
        author_name: None,
        author_channel_id: None,
        message: id.to_string(),
        amount_display: None,
        posted_at_usec: 0,
        video_offset_ms: Some(offset_ms),
        ng: false,
        hl: false,
    };

    let mut items = std::collections::VecDeque::from([
        (500, mk("a", 500)),
        (1000, mk("b", 1000)),
        (2000, mk("c", 2000)),
    ]);
    let mut dropped_upto = Some(300);

    super::append_replay_events(
        &mut items,
        2,
        &mut dropped_upto,
        vec![
            mk("too_old", 200),
            mk("late", 800),
            mk("at_boundary", 1000),
            mk("after_boundary", 1500),
        ],
        0,
    );
    assert_eq!(
        items
            .iter()
            .map(|(o, e)| (*o, e.item_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (500, "a"),
            (1000, "b"),
            (1000, "at_boundary"),
            (1500, "after_boundary"),
            (2000, "c"),
        ]
    );
    assert_eq!(dropped_upto, Some(800));

    // より古い遅着が来ても `dropped_upto` は後退しない
    super::append_replay_events(&mut items, 2, &mut dropped_upto, vec![mk("older", 600)], 0);
    assert_eq!(dropped_upto, Some(800));
}

/// CD-02: 極端なオフセット補正・プレミアずれ推定でオーバーフローせず飽和／`Unestimable` になる。
#[test]
fn cd02_append_replay_events_and_premiere_correction_no_overflow() {
    use crate::innertube::BroadcastWindow;
    use crate::model::{ChatEvent, ChatKind};
    let mk = |id: &str, offset_ms: i64| ChatEvent {
        video_id: "v".to_string(),
        item_id: id.to_string(),
        kind: ChatKind::Text,
        author_name: None,
        author_channel_id: None,
        message: id.to_string(),
        amount_display: None,
        posted_at_usec: 0,
        video_offset_ms: Some(offset_ms),
        ng: false,
        hl: false,
    };

    let mut items = std::collections::VecDeque::new();
    let mut dropped_upto = None;
    super::append_replay_events(
        &mut items,
        0,
        &mut dropped_upto,
        vec![mk("min", i64::MIN)],
        1000,
    );
    super::append_replay_events(
        &mut items,
        0,
        &mut dropped_upto,
        vec![mk("max", i64::MAX)],
        -1000,
    );
    assert_eq!(items[0].0, i64::MIN);
    assert_eq!(items[1].0, i64::MAX);

    assert!(matches!(
        super::premiere_correction_ms(&BroadcastWindow {
            start_ms: Some(0),
            end_ms: Some(1_000),
            length_secs: Some(i64::MAX),
            is_live_now: None,
        }),
        super::PremiereCorrection::Unestimable
    ));
    assert!(matches!(
        super::premiere_correction_ms(&BroadcastWindow {
            start_ms: Some(i64::MIN),
            end_ms: Some(1_000),
            length_secs: Some(10),
            is_live_now: None,
        }),
        super::PremiereCorrection::Unestimable
    ));
    assert!(matches!(
        super::premiere_correction_ms(&BroadcastWindow {
            start_ms: Some(0),
            end_ms: Some(i64::MIN),
            length_secs: Some(10_000),
            is_live_now: None,
        }),
        super::PremiereCorrection::Unestimable
    ));
    assert!(matches!(
        super::premiere_correction_ms(&BroadcastWindow {
            start_ms: Some(1_000_000),
            end_ms: Some(1_120_000),
            length_secs: Some(60),
            is_live_now: None,
        }),
        super::PremiereCorrection::Apply(60_000)
    ));
}

/// CORE-OPT-12: `VecDeque` がリング折り返し（2 スライス分割）状態でも
/// `replay_partition_point` が全境界で `Vec::partition_point` と一致することを検証する。
#[test]
fn replay_partition_point_matches_across_wrapped_deque_slices() {
    use crate::model::{ChatEvent, ChatKind};
    use std::collections::VecDeque;

    let mk = |id: &str, offset_ms: i64| ChatEvent {
        video_id: "v".to_string(),
        item_id: id.to_string(),
        kind: ChatKind::Text,
        author_name: None,
        author_channel_id: None,
        message: id.to_string(),
        amount_display: None,
        posted_at_usec: 0,
        video_offset_ms: Some(offset_ms),
        ng: false,
        hl: false,
    };

    let mut items: VecDeque<(i64, ChatEvent)> = VecDeque::with_capacity(8);
    for i in 0..6 {
        items.push_back((i * 100, mk(&format!("pre{i}"), i * 100)));
    }
    // 先頭 4 件を落として末尾に 4 件足し、内部バッファを 2 スライスへ折り返させる
    items.drain(..4);
    for i in 6..10 {
        items.push_back((i * 100, mk(&format!("post{i}"), i * 100)));
    }
    let (front, back) = items.as_slices();
    assert!(!front.is_empty() && !back.is_empty());

    let offsets: Vec<i64> = items.iter().map(|(o, _)| *o).collect();
    for probe in [0, 399, 400, 450, 500, 600, 750, 900, 1200] {
        let expected = offsets.partition_point(|o| *o <= probe);
        assert_eq!(super::replay_partition_point(&items, probe), expected);
    }
}

struct CaptureEventSink {
    chat_ids: std::sync::Mutex<Vec<String>>,
    reset_count: std::sync::Mutex<usize>,
    warn_messages: std::sync::Mutex<Vec<String>>,
}

impl CaptureEventSink {
    fn new() -> Self {
        Self {
            chat_ids: std::sync::Mutex::new(Vec::new()),
            reset_count: std::sync::Mutex::new(0),
            warn_messages: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn ids(&self) -> Vec<String> {
        super::lock(&self.chat_ids).clone()
    }

    fn reset_count(&self) -> usize {
        *super::lock(&self.reset_count)
    }

    fn warn_messages(&self) -> Vec<String> {
        super::lock(&self.warn_messages).clone()
    }
}

impl crate::ports::EventSink for CaptureEventSink {
    fn emit(&self, event: std::sync::Arc<crate::ports::AppEvent>) {
        match event.as_ref() {
            crate::ports::AppEvent::ChatMessage(items) => {
                let mut g = super::lock(&self.chat_ids);
                for item in items {
                    g.push(item.item_id.clone());
                }
            }
            crate::ports::AppEvent::ChatReset(_) => {
                *super::lock(&self.reset_count) += 1;
            }
            crate::ports::AppEvent::ChatStatus(st) if st.level == "warn" => {
                super::lock(&self.warn_messages).push(st.message.clone());
            }
            _ => {}
        }
    }
}

fn replay_response_json_with_cont(msgs: &[(&str, i64)], cont: Option<&str>) -> serde_json::Value {
    let actions: Vec<serde_json::Value> = msgs
        .iter()
        .map(|(id, offset_ms)| {
            serde_json::json!({
                "replayChatItemAction": {
                    "videoOffsetTimeMsec": offset_ms.to_string(),
                    "actions": [{
                        "addChatItemAction": {
                            "item": {
                                "liveChatTextMessageRenderer": {
                                    "id": id,
                                    "timestampUsec": "1700000000000000",
                                    "authorName": { "simpleText": "tester" },
                                    "authorExternalChannelId": "UCtest",
                                    "message": { "simpleText": id }
                                }
                            }
                        }
                    }]
                }
            })
        })
        .collect();
    let mut lcc = serde_json::json!({
        "actions": actions
    });
    if let Some(tok) = cont {
        lcc["continuations"] = serde_json::json!([{
            "liveChatReplayContinuationData": {
                "continuation": tok
            }
        }]);
    }
    serde_json::json!({
        "continuationContents": {
            "liveChatContinuation": lcc
        }
    })
}

fn replay_response_json(msgs: &[(&str, i64)]) -> serde_json::Value {
    replay_response_json_with_cont(msgs, None)
}

fn build_replay_test_harness() -> (
    std::sync::Arc<super::ChatPoller>,
    std::sync::Arc<crate::mpv::PlayerManager>,
    std::sync::Arc<CaptureEventSink>,
) {
    use crate::db::Db;
    use crate::ports::{EventSink, NoopMonitorProvider, NoopPopupWindow};

    let db = Db::connect_in_memory().unwrap();
    let clients = crate::util::http::HttpClients::new().unwrap();
    let tube = std::sync::Arc::new(crate::innertube::InnerTube::with_client(
        clients.standard.clone(),
    ));
    let capture = std::sync::Arc::new(CaptureEventSink::new());
    let events: std::sync::Arc<dyn EventSink> = capture.clone();
    let players = std::sync::Arc::new(crate::mpv::PlayerManager::new(
        events.clone(),
        std::sync::Arc::new(NoopMonitorProvider),
        db.clone(),
        std::path::PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        None,
        clients.standard,
        std::sync::Arc::new(|_, _, _, _| {}),
        std::sync::Arc::new(|_| {}),
    ));
    let ng = std::sync::Arc::new(crate::filter::NgMatcher::new(db.clone(), events.clone()));
    let poller = std::sync::Arc::new(super::ChatPoller::new(
        events,
        db,
        players.clone(),
        std::sync::Arc::new(NoopPopupWindow),
        tube,
        ng,
    ));
    (poller, players, capture)
}

async fn settle_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// CORE-OPT-12: 一時停止中は 60 秒経過しても起床ゼロであり、再開でハングせず即送出されること、
/// 再一時停止で再び起床ゼロへ戻ることを検証する。
#[tokio::test(start_paused = true)]
async fn replay_pause_has_zero_wakeups_and_resumes_immediately() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let (poller, players, capture) = build_replay_test_harness();
    let player =
        crate::mpv::player::MpvPlayer::new_for_replay_test(1, "vid_pause_01", 0.0, true).await;
    players.insert_test_player(player.clone());

    let wakeups = Arc::new(AtomicUsize::new(0));
    let poller_task = Arc::clone(&poller);
    let wakeups_task = Arc::clone(&wakeups);
    let handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_pause_01",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                Some(1),
                |_| async { Ok(replay_response_json(&[("m5", 5_000), ("m10", 10_000)])) },
                Some(wakeups_task),
            )
            .await;
    });

    settle_tasks().await;
    let baseline = wakeups.load(Ordering::Relaxed);
    assert_eq!(baseline, 1);
    assert!(capture.ids().is_empty());

    // 一時停止のまま仮想時刻を 60 秒進めても 1 回も起床しない（従来は 240 回起床）
    tokio::time::advance(Duration::from_secs(60)).await;
    settle_tasks().await;
    assert_eq!(wakeups.load(Ordering::Relaxed), baseline);

    // 再生再開（位置 6 秒）でハングせず即座に起床し、5 秒のメッセージが送出される
    player.set_test_playback_state("vid_pause_01", 6.0, false);
    settle_tasks().await;
    assert_eq!(capture.ids(), vec!["m5".to_string()]);

    // 再び一時停止すると、仮想時刻 60 秒経過しても起床ゼロへ戻る
    player.set_test_playback_state("vid_pause_01", 6.0, true);
    tokio::time::advance(Duration::from_millis(300)).await;
    settle_tasks().await;
    let repaused = wakeups.load(Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(60)).await;
    settle_tasks().await;
    assert_eq!(wakeups.load(Ordering::Relaxed), repaused);

    handle.abort();
    players.remove_test_player(1);
}

/// CORE-OPT-12: 一時停止中のプレイヤーが終了または手動閉鎖されたとき、
/// ハングせずに同一動画を再生中の別窓へフォールバックして送出継続できることを検証する。
#[tokio::test(start_paused = true)]
async fn replay_paused_fallback_on_player_end_and_window_close() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let (poller, players, capture) = build_replay_test_harness();
    let p1 = crate::mpv::player::MpvPlayer::new_for_replay_test(1, "vid_fb_01", 1.0, true).await;
    let p2 = crate::mpv::player::MpvPlayer::new_for_replay_test(2, "vid_fb_01", 12.0, false).await;
    players.insert_test_player(p1.clone());
    players.insert_test_player(p2.clone());

    let wakeups = Arc::new(AtomicUsize::new(0));
    let poller_task = Arc::clone(&poller);
    let wakeups_task = Arc::clone(&wakeups);
    let handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_fb_01",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                Some(1),
                |_| async { Ok(replay_response_json(&[("m5", 5_000), ("m10", 10_000)])) },
                Some(wakeups_task),
            )
            .await;
    });

    settle_tasks().await;
    let baseline = wakeups.load(Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(30)).await;
    settle_tasks().await;
    assert_eq!(wakeups.load(Ordering::Relaxed), baseline);
    assert!(capture.ids().is_empty());

    // 1 台目が終了＋除去されると即座に起床し、2 台目（位置 12 秒）へフォールバックして全件送出
    p1.end_with("process_exit");
    players.remove_test_player(1);
    settle_tasks().await;
    assert_eq!(capture.ids(), vec!["m5".to_string(), "m10".to_string()]);

    // 2 台目も一時停止して別窓手動閉鎖（ended_tx 未発火）の経路も確認
    let p3 = crate::mpv::player::MpvPlayer::new_for_replay_test(3, "vid_fb_01", 20.0, true).await;
    players.insert_test_player(p3.clone());
    p2.set_test_playback_state("vid_fb_01", 12.0, true);
    tokio::time::advance(Duration::from_millis(300)).await;
    settle_tasks().await;
    let before_close = wakeups.load(Ordering::Relaxed);
    // p2 を ended_tx なしで除去 → players_changed で即起床して p3 へ切り替わり、再び起床ゼロ
    players.remove_test_player(2);
    settle_tasks().await;
    let after_close = wakeups.load(Ordering::Relaxed);
    assert!(after_close > before_close);
    tokio::time::advance(Duration::from_secs(30)).await;
    settle_tasks().await;
    assert_eq!(wakeups.load(Ordering::Relaxed), after_close);

    handle.abort();
    players.remove_test_player(3);
}

/// CORE-OPT-12: 対象プレイヤー 0 台（`None`）のケースで 250ms 空転（起床ゼロ）せず、
/// プレイヤー新規起動で即座に再評価・送出されることを検証する。
#[tokio::test(start_paused = true)]
async fn replay_no_player_waits_with_zero_wakeups_and_wakes_on_new_player() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let (poller, players, capture) = build_replay_test_harness();
    let wakeups = Arc::new(AtomicUsize::new(0));
    let poller_task = Arc::clone(&poller);
    let wakeups_task = Arc::clone(&wakeups);
    let handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_none_01",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                None,
                |_| async { Ok(replay_response_json(&[("m5", 5_000), ("m10", 10_000)])) },
                Some(wakeups_task),
            )
            .await;
    });

    settle_tasks().await;
    let baseline = wakeups.load(Ordering::Relaxed);
    assert_eq!(baseline, 1);
    assert!(capture.ids().is_empty());

    // 対象プレイヤー 0 台のまま 60 秒進めても起床ゼロ
    tokio::time::advance(Duration::from_secs(60)).await;
    settle_tasks().await;
    assert_eq!(wakeups.load(Ordering::Relaxed), baseline);

    // 新規プレイヤーが起動すると即座に起床し、位置 12 秒までのメッセージを送出する
    let p =
        crate::mpv::player::MpvPlayer::new_for_replay_test(10, "vid_none_01", 12.0, false).await;
    players.insert_test_player(p);
    settle_tasks().await;
    assert!(wakeups.load(Ordering::Relaxed) > baseline);
    assert_eq!(capture.ids(), vec!["m5".to_string(), "m10".to_string()]);

    handle.abort();
    players.remove_test_player(10);
}

/// CORE-OPT-12 回帰: 一時停止中に `spawn_emitter` 相当と `run_replay_with` の 2 待機者が
/// 同一 `state_dirty` に同時待機している状態で、単一の `set_test_playback_state` 通知により
/// 起床奪い合い（Lost-Wakeup）なく双方とも即座に起床することを検証する。
#[tokio::test(start_paused = true)]
async fn replay_pause_wakes_both_emitter_and_replay_waiters_simultaneously() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (poller, players, capture) = build_replay_test_harness();
    let player =
        crate::mpv::player::MpvPlayer::new_for_replay_test(20, "vid_multi_wait", 0.0, true).await;
    players.insert_test_player(player.clone());

    // 先に emitter 相当の待機者（`pin! + enable()`）を登録する
    let emitter_dirty = player.state_dirty();
    let emitter_woke = Arc::new(AtomicUsize::new(0));
    let emitter_woke_task = Arc::clone(&emitter_woke);
    let emitter_handle = tokio::spawn(async move {
        loop {
            let notified = emitter_dirty.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            notified.await;
            emitter_woke_task.fetch_add(1, Ordering::AcqRel);
        }
    });
    settle_tasks().await;

    let replay_wakeups = Arc::new(AtomicUsize::new(0));
    let poller_task = Arc::clone(&poller);
    let replay_wakeups_task = Arc::clone(&replay_wakeups);
    let replay_handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_multi_wait",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                Some(20),
                |_| async { Ok(replay_response_json(&[("m5", 5_000), ("m10", 10_000)])) },
                Some(replay_wakeups_task),
            )
            .await;
    });
    settle_tasks().await;

    let base_replay = replay_wakeups.load(Ordering::Acquire);
    assert_eq!(base_replay, 1);
    assert_eq!(emitter_woke.load(Ordering::Acquire), 0);

    // 1) 一時停止中のシーク（単一 notify）で emitter・replay 双方とも起床する
    player.set_test_playback_state("vid_multi_wait", 6.0, true);
    settle_tasks().await;
    assert_eq!(emitter_woke.load(Ordering::Acquire), 1);
    assert!(replay_wakeups.load(Ordering::Acquire) > base_replay);
    assert_eq!(capture.ids(), vec!["m5".to_string()]);

    // 2) 再生再開（単一 notify）でも emitter・replay 双方とも再び起床する
    let after_seek_replay = replay_wakeups.load(Ordering::Acquire);
    player.set_test_playback_state("vid_multi_wait", 11.0, false);
    settle_tasks().await;
    assert_eq!(emitter_woke.load(Ordering::Acquire), 2);
    assert!(replay_wakeups.load(Ordering::Acquire) > after_seek_replay);
    assert_eq!(capture.ids(), vec!["m5".to_string(), "m10".to_string()]);

    emitter_handle.abort();
    replay_handle.abort();
    players.remove_test_player(20);
}

/// RPLRWD-01: 巻き戻しを処理する周回の先読みでシーク先〜旧送出位置の間の発言が遅着しても、
/// 先読み前のカーソル巻き戻しによって破棄されず、`ChatReset` が 1 回だけ発行されて
/// 再生時刻到達時に新世代 ID で送出されることを検証する。
#[tokio::test(start_paused = true)]
async fn replay_rewind_keeps_late_message_between_seek_and_old_pos() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let (poller, players, capture) = build_replay_test_harness();
    let player =
        crate::mpv::player::MpvPlayer::new_for_replay_test(30, "vid_rewind_01", 100.0, true).await;
    players.insert_test_player(player.clone());

    let fetch_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fetch_calls_task = Arc::clone(&fetch_calls);
    let poller_task = Arc::clone(&poller);
    let handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_rewind_01",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                Some(30),
                move |tok| {
                    let calls = Arc::clone(&fetch_calls_task);
                    async move {
                        super::lock(&calls).push(tok.clone());
                        if tok == "c0" {
                            // REPLAY_BUF_MAX (2000) 件で先読みを一時停止し、
                            // 末尾を 100s + LOOKAHEAD(120s) 未満に留めて継続 c1 を残す
                            let mut msgs: Vec<(String, i64)> =
                                Vec::with_capacity(super::REPLAY_BUF_MAX);
                            msgs.push(("m90".to_string(), 90_000));
                            msgs.push(("m100".to_string(), 100_000));
                            for i in 0..(super::REPLAY_BUF_MAX - 2) {
                                msgs.push((format!("f{i}"), 101_000 + i as i64));
                            }
                            let refs: Vec<(&str, i64)> =
                                msgs.iter().map(|(id, off)| (id.as_str(), *off)).collect();
                            Ok(replay_response_json_with_cont(&refs, Some("c1")))
                        } else {
                            // シーク先 (90s) と旧送出位置 (100s) の間に遅着する発言
                            Ok(replay_response_json_with_cont(
                                &[("late99", 99_000), ("after220", 220_000)],
                                None,
                            ))
                        }
                    }
                },
                None,
            )
            .await;
    });

    settle_tasks().await;
    assert_eq!(*super::lock(&fetch_calls), vec!["c0".to_string()]);
    assert_eq!(capture.ids(), vec!["m90".to_string(), "m100".to_string()]);
    assert_eq!(capture.reset_count(), 0);

    // 90 秒へ巻き戻し、仮想クロックで次周回を実行（この周回で c1 を先読みする）
    player.set_test_playback_state("vid_rewind_01", 90.0, true);
    tokio::time::advance(Duration::from_millis(super::REPLAY_TICK_MS)).await;
    settle_tasks().await;
    assert_eq!(
        *super::lock(&fetch_calls),
        vec!["c0".to_string(), "c1".to_string()]
    );
    assert_eq!(capture.reset_count(), 1);
    assert!(
        !capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("巻き戻し可能な範囲")),
        "unexpected rewind-limit warn: {:?}",
        capture.warn_messages()
    );
    assert_eq!(capture.ids(), vec!["m90".to_string(), "m100".to_string()]);

    // 99.5 秒まで進めると遅着した 99 秒の発言が新世代で送出され、100 秒の発言はまだ出ない
    player.set_test_playback_state("vid_rewind_01", 99.5, true);
    settle_tasks().await;
    assert_eq!(
        capture.ids(),
        vec![
            "m90".to_string(),
            "m100".to_string(),
            "late99#g1".to_string()
        ]
    );
    assert_eq!(capture.reset_count(), 1);

    // 100.5 秒まで進めると既存の 100 秒の発言も新世代で送出される
    player.set_test_playback_state("vid_rewind_01", 100.5, true);
    settle_tasks().await;
    assert_eq!(
        capture.ids(),
        vec![
            "m90".to_string(),
            "m100".to_string(),
            "late99#g1".to_string(),
            "m100#g1".to_string()
        ]
    );
    assert_eq!(capture.reset_count(), 1);

    handle.abort();
    players.remove_test_player(30);
}

/// RPLRWD-02: 巻き戻し前の未送出が `REPLAY_BUF_MAX - 1` 件、巻き戻し後の再表示待ち込みで
/// ちょうど `REPLAY_BUF_MAX` 件になる状態から巻き戻しても継続ページが取得され、
/// シーク先〜旧送出位置の間の遅着発言が破棄されず再生順に送出されることを検証する。
#[tokio::test(start_paused = true)]
async fn replay_rewind_fetches_continuation_when_reemit_hits_buf_max() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let (poller, players, capture) = build_replay_test_harness();
    let player =
        crate::mpv::player::MpvPlayer::new_for_replay_test(31, "vid_rewind_02", 100.0, true).await;
    players.insert_test_player(player.clone());

    let fetch_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fetch_calls_task = Arc::clone(&fetch_calls);
    let poller_task = Arc::clone(&poller);
    let handle = tokio::spawn(async move {
        poller_task
            .run_replay_with(
                "vid_rewind_02",
                Some("c0".to_string()),
                crate::innertube::BroadcastWindow::default(),
                Some(31),
                move |tok| {
                    let calls = Arc::clone(&fetch_calls_task);
                    async move {
                        super::lock(&calls).push(tok.clone());
                        if tok == "c0" {
                            // 100.0s で m99_95 のみ送出（emit_idx=1）され、
                            // 未送出は REPLAY_BUF_MAX - 1 = 1999 件、
                            // 90.0s への巻き戻し後の再表示待ちはちょうど 2000 件になる。
                            let mut msgs: Vec<(String, i64)> =
                                Vec::with_capacity(super::REPLAY_BUF_MAX);
                            msgs.push(("m99_95".to_string(), 99_950));
                            msgs.push(("m100_05".to_string(), 100_050));
                            for i in 0..(super::REPLAY_BUF_MAX - 2) {
                                msgs.push((format!("f{i}"), 101_000 + i as i64));
                            }
                            let refs: Vec<(&str, i64)> =
                                msgs.iter().map(|(id, off)| (id.as_str(), *off)).collect();
                            Ok(replay_response_json_with_cont(&refs, Some("c1")))
                        } else {
                            // 巻き戻し先 (90s) 〜 旧後続発言 (100.05s) の間に遅着する発言
                            Ok(replay_response_json_with_cont(
                                &[("late99_98", 99_980), ("after220", 220_000)],
                                None,
                            ))
                        }
                    }
                },
                None,
            )
            .await;
    });

    settle_tasks().await;
    assert_eq!(*super::lock(&fetch_calls), vec!["c0".to_string()]);
    assert_eq!(capture.ids(), vec!["m99_95".to_string()]);
    assert_eq!(capture.reset_count(), 0);

    // 90.0s へ巻き戻す周回で c1 が先読みされること（再表示待ち 2000 件でも停止しない）
    player.set_test_playback_state("vid_rewind_02", 90.0, true);
    tokio::time::advance(Duration::from_millis(super::REPLAY_TICK_MS)).await;
    settle_tasks().await;
    assert_eq!(
        *super::lock(&fetch_calls),
        vec!["c0".to_string(), "c1".to_string()]
    );
    assert_eq!(capture.reset_count(), 1);
    assert!(
        !capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("巻き戻し可能な範囲")),
        "unexpected rewind-limit warn: {:?}",
        capture.warn_messages()
    );
    assert_eq!(capture.ids(), vec!["m99_95".to_string()]);

    // 100.15s までまとめて進んでも、先読み済みの late99_98 が破棄されず順序通り送出される
    player.set_test_playback_state("vid_rewind_02", 100.15, true);
    settle_tasks().await;
    assert_eq!(
        capture.ids(),
        vec![
            "m99_95".to_string(),
            "m99_95#g1".to_string(),
            "late99_98#g1".to_string(),
            "m100_05#g1".to_string()
        ]
    );
    assert_eq!(capture.reset_count(), 1);

    handle.abort();
    players.remove_test_player(31);
}

struct FullCaptureEventSink {
    events: std::sync::Mutex<Vec<crate::model::ChatEvent>>,
    statuses: std::sync::Mutex<Vec<crate::model::ChatStatus>>,
    notify: tokio::sync::Notify,
}

impl FullCaptureEventSink {
    fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(Vec::new()),
            statuses: std::sync::Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn events(&self) -> Vec<crate::model::ChatEvent> {
        super::lock(&self.events).clone()
    }

    fn statuses(&self) -> Vec<crate::model::ChatStatus> {
        super::lock(&self.statuses).clone()
    }
}

impl crate::ports::EventSink for FullCaptureEventSink {
    fn emit(&self, event: std::sync::Arc<crate::ports::AppEvent>) {
        match event.as_ref() {
            crate::ports::AppEvent::ChatMessage(items) => {
                super::lock(&self.events).extend(items.iter().cloned());
                self.notify.notify_waiters();
            }
            crate::ports::AppEvent::ChatStatus(st) => {
                super::lock(&self.statuses).push(st.clone());
                self.notify.notify_waiters();
            }
            _ => {}
        }
    }
}

struct RecordingPopupWindow {
    closed: std::sync::Mutex<Vec<String>>,
}

impl RecordingPopupWindow {
    fn new() -> Self {
        Self {
            closed: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn closed_ids(&self) -> Vec<String> {
        super::lock(&self.closed).clone()
    }
}

impl crate::ports::PopupWindowPort for RecordingPopupWindow {
    fn close_popup(&self, video_id: &str) {
        super::lock(&self.closed).push(video_id.to_string());
    }
}

fn build_twitch_test_harness() -> (
    std::sync::Arc<super::ChatPoller>,
    crate::db::Db,
    std::sync::Arc<crate::filter::NgMatcher>,
    std::sync::Arc<FullCaptureEventSink>,
    std::sync::Arc<RecordingPopupWindow>,
) {
    use crate::db::Db;
    use crate::ports::{EventSink, NoopMonitorProvider};

    let db = Db::connect_in_memory().unwrap();
    let clients = crate::util::http::HttpClients::new().unwrap();
    let tube = std::sync::Arc::new(crate::innertube::InnerTube::with_client(
        clients.standard.clone(),
    ));
    let capture = std::sync::Arc::new(FullCaptureEventSink::new());
    let popup_window = std::sync::Arc::new(RecordingPopupWindow::new());
    let events: std::sync::Arc<dyn EventSink> = capture.clone();
    let players = std::sync::Arc::new(crate::mpv::PlayerManager::new(
        events.clone(),
        std::sync::Arc::new(NoopMonitorProvider),
        db.clone(),
        std::path::PathBuf::from("."),
        crate::yt::YtDlpResolver::new(None),
        None,
        None,
        clients.standard,
        std::sync::Arc::new(|_, _, _, _| {}),
        std::sync::Arc::new(|_| {}),
    ));
    let ng = std::sync::Arc::new(crate::filter::NgMatcher::new(db.clone(), events.clone()));
    let poller = std::sync::Arc::new(super::ChatPoller::new(
        events,
        db.clone(),
        players,
        popup_window.clone(),
        tube,
        ng.clone(),
    ));
    (poller, db, ng, capture, popup_window)
}

/// TWCHAT-01: `ChatPoller::run_twitch_with_endpoint` が通常発言・Bits・Sub・CLEARMSG・重複除去・NG/HL（`chat_text`/`chat_author`/`tw:u:`）・接続中動的 NG 更新を統合処理する。
#[tokio::test]
async fn twchat_01_poller_twitch_filters_highlights_dedups_and_deletes() {
    use crate::model::ChatKind;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (poller, db, ng, capture, _popup) = build_twitch_test_harness();
    for (target, kind, pattern) in [
        ("chat_text", "literal", "spam"),
        ("chat_author", "literal", "tw:u:555"),
        ("chat_text", "highlight", "VIP"),
        ("chat_author", "highlight", "Hero"),
    ] {
        db.filter_add(target, kind, pattern).expect("filter_add");
    }
    ng.refresh().expect("ng refresh");

    let (batch2_tx, batch2_rx) = tokio::sync::oneshot::channel::<()>();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let url = format!("ws://127.0.0.1:{}", addr.port());

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream)
            .await
            .expect("ws accept");
        for _ in 0..4 {
            let _ = ws.next().await;
        }
        let payload = [
            "@display-name=Alice;id=m1;tmi-sent-ts=1700000010000;user-id=1 :alice!a@tmi.twitch.tv PRIVMSG #shroud :hello world",
            "@display-name=Alice;id=m1;tmi-sent-ts=1700000010000;user-id=1 :alice!a@tmi.twitch.tv PRIVMSG #shroud :hello world duplicate",
            "@bits=100;display-name=Hero;id=m2;tmi-sent-ts=1700000010001;user-id=2 :hero!h@tmi.twitch.tv PRIVMSG #shroud :gg",
            "@display-name=Subber;id=m3;msg-id=resub;tmi-sent-ts=1700000010002;user-id=3 :tmi.twitch.tv USERNOTICE #shroud :3 months!",
            "@display-name=BadGuy;id=m4;tmi-sent-ts=1700000010003;user-id=555 :bad!b@tmi.twitch.tv PRIVMSG #shroud :VIP message",
            "@display-name=Bot;id=m5;tmi-sent-ts=1700000010004;user-id=4 :bot!b@tmi.twitch.tv PRIVMSG #shroud :free spam link",
            "@target-msg-id=m1;tmi-sent-ts=1700000010005 :tmi.twitch.tv CLEARMSG #shroud :hello world",
        ]
        .join("\r\n");
        ws.send(Message::Text(format!("{payload}\r\n").into()))
            .await
            .expect("send batch 1");

        // 接続維持のまま NG/HL ルール更新後の第 2 バッチを送る
        if batch2_rx.await.is_ok() {
            let payload2 = [
                "@display-name=DynBan;id=m6;tmi-sent-ts=1700000010006;user-id=6 :d!d@tmi.twitch.tv PRIVMSG #shroud :dynamicban word",
                "@display-name=DynHl;id=m7;tmi-sent-ts=1700000010007;user-id=777 :h!h@tmi.twitch.tv PRIVMSG #shroud :normal text",
            ]
            .join("\r\n");
            ws.send(Message::Text(format!("{payload2}\r\n").into()))
                .await
                .expect("send batch 2");
        }
        let _ = ws.next().await;
    });

    let timing = crate::twitch::irc::IrcTiming::for_test(
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(10),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(200),
    );
    let poller_task = std::sync::Arc::clone(&poller);
    let task = tokio::spawn(async move {
        poller_task
            .run_twitch_with_endpoint(&url, "tw:live:shroud", "shroud", timing)
            .await;
    });

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while capture.events().len() < 6 {
            capture.notify.notified().await;
        }
    })
    .await
    .expect("received 6 unique twitch events");

    db.filter_add("chat_text", "literal", "dynamicban")
        .expect("dynamic filter_add ng");
    db.filter_add("chat_author", "highlight", "tw:u:777")
        .expect("dynamic filter_add hl");
    ng.refresh().expect("dynamic ng refresh");
    batch2_tx.send(()).expect("trigger batch 2");

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while capture.events().len() < 8 {
            capture.notify.notified().await;
        }
    })
    .await
    .expect("received dynamic batch events");
    task.abort();
    let _ = task.await;

    let evs = capture.events();
    assert_eq!(evs.len(), 8);
    // m1: 通常発言
    assert_eq!(evs[0].item_id, "m1");
    assert_eq!(evs[0].kind, ChatKind::Text);
    assert!(!evs[0].ng && !evs[0].hl);
    // m2: Bits + 投稿者ハイライト（Hero）
    assert_eq!(evs[1].item_id, "m2");
    assert_eq!(evs[1].kind, ChatKind::Superchat);
    assert_eq!(evs[1].amount_display.as_deref(), Some("100 Bits"));
    assert!(!evs[1].ng && evs[1].hl);
    // m3: Membership
    assert_eq!(evs[2].item_id, "m3");
    assert_eq!(evs[2].kind, ChatKind::Membership);
    assert_eq!(evs[2].message, "3 months!");
    // m4: tw:u:555 で NG かつ本文 "VIP" で HL（双方独立に true、UI は ng 優先で非表示）
    assert_eq!(evs[3].item_id, "m4");
    assert_eq!(evs[3].author_channel_id.as_deref(), Some("tw:u:555"));
    assert!(evs[3].ng && evs[3].hl);
    // m5: chat_text で NG
    assert_eq!(evs[4].item_id, "m5");
    assert!(evs[4].ng && !evs[4].hl);
    // del:m1: CLEARMSG（NG/HL 対象外）
    assert_eq!(evs[5].item_id, "del:m1");
    assert_eq!(evs[5].kind, ChatKind::Deleted);
    assert_eq!(evs[5].message, "m1");
    assert!(!evs[5].ng && !evs[5].hl);
    // m6: 接続中動的追加した chat_text NG が反映される
    assert_eq!(evs[6].item_id, "m6");
    assert!(evs[6].ng && !evs[6].hl);
    // m7: 接続中動的追加した chat_author highlight (tw:u:777) が反映される
    assert_eq!(evs[7].item_id, "m7");
    assert_eq!(evs[7].author_channel_id.as_deref(), Some("tw:u:777"));
    assert!(!evs[7].ng && evs[7].hl);
}

/// TWCHAT-02: `ChatPoller::run` に Twitch VOD / クリップ / 不正 ID を渡した場合はエラー通知して即終了する。
#[tokio::test]
async fn twchat_02_poller_run_rejects_twitch_vod_and_clip() {
    let (poller, _db, _ng, capture, _popup) = build_twitch_test_harness();

    for unsupported in ["tw:vod:123456789", "tw:clip:FunSlug-1", "bad-id"] {
        poller.acquire(unsupported, &super::super::panel_consumer(Some(1)), Some(1));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !capture
                .statuses()
                .iter()
                .any(|s| s.video_id.as_deref() == Some(unsupported) && s.level == "error")
            {
                capture.notify.notified().await;
            }
        })
        .await
        .expect("error status emitted");
        poller.release(unsupported, &super::super::panel_consumer(Some(1)));
    }
    poller.stop_all();
}

/// TWCHAT-03: コロンを含む `tw:live:<login>` で `popup_label`・消費者キー・`ChatPoller` セッション管理が衝突しない。
#[tokio::test]
async fn twchat_03_colon_video_id_popup_label_and_consumer_keys() {
    use super::super::{panel_consumer, popup_label, POPUP_CONSUMER, POPUP_LABEL_PREFIX};

    assert_eq!(popup_label("tw:live:shroud"), "chat-popup-tw:live:shroud");
    assert!(popup_label("tw:live:shroud").starts_with(POPUP_LABEL_PREFIX));
    assert_ne!(
        popup_label("tw:live:shroud"),
        popup_label("tw:live:shroud2")
    );

    let (poller, _db, _ng, _capture, _popup) = build_twitch_test_harness();
    let v1 = "tw:live:shroud";
    let v2 = "tw:live:shroud2";
    poller.acquire(v1, &panel_consumer(Some(1)), Some(1));
    poller.acquire(v1, POPUP_CONSUMER, Some(1));
    poller.acquire(v2, &panel_consumer(Some(2)), Some(2));

    assert_eq!(poller.consumer_count(v1), 2);
    assert_eq!(poller.consumer_count(v2), 1);
    assert!(poller.has_consumer(v1, POPUP_CONSUMER));
    assert!(poller.has_consumer(v1, "panel:1"));

    // v1 の panel:1 解放後も popup と v2 は維持される
    poller.release(v1, &panel_consumer(Some(1)));
    assert_eq!(poller.consumer_count(v1), 1);
    assert!(poller.has_consumer(v1, POPUP_CONSUMER));
    assert_eq!(poller.consumer_count(v2), 1);

    // v1 の popup 解放で v1 のみ停止し、v2 は影響を受けない
    poller.release(v1, POPUP_CONSUMER);
    assert_eq!(poller.consumer_count(v1), 0);
    assert_eq!(poller.consumer_count(v2), 1);

    poller.stop_all();
    assert_eq!(poller.consumer_count(v2), 0);
}

/// TWCHAT-04: `tw:live:<login>` のプレイヤー終了時ポップアップ自動クローズ設定連携。
#[test]
fn twchat_04_twitch_live_popup_close_on_end() {
    let (_poller, db, _ng, _capture, popup_window) = build_twitch_test_harness();
    let vid = "tw:live:shroud";

    // 他プレイヤー視聴中は閉じない
    super::super::popup::handle_player_video_end(
        popup_window.as_ref(),
        &db,
        vid,
        true,
        false,
        true,
    );
    assert!(popup_window.closed_ids().is_empty());

    // 既定（on）でプレイヤー終了時は閉じる
    super::super::popup::handle_player_video_end(
        popup_window.as_ref(),
        &db,
        vid,
        true,
        false,
        false,
    );
    assert_eq!(popup_window.closed_ids(), vec![vid.to_string()]);

    // off 設定時は閉じない
    db.setting_set(super::super::SETTING_CHAT_POPUP_CLOSE_ON_END, "off")
        .expect("setting_set");
    super::super::popup::handle_player_video_end(
        popup_window.as_ref(),
        &db,
        vid,
        true,
        false,
        false,
    );
    assert_eq!(popup_window.closed_ids().len(), 1);
}
