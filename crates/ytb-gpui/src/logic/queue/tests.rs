use std::collections::VecDeque;

use ytb_core::model::{PlayerEnded, VideoRef};
use ytb_core::ports::MediaTransportAction;

use super::*;

fn e(uid: i64, video_id: &str) -> QueueEntry {
    QueueEntry {
        uid,
        video_id: video_id.to_string(),
    }
}

fn es(ids: &[&str]) -> Vec<QueueEntry> {
    ids.iter()
        .enumerate()
        .map(|(i, id)| e((i + 1) as i64, id))
        .collect()
}

fn vids(items: &[QueueEntry]) -> Vec<&str> {
    items.iter().map(|i| i.video_id.as_str()).collect()
}

fn vref(video_id: &str, title: &str) -> VideoRef {
    VideoRef {
        video_id: video_id.into(),
        title: title.into(),
        channel_id: None,
        channel_title: Some("CH".into()),
        thumbnail_url: None,
    }
}

fn ended_ev(
    instance_id: u32,
    video_id: &str,
    reason: &str,
    continued: bool,
    continued_uid: Option<i64>,
    armed_seq: u64,
    closed: bool,
) -> PlayerEnded {
    PlayerEnded {
        instance_id,
        video_id: video_id.into(),
        reason: reason.into(),
        continued,
        continued_video_id: None,
        continued_uid,
        armed_seq,
        closed,
        error_kind: None,
        error_detail: None,
    }
}

/// QL-01: `arm_plan_for` の 3 モードおよび `index_is_playing == false` 対応。
#[test]
fn ql_01_arm_plan_for_modes_and_unplayed_head() {
    let items = es(&["A", "B", "C"]);
    assert_eq!(
        arm_plan_for(LoopMode::None, &items, 0, true),
        ArmPlan {
            items: items[1..].to_vec(),
            loop_all: false
        }
    );
    assert_eq!(
        arm_plan_for(LoopMode::None, &items, 2, true),
        ArmPlan {
            items: vec![],
            loop_all: false
        }
    );
    assert_eq!(
        arm_plan_for(LoopMode::All, &items, 0, true),
        ArmPlan {
            items: vec![items[1].clone(), items[2].clone(), items[0].clone()],
            loop_all: true
        }
    );
    assert_eq!(
        arm_plan_for(LoopMode::All, &items, 2, true),
        ArmPlan {
            items: items.clone(),
            loop_all: true
        }
    );
    assert_eq!(
        arm_plan_for(LoopMode::One, &items, 1, true),
        ArmPlan {
            items: vec![items[1].clone()],
            loop_all: true
        }
    );

    // index_is_playing == false: 再生中項目削除後の未再生次項目を含める
    let ac = es(&["A", "C"]);
    assert_eq!(
        vids(&arm_plan_for(LoopMode::None, &ac, 1, false).items),
        vec!["C"]
    );
    assert_eq!(
        vids(&arm_plan_for(LoopMode::All, &ac, 1, false).items),
        vec!["C", "A"]
    );
    assert_eq!(
        vids(&arm_plan_for(LoopMode::One, &ac, 1, false).items),
        vec!["C"]
    );
}

/// QL-02: `reconcile_index` の `uid` 照合（同一動画連続・離散重複・削除済み uid）。
#[test]
fn ql_02_reconcile_index_uid_matching() {
    let dup = vec![e(11, "A"), e(12, "A"), e(13, "B")];
    assert_eq!(reconcile_index(&dup, 0, Some(12)), 1);
    assert_eq!(reconcile_index(&dup, 0, Some(11)), 0);

    let split = vec![e(11, "A"), e(12, "B"), e(13, "A")];
    assert_eq!(reconcile_index(&split, 1, Some(13)), 2);
    assert_eq!(reconcile_index(&split, 2, Some(11)), 0);

    // 削除済み uid は誤照合せず据え置き
    let remain = vec![e(12, "A")];
    assert_eq!(reconcile_index(&remain, 0, Some(11)), 0);
    assert_eq!(reconcile_index(&remain, 0, None), 0);
}

/// QL-03: 削除・移動・停止・シャッフル・追加先・復元位置の純粋ロジック。
#[test]
fn ql_03_remove_move_stop_shuffle_target_restore() {
    assert_eq!(index_after_remove(2, 0, 3), 1);
    assert_eq!(index_after_remove(1, 1, 3), 1);
    assert_eq!(index_after_remove(2, 2, 2), 1);
    assert_eq!(index_after_remove(0, 0, 0), 0);

    assert!(head_playing_after_remove(true, 1, 0, 2));
    assert!(!head_playing_after_remove(true, 1, 1, 2));
    assert!(head_playing_after_remove(true, 2, 2, 2));

    assert_eq!(index_after_move(1, 1, 3), 3);
    assert_eq!(index_after_move(2, 0, 2), 1);
    assert_eq!(index_after_move(2, 3, 0), 3);
    assert_eq!(index_after_move(2, 0, 1), 2);

    assert_eq!(index_after_stop(None, 2), 0);
    assert_eq!(index_after_stop(Some(7), 2), 2);

    assert_eq!(resolve_add_target(Some(7), true), Some(7));
    assert_eq!(resolve_add_target(Some(7), false), None);
    assert_eq!(resolve_add_target(None, true), None);

    assert_eq!(restored_index(0, 5), 0);
    assert_eq!(restored_index(3, 10), 2);
    assert_eq!(restored_index(3, -1), 0);
    assert_eq!(restored_playlist_index(1, 0), None);
    assert_eq!(restored_playlist_index(5, 3), Some(2));

    assert!(is_fallback_title("", "vidA0000001"));
    assert!(is_fallback_title("vidA0000001", "vidA0000001"));
    assert!(!is_fallback_title("Real Title", "vidA0000001"));

    // shuffle_tail は index まで順序維持
    let items = es(&["A", "B", "C", "D"]);
    let shuffled = shuffle_tail(&items, 1, || 0.0);
    assert_eq!(vids(&shuffled[..2]), vec!["A", "B"]);
    assert_eq!(vids(&shuffled[2..]), vec!["D", "C"]);
}

/// QL-04: `queue_end_outcome`（一時キュー常時破棄・プレイリストキューは末尾 eof のみリセット、`close_on_eof=off` 独立）。
#[test]
fn ql_04_queue_end_outcome_and_close_on_eof_independence() {
    let items = es(&["vidA0000001", "vidB0000002"]);
    assert_eq!(
        queue_end_outcome(None, "eof", &items, 1, "vidB0000002"),
        QueueEndOutcome::Destroy
    );
    assert_eq!(
        queue_end_outcome(Some(7), "eof", &items, 1, "vidB0000002"),
        QueueEndOutcome::Reset
    );
    // 途中項目の eof や動画不一致、stop/error は破棄
    assert_eq!(
        queue_end_outcome(Some(7), "eof", &items, 0, "vidA0000001"),
        QueueEndOutcome::Destroy
    );
    assert_eq!(
        queue_end_outcome(Some(7), "eof", &items, 1, "vidA0000001"),
        QueueEndOutcome::Destroy
    );
    assert_eq!(
        queue_end_outcome(Some(7), "stop", &items, 1, "vidB0000002"),
        QueueEndOutcome::Destroy
    );

    // close_on_eof=off (closed=false) でもプレイリストキューは Reset、観測世代は維持
    let mut store = QueueStore::new();
    store.start_queue(Some(7), "PL".into(), items, 1, 50);
    store.cycle_loop(50);
    let fx = store.on_player_ended(&ended_ev(50, "vidB0000002", "eof", false, None, 4, false));
    let q = store.queue_at(Some(7)).expect("playlist queue preserved");
    assert_eq!(q.index, 0);
    assert_eq!(q.instance_id, None);
    assert_eq!(store.armed_seq(50), 4);
    assert_eq!(store.loop_mode(50), LoopMode::All);
    assert!(fx.persist_jobs.iter().any(|j| matches!(
        j,
        PersistJob::Playlist {
            playlist_id: 7,
            op: PlaylistPersistOp::Save { current_index: 0 },
            ..
        }
    )));
}

/// QL-05: 単独ループの `standalone_loop_entries` 同一 uid 保持、世代ずれ再適用、`player://state` 補完。
#[test]
fn ql_05_standalone_loop_uid_rearm_pending_and_fallback_title() {
    let mut store = QueueStore::new();
    // キュー外で All → One に切り替えても同じ動画なら同じ uid を維持
    store.cycle_loop(10); // None -> All
    let p_all = store.latest_plan(10, Some("vidSolo0001"));
    assert_eq!(p_all.items.len(), 1);
    let uid_first = p_all.items[0].uid;

    store.cycle_loop(10); // All -> One
    let p_one = store.latest_plan(10, Some("vidSolo0001"));
    assert_eq!(p_one.items.len(), 1);
    assert_eq!(p_one.items[0].uid, uid_first);

    store.cycle_loop(10); // One -> None（破棄）
    assert_eq!(store.latest_plan(10, Some("vidSolo0001")), ArmPlan::empty());

    // 世代ずれ拒否後の即時再適用判定と次 ended での再武装
    assert!(!store.on_arm_applied(10, 0, false));
    assert!(store.is_rearm_pending(10));
    let fx = store.on_player_ended(&ended_ev(10, "vidSolo0001", "eof", true, None, 2, false));
    assert_eq!(store.armed_seq(10), 2);
    assert!(!fx.arm_targets.is_empty());
    // 観測世代が sent_seq より進んでいれば即時再送フラグ true
    assert!(store.on_arm_applied(10, 1, false));
    assert!(!store.on_arm_applied(10, 2, true));
    assert!(!store.is_rearm_pending(10));

    // 実タイトル先勝ち & フォールバック項目のみ player://state で上書き＋永続化
    store.queue_add(&vref("vidFall0001", "")).unwrap();
    assert_eq!(store.meta_of("vidFall0001").title, "vidFall0001");
    // URL 形式の仮タイトルは弾く
    let fx_url = store.on_player_media_title("vidFall0001", "https://youtube.com/watch?v=x");
    assert!(fx_url.persist_jobs.is_empty());
    assert_eq!(store.meta_of("vidFall0001").title, "vidFall0001");
    // 実タイトルで上書きされ永続化ジョブが発行される
    let fx_real = store.on_player_media_title("vidFall0001", "Real Video Title");
    assert_eq!(fx_real.persist_jobs.len(), 1);
    assert_eq!(store.meta_of("vidFall0001").title, "Real Video Title");
    // 既に実タイトルが入っている項目は上書きしない
    let fx_second = store.on_player_media_title("vidFall0001", "Another Title");
    assert!(fx_second.persist_jobs.is_empty());
    assert_eq!(store.meta_of("vidFall0001").title, "Real Video Title");

    // 外部 mpv の Twitch URL 末尾片（raw_part）は仮タイトル扱いとし、後着の実タイトルで上書きできる
    store.queue_add(&vref("tw:vod:123456789", "")).unwrap();
    assert!(is_fallback_title("123456789", "tw:vod:123456789"));
    assert!(is_fallback_title("shroud", "tw:live:shroud"));
    assert!(is_fallback_title("FunSlug-1", "tw:clip:FunSlug-1"));
    let fx_tw_prov = store.on_player_media_title("tw:vod:123456789", "123456789");
    assert!(fx_tw_prov.persist_jobs.is_empty());
    assert_eq!(store.meta_of("tw:vod:123456789").title, "tw:vod:123456789");
    let fx_tw_real = store.on_player_media_title("tw:vod:123456789", "Real VOD Title");
    assert_eq!(fx_tw_real.persist_jobs.len(), 1);
    assert_eq!(store.meta_of("tw:vod:123456789").title, "Real VOD Title");
}

/// QL-06: `begin_import_queue_guard` / `end_import_queue_guard` / `prepare_refresh_queues`（FR-94）。
#[test]
fn ql_06_import_queue_guard_replay_and_discard() {
    let mut store = QueueStore::new();
    let items = es(&["vidA0000001", "vidB0000002"]);
    let uid_b = items[1].uid;
    store.start_queue(Some(7), "PL7".into(), items, 0, 101);
    let gen_before = store.playlist_persist_gen();

    store.begin_import_queue_guard();
    assert!(store.is_playlist_import_suspended());
    assert!(!store.should_persist_playlist(gen_before));

    // ガード中の継続遷移は保留され、即座の永続化ジョブは出ない
    let fx_ended = store.on_player_ended(&ended_ev(
        101,
        "vidA0000001",
        "eof",
        true,
        Some(uid_b),
        1,
        false,
    ));
    assert!(fx_ended.persist_jobs.is_empty());
    assert_eq!(store.queue_at(Some(7)).unwrap().index, 1);

    // 失敗時 (committed=false) は保留分がリプレイジョブとして返る
    let fx_replay = store.end_import_queue_guard(false);
    assert_eq!(fx_replay.persist_jobs.len(), 1);
    assert!(matches!(
        fx_replay.persist_jobs[0],
        PersistJob::Playlist {
            playlist_id: 7,
            op: PlaylistPersistOp::Save { current_index: 1 },
            ..
        }
    ));

    // 成功時の refresh_queues はプレイリストキューを破棄・デタッチし一時キューは保持する
    store.queue_add(&vref("vidTemp0001", "Temp")).unwrap();
    store.begin_import_queue_guard();
    let fx_refresh = store.prepare_refresh_queues();
    assert!(store.queue_at(Some(7)).is_none());
    assert_eq!(store.temp_queue().items.len(), 1);
    assert!(fx_refresh
        .arm_targets
        .contains(&ArmTarget::Detached { instance_id: 101 }));
}

/// QL-07: 起動待機中の先頭削除/移動追従・キュー外 `continued_video_id` 優先・プレイリスト追加時の `SaveTemp` 保持。
#[test]
fn ql_07_launch_race_continued_video_id_and_cross_queue_meta_persist() {
    // 1. 起動待機中に先頭項目が削除された場合 playing_current=false で次項目を武装する
    let mut store = QueueStore::new();
    store.queue_add(&vref("vidA0000001", "A")).unwrap();
    store.queue_add(&vref("vidB0000002", "B")).unwrap();
    let uid_a = store.temp_queue().items[0].uid;
    store.queue_remove_at(None, 0);
    store.start_queue_from_launched(None, uid_a, 77);
    let q = store.temp_queue();
    assert!(!q.playing_current);
    let plan = store.latest_plan(77, Some("vidA0000001"));
    assert_eq!(vids(&plan.items), vec!["vidB0000002"]);

    // 2. キュー外 rearm_pending は continued_video_id を override_video_id として運ぶ
    store.discard_queue(None);
    store.cycle_loop(88);
    assert!(!store.on_arm_applied(88, 0, false));
    let mut ev = ended_ev(88, "vidOld00001", "eof", true, None, 1, false);
    ev.continued_video_id = Some("vidNew00002".into());
    let fx_standalone = store.on_player_ended(&ev);
    assert_eq!(
        fx_standalone.arm_targets,
        vec![ArmTarget::Latest {
            instance_id: 88,
            is_cycle_loop: false,
            override_video_id: Some("vidNew00002".into()),
        }]
    );

    // 3. 一時キューにフォールバック項目がある状態でプレイリストキューへ実タイトル付き同動画を追加しても SaveTemp が落ちない
    store.queue_add(&vref("vidMeta0001", "")).unwrap();
    store.start_queue(Some(9), "PL9".into(), es(&["vidOther001"]), 0, 99);
    store.panel_selected = Some(9);
    let fx_pl_add = store
        .queue_add(&vref("vidMeta0001", "Resolved Title"))
        .unwrap();
    assert!(fx_pl_add
        .persist_jobs
        .iter()
        .any(|j| matches!(j, PersistJob::SaveTemp { .. })));
    assert!(fx_pl_add
        .persist_jobs
        .iter()
        .any(|j| matches!(j, PersistJob::Playlist { playlist_id: 9, .. })));
}

/// QL-08: `MAX_QUEUE_ITEMS`（1,000 件）境界で `queue_add` / `queue_play_next` が拒否されメモリ状態が変化しない。
#[test]
fn ql_08_max_queue_items_limit_prevents_memory_db_divergence() {
    let mut store = QueueStore::new();
    for i in 0..MAX_QUEUE_ITEMS {
        let vid = format!("vid{i:08}");
        assert!(store.queue_add(&vref(&vid, "T")).is_ok());
    }
    assert_eq!(store.temp_queue().items.len(), MAX_QUEUE_ITEMS);
    assert_eq!(
        store.queue_add(&vref("vidOverflow", "Over")),
        Err(QueueLimitError)
    );
    assert_eq!(
        store.queue_play_next(&vref("vidOverflow", "Over")),
        Err(QueueLimitError)
    );
    assert_eq!(store.temp_queue().items.len(), MAX_QUEUE_ITEMS);
    // 上限超過で拒否された動画のメタはメモリへ残らない
    assert_eq!(store.meta_of("vidOverflow").title, "vidOverflow");
}

/// QL-09: `remember_meta_if_present` はキューから削除・全消去済みの動画へ孤立メタを再挿入しない。
#[test]
fn ql_09_remember_meta_if_present_skips_removed_and_updates_present() {
    let mut store = QueueStore::new();
    store.queue_add(&vref("vidKeep0001", "")).unwrap();
    store.queue_add(&vref("vidDrop0002", "")).unwrap();
    store.queue_remove_at(None, 1);

    // 削除済み動画への遅延解決は孤立メタを入れず永続化ジョブも出さない
    let fx_drop = store.remember_meta_if_present(&vref("vidDrop0002", "Late Title"));
    assert!(fx_drop.persist_jobs.is_empty());
    assert_eq!(store.meta_of("vidDrop0002").title, "vidDrop0002");

    // 残存フォールバック動画への遅延解決はタイトルを更新し SaveTemp を発行する
    let fx_keep = store.remember_meta_if_present(&vref("vidKeep0001", "Resolved Keep"));
    assert_eq!(fx_keep.persist_jobs.len(), 1);
    assert_eq!(store.meta_of("vidKeep0001").title, "Resolved Keep");
}

/// QL-10: `is_playlist_playing_at` は先頭再生中項目削除後の `playing_current == false` で次項目を再生中と誤判定しない。
#[test]
fn ql_10_is_playlist_playing_at_respects_playing_current() {
    let mut store = QueueStore::new();
    let e1 = store.new_entry("vidPl000001");
    let e2 = store.new_entry("vidPl000002");
    store.start_queue(Some(42), "Mix".to_string(), vec![e1, e2], 0, 7);

    assert!(store.is_playlist_playing_at(42, "vidPl000001"));
    assert!(!store.is_playlist_playing_at(42, "vidPl000002"));

    // 再生中の先頭項目を削除すると `playing_current` が false になり、
    // 新たに先頭となった次項目（未再生）は再生中扱いにならない
    store.queue_remove_at(Some(42), 0);
    assert!(!store.is_playlist_playing_at(42, "vidPl000001"));
    assert!(!store.is_playlist_playing_at(42, "vidPl000002"));
}

/// QL-11: 一時キュー非空の状態で選択中プレイリストキューが消滅しても `selected_queue_invalidated` が立つ。
#[test]
fn ql_11_discard_and_refresh_mark_selected_queue_invalidated_even_when_temp_non_empty() {
    let mut store = QueueStore::new();
    store.queue_add(&vref("vidTemp0001", "Temp")).unwrap();

    // プレイリストキュー 10 と 20 を登録し、10 を選択中とする
    let e10 = store.new_entry("vidPl100001");
    store.start_queue(Some(10), "PL10".to_string(), vec![e10], 0, 1);
    let e20 = store.new_entry("vidPl200001");
    store.start_queue(Some(20), "PL20".to_string(), vec![e20], 0, 2);
    store.panel_selected = Some(10);

    // 別キュー 20 の破棄では選択中 10 は影響しない
    let fx_other = store.discard_queue(Some(20));
    assert!(!fx_other.selected_queue_invalidated);
    assert_eq!(store.panel_selected, Some(10));

    // 選択中 10 の破棄では一時キュー非空のまま None へフォールバックし、invalidated=true となる
    let fx_sel = store.discard_queue(Some(10));
    assert!(fx_sel.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);
    assert!(!store.temp_queue().items.is_empty());

    // prepare_refresh_queues でも選択中プレイリストキュー消滅時に invalidated=true となる
    let e30 = store.new_entry("vidPl300001");
    store.start_queue(Some(30), "PL30".to_string(), vec![e30], 0, 3);
    store.panel_selected = Some(30);
    let fx_refresh = store.prepare_refresh_queues();
    assert!(fx_refresh.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);

    // on_player_ended（Destroy 分岐: error/途中終了）でも一時キュー非空のまま選択中プレイリスト消滅時に伝播する
    let e40 = store.new_entry("vidPl400001");
    store.start_queue(Some(40), "PL40".to_string(), vec![e40], 0, 40);
    store.panel_selected = Some(40);
    let fx_ended =
        store.on_player_ended(&ended_ev(40, "vidPl400001", "error", false, None, 0, true));
    assert!(fx_ended.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);

    // on_player_closed でも選択中プレイリスト消滅時に伝播する
    let e50 = store.new_entry("vidPl500001");
    store.start_queue(Some(50), "PL50".to_string(), vec![e50], 0, 50);
    store.panel_selected = Some(50);
    let fx_closed = store.on_player_closed(50);
    assert!(fx_closed.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);

    // on_arm_error（プレイヤー喪失）でも選択中プレイリスト消滅時に伝播する
    let e60 = store.new_entry("vidPl600001");
    store.start_queue(Some(60), "PL60".to_string(), vec![e60], 0, 60);
    store.panel_selected = Some(60);
    let fx_arm_err = store.on_arm_error(60, false);
    assert!(fx_arm_err.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);

    // retain_live_instances でも選択中プレイリスト消滅時に伝播する
    let e70 = store.new_entry("vidPl700001");
    store.start_queue(Some(70), "PL70".to_string(), vec![e70], 0, 70);
    store.panel_selected = Some(70);
    let fx_retain = store.retain_live_instances(&std::collections::HashSet::new());
    assert!(fx_retain.selected_queue_invalidated);
    assert_eq!(store.panel_selected, None);
}

/// QL-12: `SavePlaylistInputState` は旧保存完了が後続セッションの open/busy/入力を破壊しない。
#[test]
fn ql_12_save_playlist_input_state_guards_stale_completion() {
    let mut st = SavePlaylistInputState::default();
    assert!(st.open(Some(10)));
    // 開いた対象キューと異なるキーでの保存開始は拒否される
    assert_eq!(st.begin_save(None), None);
    assert!(!st.busy);
    let (k1, g1) = st.begin_save(Some(10)).unwrap();
    assert!(st.busy);
    // 保存中は二重保存および再オープンを抑止
    assert_eq!(st.begin_save(Some(10)), None);
    assert!(!st.open(None));

    // パネル閉鎖・対象消滅等でリセットすると世代が進み busy も解除される
    st.close();
    assert!(!st.open);
    assert!(!st.busy);
    assert_ne!(st.session_gen, g1);

    // 別キュー（None）で再オープンし新規保存を開始
    assert!(st.open(None));
    let (k2, g2) = st.begin_save(None).unwrap();
    assert_ne!(g2, g1);

    // 旧セッション（k1, g1）の完了が遅れて届いても新セッションを壊さない
    assert!(!st.finish_save(k1, g1, true));
    assert!(st.open);
    assert!(st.busy);
    assert_eq!(st.target_key, Some(k2));

    // 現行セッションの失敗完了では busy のみ解除し入力欄は維持（false）
    assert!(!st.finish_save(k2, g2, false));
    assert!(st.open);
    assert!(!st.busy);

    // 再送信後の成功完了で open=false・busy=false・世代加算・クリア要（true）
    let (k3, g3) = st.begin_save(None).unwrap();
    assert!(st.finish_save(k3, g3, true));
    assert!(!st.open);
    assert!(!st.busy);
    assert_ne!(st.session_gen, g3);
}

/// QL-13: `should_emit_player_ended_toast` は仕様決定 AA（ループ継続時のみ抑止）と一致する。
#[test]
fn ql_13_should_emit_player_ended_toast_matches_spec_aa() {
    let mut cont_ev = ended_ev(1, "vidA0000001", "eof", true, Some(2), 1, false);
    cont_ev.continued_video_id = Some("vidB0000002".into());
    let term_ev = ended_ev(1, "vidA0000001", "eof", false, None, 1, true);
    let err_ev = ended_ev(1, "vidA0000001", "error", false, None, 1, true);
    let empty_ev = ended_ev(1, "vidA0000001", "", false, None, 1, true);

    // ループなし連続再生の次動画進行では通知する
    assert!(should_emit_player_ended_toast(&cont_ev, LoopMode::None));
    // ループあり（全体 / 1 項目）の継続遷移のみ抑止する
    assert!(!should_emit_player_ended_toast(&cont_ev, LoopMode::All));
    assert!(!should_emit_player_ended_toast(&cont_ev, LoopMode::One));
    // 末端終了（continued=false）はループ設定にかかわらず通知する
    assert!(should_emit_player_ended_toast(&term_ev, LoopMode::None));
    assert!(should_emit_player_ended_toast(&term_ev, LoopMode::All));
    // error および空理由は通常終了トーストの対象外
    assert!(!should_emit_player_ended_toast(&err_ev, LoopMode::None));
    assert!(!should_emit_player_ended_toast(&empty_ev, LoopMode::None));
}

/// QL-14: キュー単位のクリア世代管理により無関係キューの保留を維持し、プレイリストクリア後の逆流を防ぐ。
#[test]
fn ql_14_per_queue_clear_gen_prevents_cross_invalidation_and_backflow() {
    let mut store = QueueStore::new();
    let e10 = store.new_entry("vidPl100001");
    store.start_queue(Some(10), "PL10".to_string(), vec![e10], 0, 1);
    store.panel_selected = Some(10);

    let mut pending: VecDeque<PendingQueueAdd> = VecDeque::new();
    let mut clear_gens: HashMap<QueueKey, u64> = HashMap::new();

    // 一時キューとプレイリスト 10 向け追加がそれぞれ積まれた状態
    pending.push_back(PendingQueueAdd {
        video_id: "vidTemp0001".into(),
        target_key: None,
        clear_gen: queue_clear_gen_for(&clear_gens, None),
    });
    pending.push_back(PendingQueueAdd {
        video_id: "vidPl100002".into(),
        target_key: Some(10),
        clear_gen: queue_clear_gen_for(&clear_gens, Some(10)),
    });

    // プレイリスト 10 のクリアで Some(10) のみ失効し、一時キュー (None) 向け保留は残る
    invalidate_pending_queue_adds(&mut pending, &mut clear_gens, Some(10));
    assert_eq!(pending.len(), 1);
    let popped = pop_valid_pending_queue_add(&mut pending, &clear_gens).unwrap();
    assert_eq!(popped.video_id, "vidTemp0001");
    assert_eq!(popped.target_key, None);
    assert!(is_pending_queue_add_current(
        &clear_gens,
        popped.target_key,
        popped.clear_gen
    ));

    // 飛行中だった Some(10) 向け項目は旧世代のままなので失効判定される
    assert!(!is_pending_queue_add_current(&clear_gens, Some(10), 0));

    // プレイリスト 10 を閉じて一時キューへフォールバックした後でも、
    // 消滅済み Some(10) 宛の queue_add_to_target は一時キューへ逆流しない
    let fx = store.discard_queue(Some(10));
    assert!(fx.selected_queue_invalidated);
    assert_eq!(store.selected_queue_key(), None);
    let res = store
        .queue_add_to_target(Some(10), &vref("vidStalePl1", "Stale"))
        .unwrap();
    assert!(res.is_none());
    assert!(store.temp_queue().items.is_empty());

    // 一方、一時キュー宛 (None) の遅延完了は、現在選択タブにかかわらず一時キューへ追加される
    let fx_temp = store
        .queue_add_to_target(None, &vref("vidTemp0001", "Temp"))
        .unwrap();
    assert!(fx_temp.is_some());
    assert_eq!(store.temp_queue().items.len(), 1);
    assert_eq!(store.temp_queue().items[0].video_id, "vidTemp0001");
}

/// QL-15: `qp-clear` 以外の破棄・プレイリスト再開始・インポート再構築でも対象キューのクリア世代が進み旧保留追加が混入しない。
#[test]
fn ql_15_discard_restart_and_refresh_invalidate_pending_adds() {
    let mut store = QueueStore::new();
    let mut pending: VecDeque<PendingQueueAdd> = VecDeque::new();
    let mut clear_gens: HashMap<QueueKey, u64> = HashMap::new();

    // 1. 一時キュー (None) が on_player_closed で畳まれた場合、進行中保留追加は失効する
    let _ = store.queue_add(&vref("vidTempOld0", "Temp0")).unwrap();
    let _ = store.start_queue_from_launched(None, store.temp_queue().items[0].uid, 1);
    let gen_temp_before = queue_clear_gen_for(&clear_gens, None);
    pending.push_back(PendingQueueAdd {
        video_id: "vidStaleTemp".into(),
        target_key: None,
        clear_gen: gen_temp_before,
    });
    let fx_closed = store.on_player_closed(1);
    assert_eq!(fx_closed.invalidated_add_targets, vec![None]);
    apply_invalidated_add_targets(&fx_closed, &mut pending, &mut clear_gens);
    assert!(pending.is_empty());
    assert!(!is_pending_queue_add_current(
        &clear_gens,
        None,
        gen_temp_before
    ));

    // 2. プレイリストキュー Some(10) を閉じ、同一 Some(10) を再開しても旧保留追加は通過しない
    let e10 = store.new_entry("vidPl100001");
    let _ = store.start_queue(Some(10), "PL10".into(), vec![e10], 0, 2);
    let gen_pl_before = queue_clear_gen_for(&clear_gens, Some(10));
    let fx_disc_pl = store.discard_queue(Some(10));
    assert_eq!(fx_disc_pl.invalidated_add_targets, vec![Some(10)]);
    apply_invalidated_add_targets(&fx_disc_pl, &mut pending, &mut clear_gens);
    let e10_new = store.new_entry("vidPl100002");
    let fx_restart = store.start_queue(Some(10), "PL10".into(), vec![e10_new], 0, 3);
    assert_eq!(fx_restart.invalidated_add_targets, vec![Some(10)]);
    apply_invalidated_add_targets(&fx_restart, &mut pending, &mut clear_gens);
    assert!(!is_pending_queue_add_current(
        &clear_gens,
        Some(10),
        gen_pl_before
    ));

    // 3. start_queue_from_launched は既存キュー維持のため保留追加を失効させない
    let _ = store.queue_stop(Some(10));
    let uid10 = store.queues.get(&Some(10)).unwrap().items[0].uid;
    let gen_launched = queue_clear_gen_for(&clear_gens, Some(10));
    let fx_launched = store.start_queue_from_launched(Some(10), uid10, 4);
    assert!(fx_launched.invalidated_add_targets.is_empty());
    apply_invalidated_add_targets(&fx_launched, &mut pending, &mut clear_gens);
    assert!(is_pending_queue_add_current(
        &clear_gens,
        Some(10),
        gen_launched
    ));

    // 4. data_import 後の prepare_refresh_queues でも全プレイリストキューのクリア世代が進む
    let fx_refresh = store.prepare_refresh_queues();
    assert_eq!(fx_refresh.invalidated_add_targets, vec![Some(10)]);
    apply_invalidated_add_targets(&fx_refresh, &mut pending, &mut clear_gens);
    assert!(!is_pending_queue_add_current(
        &clear_gens,
        Some(10),
        gen_launched
    ));
}

#[test]
fn panel_selected_encapsulation_validates_and_reconciles() {
    let mut store = QueueStore::new();
    assert_eq!(store.selected_panel(), None);
    assert!(!store.reconcile_selected_panel());

    // 存在しないキューキーを指定しても一時キュー None へ正規化される
    assert_eq!(store.set_selected_panel(Some(99)), None);
    assert_eq!(store.selected_panel(), None);

    // 実在するプレイリストキューを作成すれば選択でき、selected_queue_key とも一致する
    let entry = store.new_entry("vidEncap001");
    let _ = store.start_queue(Some(42), "PL42".into(), vec![entry], 0, 1);
    assert_eq!(store.set_selected_panel(Some(42)), Some(42));
    assert_eq!(store.selected_panel(), Some(42));
    assert_eq!(store.selected_queue_key(), Some(42));
    assert!(!store.reconcile_selected_panel());

    // 内部的にキューが消滅した場合は selected_panel() が None を返し、
    // reconcile_selected_panel() が true を返して内部状態も修復する
    store.queues.remove(&Some(42));
    assert_eq!(store.selected_panel(), None);
    assert!(store.reconcile_selected_panel());
    assert!(!store.reconcile_selected_panel());
}

/// GPUI-OPT-04 回帰: 非 `NavTab::Play` タブで統合 `QueuePanel` 開口中に
/// `on_player_media_title` がフォールバックタイトルを実タイトルへ補完したときは
/// 再描画通知フラグ `true` を返し、パネル閉鎖・他サイドタブ・既補完時は `false` を返す。
#[test]
fn gpui_opt_04_queue_panel_title_enrichment_notifies_off_play_tab() {
    let mut store = QueueStore::new();
    let _ = store.remember_meta(&VideoRef {
        video_id: "dQw4w9WgXcQ".to_string(),
        title: "dQw4w9WgXcQ".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
    });

    // 1) パネル閉鎖中は補完が起きてもシェル再描画不要
    store.panel_open = false;
    let (_fx, notify) =
        apply_player_media_title_to_queue(&mut store, "dQw4w9WgXcQ", "Real Title 1");
    assert!(!notify);
    assert_eq!(store.meta_of("dQw4w9WgXcQ").title, "Real Title 1");

    // 2) パネル開口かつキュー一覧表示中にフォールバック項目が実タイトル補完されたら通知必須
    let _ = store.remember_meta(&VideoRef {
        video_id: "aqz-KE-bpKQ".to_string(),
        title: "aqz-KE-bpKQ".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
    });
    store.panel_open = true;
    store.panel_side_tab = None;
    let (_fx, notify) =
        apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
    assert!(notify);
    assert_eq!(store.meta_of("aqz-KE-bpKQ").title, "Big Buck Bunny");

    // 3) 既に実タイトル補完済みの 2 回目以降は再描画不要
    let (_fx, notify_again) =
        apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
    assert!(!notify_again);

    // 4) 他サイドタブ表示中（キュー一覧非表示）は再描画不要
    let _ = store.remember_meta(&VideoRef {
        video_id: "LXb3EKWsInQ".to_string(),
        title: "LXb3EKWsInQ".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
    });
    store.panel_side_tab = Some(QueuePanelSideTab::Waits);
    let (_fx, notify_other_tab) =
        apply_player_media_title_to_queue(&mut store, "LXb3EKWsInQ", "Costa Rica 4K");
    assert!(!notify_other_tab);
}

/// QL-16: `SavePlaylistInputState::should_close_after_effects` の全 5 分岐（未展開・維持・無効化・対象不一致・空化）。
#[test]
fn ql_16_save_playlist_should_close_after_effects_branches() {
    let mut st = SavePlaylistInputState::default();

    // 1) 未展開ならどの条件が立っても閉鎖判定しない
    assert!(!st.should_close_after_effects(None, false, true));
    assert!(!st.should_close_after_effects(None, true, false));
    assert!(!st.should_close_after_effects(Some(7), true, false));

    // 2) 展開中・対象一致・無効化なし・項目ありは維持（false）
    assert!(st.open(Some(7)));
    assert!(!st.should_close_after_effects(Some(7), false, true));

    // 3) 選択キュー無効化なら閉鎖（true）
    assert!(st.should_close_after_effects(Some(7), true, true));

    // 4) 対象キュー不一致（別キュー切替／target_key 未設定）なら閉鎖（true）
    assert!(st.should_close_after_effects(None, false, true));
    assert!(st.should_close_after_effects(Some(9), false, true));

    // 5) 対象キュー空化（または消滅）なら閉鎖（true）
    assert!(st.should_close_after_effects(Some(7), false, false));

    // open == true でも target_key == None のときは不一致として閉鎖（true）
    st.target_key = None;
    assert!(st.should_close_after_effects(None, false, true));
}

/// QL-SMTC: SMTC の `(can_next, can_previous)` と `Next`/`Previous` 純粋ステップ（Issue #514）。
#[test]
fn ql_smtc_nav_availability_and_step_targets() {
    let mut store = QueueStore::new();
    // 単発再生（キュー非所属）
    assert_eq!(store.smtc_nav_availability(99), (false, false));
    assert!(store
        .smtc_step_target(99, MediaTransportAction::Next)
        .is_none());
    assert!(store
        .smtc_step_target(99, MediaTransportAction::Previous)
        .is_none());

    // 1 件キュー（LoopMode::All でもラップ遷移しない）
    let single = vec![store.new_entry("v1")];
    let _ = store.start_queue(None, String::new(), single, 0, 1);
    assert_eq!(store.smtc_nav_availability(1), (false, false));
    let _ = store.cycle_loop(1); // All
    assert_eq!(store.loop_mode(1), LoopMode::All);
    assert_eq!(store.smtc_nav_availability(1), (false, false));
    assert!(store
        .smtc_step_target(1, MediaTransportAction::Next)
        .is_none());

    // 3 件キュー（LoopMode::None）: 先頭・中央・末尾
    let e1 = store.new_entry("a");
    let e2 = store.new_entry("b");
    let e3 = store.new_entry("c");
    let (u1, u2, u3) = (e1.uid, e2.uid, e3.uid);
    let _ = store.start_queue(Some(7), "PL".into(), vec![e1, e2, e3], 0, 2);
    assert_eq!(store.smtc_nav_availability(2), (true, false));
    assert!(store
        .smtc_step_target(2, MediaTransportAction::Previous)
        .is_none());
    let step_next = store
        .smtc_step_target(2, MediaTransportAction::Next)
        .unwrap();
    assert_eq!(
        (
            step_next.target_index,
            step_next.target_uid,
            step_next.target_video_id.as_str()
        ),
        (1, u2, "b")
    );

    let fx = store.apply_smtc_step_switched(Some(7), 2, u2, "b");
    assert!(!fx.persist_jobs.is_empty());
    assert_eq!(
        fx.arm_targets,
        vec![ArmTarget::Latest {
            instance_id: 2,
            is_cycle_loop: false,
            override_video_id: Some("b".to_string()),
        }]
    );
    assert_eq!(store.smtc_nav_availability(2), (true, true));
    let step_prev = store
        .smtc_step_target(2, MediaTransportAction::Previous)
        .unwrap();
    assert_eq!(
        (
            step_prev.target_index,
            step_prev.target_uid,
            step_prev.target_video_id.as_str()
        ),
        (0, u1, "a")
    );

    let _ = store.apply_smtc_step_switched(Some(7), 2, u3, "c");
    assert_eq!(store.smtc_nav_availability(2), (false, true));
    assert!(store
        .smtc_step_target(2, MediaTransportAction::Next)
        .is_none());

    // LoopMode::All で 2 件以上なら両方向ラップ可
    let _ = store.cycle_loop(2); // All
    assert_eq!(store.loop_mode(2), LoopMode::All);
    assert_eq!(store.smtc_nav_availability(2), (true, true));
    let wrap_next = store
        .smtc_step_target(2, MediaTransportAction::Next)
        .unwrap();
    assert_eq!((wrap_next.target_index, wrap_next.target_uid), (0, u1));
    let _ = store.apply_smtc_step_switched(Some(7), 2, u1, "a");
    let wrap_prev = store
        .smtc_step_target(2, MediaTransportAction::Previous)
        .unwrap();
    assert_eq!((wrap_prev.target_index, wrap_prev.target_uid), (2, u3));

    // LoopMode::One でも手動の SMTC Next/Previous は隣接項目へ遷移可（端では無効、1 件キューも不可）
    let _ = store.cycle_loop(1); // One
    assert_eq!(store.loop_mode(1), LoopMode::One);
    assert_eq!(store.smtc_nav_availability(1), (false, false));
    assert!(store
        .smtc_step_target(1, MediaTransportAction::Next)
        .is_none());
    assert!(store
        .smtc_step_target(1, MediaTransportAction::Previous)
        .is_none());

    let _ = store.cycle_loop(2); // One（現在位置は u1 / index 0）
    assert_eq!(store.loop_mode(2), LoopMode::One);
    assert_eq!(store.smtc_nav_availability(2), (true, false));
    assert!(store
        .smtc_step_target(2, MediaTransportAction::Previous)
        .is_none());
    let one_next = store
        .smtc_step_target(2, MediaTransportAction::Next)
        .unwrap();
    assert_eq!((one_next.target_index, one_next.target_uid), (1, u2));
    let _ = store.apply_smtc_step_switched(Some(7), 2, u2, "b");
    assert_eq!(store.loop_mode(2), LoopMode::One);
    assert_eq!(store.smtc_nav_availability(2), (true, true));
    let one_prev = store
        .smtc_step_target(2, MediaTransportAction::Previous)
        .unwrap();
    assert_eq!((one_prev.target_index, one_prev.target_uid), (0, u1));
    let one_mid_next = store
        .smtc_step_target(2, MediaTransportAction::Next)
        .unwrap();
    assert_eq!(
        (one_mid_next.target_index, one_mid_next.target_uid),
        (2, u3)
    );
    let _ = store.apply_smtc_step_switched(Some(7), 2, u3, "c");
    assert_eq!(store.loop_mode(2), LoopMode::One);
    assert_eq!(store.smtc_nav_availability(2), (false, true));
    assert!(store
        .smtc_step_target(2, MediaTransportAction::Next)
        .is_none());

    // 再生中項目削除直後（playing_current == false）は index 自身を Next 対象とする
    assert_eq!(
        smtc_nav_availability_for(2, 1, LoopMode::None, false),
        (true, true)
    );
    assert_eq!(
        smtc_step_target_index(2, 1, LoopMode::None, false, MediaTransportAction::Next),
        Some(1)
    );
}

/// Q-TITLE-01: `meta_ref` と `title_of` がゼロクローン参照を返し、未登録時は `None` / `video_id` を返す。
#[test]
fn q_title_01_meta_ref_and_title_of_zero_clone_fallback() {
    let mut store = QueueStore::new();
    // 未登録 ID
    assert!(store.meta_ref("unknownVid1").is_none());
    let missing_id = "unknownVid1";
    let fallback_title = store.title_of(missing_id);
    assert_eq!(fallback_title, missing_id);
    assert_eq!(fallback_title.as_ptr(), missing_id.as_ptr());

    // 登録済み ID は内部 HashMap の値への直接参照を返す
    let _ = store.remember_meta(&VideoRef {
        video_id: "dQw4w9WgXcQ".to_string(),
        title: "Never Gonna Give You Up".to_string(),
        channel_id: Some("UC1".to_string()),
        channel_title: Some("Rick".to_string()),
        thumbnail_url: Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg".to_string()),
    });
    let meta_ptr = store.meta.get("dQw4w9WgXcQ").unwrap() as *const QueueItemMeta;
    let ref_meta = store.meta_ref("dQw4w9WgXcQ").expect("registered meta");
    assert_eq!(ref_meta as *const QueueItemMeta, meta_ptr);
    assert_eq!(
        store.title_of("dQw4w9WgXcQ").as_ptr(),
        ref_meta.title.as_ptr()
    );
    assert_eq!(ref_meta.channel_title.as_deref(), Some("Rick"));
}

/// Q-TITLE-02: `on_player_media_title_checked` が無効タイトル・未登録・フォールバック補完・
/// 同一タイトル・既補完済みで正しい `(QueueEffects, changed)` を返す。
#[test]
fn q_title_02_on_player_media_title_checked_transitions() {
    let mut store = QueueStore::new();
    // 未登録 ID は副作用・変化なし
    let (fx_missing, changed_missing) =
        store.on_player_media_title_checked("missingVid1", "Some Title");
    assert!(fx_missing.persist_jobs.is_empty());
    assert!(!changed_missing);

    // 一時キューにフォールバック項目を投入
    let vid = "vidCheck001";
    let _ = store.queue_add(&VideoRef {
        video_id: vid.to_string(),
        title: vid.to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
    });

    // URL や空白のみの media_title は無視される
    let (fx_url, changed_url) =
        store.on_player_media_title_checked(vid, "https://example.com/watch?v=1");
    assert!(fx_url.persist_jobs.is_empty());
    assert!(!changed_url);
    assert_eq!(store.title_of(vid), vid);

    // サニタイズ後タイトルが現行フォールバック値（video_id）と同一なら変化なし（false）
    let (_fx_same_fb, changed_same_fb) = store.on_player_media_title_checked(vid, vid);
    assert!(!changed_same_fb);
    assert_eq!(store.title_of(vid), vid);

    // フォールバックから実タイトルへの初回更新のみ changed == true かつ永続化ジョブ発行
    let (fx_real, changed_real) = store.on_player_media_title_checked(vid, "Resolved Title");
    assert!(!fx_real.persist_jobs.is_empty());
    assert!(changed_real);
    assert_eq!(store.title_of(vid), "Resolved Title");

    // 既に実タイトルが確定しているため 2 回目は上書きも通知もしない
    let (fx_second, changed_second) = store.on_player_media_title_checked(vid, "Another Title");
    assert!(fx_second.persist_jobs.is_empty());
    assert!(!changed_second);
    assert_eq!(store.title_of(vid), "Resolved Title");
}
