use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{point, px, size, Bounds, MouseButton};

use super::*;

fn mock_source(
    viewport_h: f32,
    max_scroll_y: f32,
    scroll_top: f32,
) -> (ScrollbarSource, Rc<RefCell<MockScrollData>>) {
    let cell = Rc::new(RefCell::new(MockScrollData {
        viewport_h,
        max_scroll_y,
        scroll_top,
        available: true,
    }));
    (ScrollbarSource::Mock(Rc::clone(&cell)), cell)
}

#[test]
fn as_sm_01_exclusivity_guards_drag_active_and_non_scrollable() {
    let now = Instant::now();
    let (src, cell) = mock_source(400.0, 1000.0, 0.0);
    let mut ctrl = AutoScrollController::new();

    // スクロールバードラッグ中は中ボタン開始を無視する（F-06）
    assert!(!ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        true,
        now
    ));
    assert!(!ctrl.is_active());

    // 非スクロール（max_scroll_y <= 0.5）は開始しない
    cell.borrow_mut().max_scroll_y = 0.0;
    assert!(!ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        now
    ));
    cell.borrow_mut().max_scroll_y = 1000.0;

    // 正常開始 -> HoldingMiddle、二重開始は拒否
    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        now
    ));
    assert_eq!(ctrl.phase(), AutoScrollPhase::HoldingMiddle);
    assert!(ctrl.is_active_for(ScrollTargetKey::FeedList));
    assert!(!ctrl.is_active_for(ScrollTargetKey::SearchList));
    assert!(!ctrl.start(
        ScrollTargetKey::SearchList,
        src,
        point(px(100.0), px(200.0)),
        false,
        now
    ));
}

#[test]
fn as_sm_02_middle_release_toggle_vs_hold_with_2d_euclidean_distance() {
    let t0 = Instant::now();
    let (src, _) = mock_source(400.0, 1000.0, 100.0);

    // 短押し（100 ms、移動 4 px）-> Toggled へ遷移
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    ctrl.on_mouse_move(
        point(px(103.0), px(202.0)),
        Some(MouseButton::Middle),
        t0 + Duration::from_millis(50),
    );
    assert!(ctrl.on_middle_up(t0 + Duration::from_millis(100)));
    assert_eq!(ctrl.phase(), AutoScrollPhase::Toggled);

    // 斜め 2D ユークリッド距離（dx=6, dy=6 -> 8.485 px >= 8 px）で短時間解放 -> ホールド終了
    let mut ctrl2 = AutoScrollController::new();
    assert!(ctrl2.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    ctrl2.on_mouse_move(
        point(px(106.0), px(206.0)),
        Some(MouseButton::Middle),
        t0 + Duration::from_millis(30),
    );
    assert!(ctrl2.on_middle_up(t0 + Duration::from_millis(80)));
    assert_eq!(ctrl2.phase(), AutoScrollPhase::Idle);

    // 時間閾値（220 ms 以上、移動 0 px）-> ホールド終了
    let mut ctrl3 = AutoScrollController::new();
    assert!(ctrl3.start(
        ScrollTargetKey::FeedList,
        src,
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    assert!(ctrl3.on_middle_up(t0 + Duration::from_millis(220)));
    assert_eq!(ctrl3.phase(), AutoScrollPhase::Idle);
}

#[test]
fn as_sm_03_zero_idle_wake_in_deadzone_and_edge_resume_without_dt_spike() {
    let t0 = Instant::now();
    let (src, cell) = mock_source(400.0, 200.0, 100.0);
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::ChatPopup,
        src,
        point(px(200.0), px(200.0)),
        false,
        t0
    ));
    // 開始直後は frame_scheduled == false
    assert!(!ctrl.frame_scheduled());

    // 不感帯内（dy = 10 px）の移動では一切フレーム予約しない
    assert_eq!(
        ctrl.on_mouse_move(
            point(px(200.0), px(210.0)),
            Some(MouseButton::Middle),
            t0 + Duration::from_millis(16),
        ),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: None,
            needs_refresh: false,
        }
    );
    assert!(!ctrl.frame_scheduled());

    // 不感帯外（dy = 42 px -> d = 30 px -> v = 1155 px/s）へ移動すると 1 回だけ予約
    let t1 = t0 + Duration::from_millis(100);
    let first_id =
        match ctrl.on_mouse_move(point(px(200.0), px(242.0)), Some(MouseButton::Middle), t1) {
            AutoScrollMoveOutcome::Active {
                schedule_session_id: Some(id),
                needs_refresh: true,
            } => id,
            other => panic!("expected frame schedule, got {other:?}"),
        };
    assert!(ctrl.frame_scheduled());
    // 予約済み中の連続移動では二重予約しない
    assert_eq!(
        ctrl.on_mouse_move(
            point(px(200.0), px(245.0)),
            Some(MouseButton::Middle),
            t1 + Duration::from_millis(2),
        ),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: None,
            needs_refresh: false,
        }
    );

    // 1 フレーム進行 -> スクロール更新され継続
    let t2 = t1 + Duration::from_millis(16);
    assert_eq!(
        ctrl.step_frame_for(first_id, t2),
        AutoScrollTickOutcome::ScrolledContinue
    );
    assert!(cell.borrow().scroll_top > 100.0);
    assert!(ctrl.frame_scheduled());

    // 不感帯内へ戻ると次ステップで完全静止（frame_scheduled == false）
    let t3 = t2 + Duration::from_millis(16);
    assert_eq!(
        ctrl.on_mouse_move(point(px(200.0), px(204.0)), Some(MouseButton::Middle), t3,),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: None,
            needs_refresh: true,
        }
    );
    assert_eq!(
        ctrl.step_frame_for(first_id, t3),
        AutoScrollTickOutcome::StoppedIdle
    );
    assert!(!ctrl.frame_scheduled());

    // 長時間（10 秒）静止した後に再開しても last_tick_at が再初期化されるため dt スパイクしない
    let before = cell.borrow().scroll_top;
    let t4 = t3 + Duration::from_secs(10);
    assert!(matches!(
        ctrl.on_mouse_move(point(px(200.0), px(232.0)), Some(MouseButton::Middle), t4,),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: Some(_),
            ..
        }
    )); // d=20 -> v=700 px/s
    let t5 = t4 + Duration::from_millis(16);
    assert_eq!(ctrl.step_frame(t5), AutoScrollTickOutcome::ScrolledContinue);
    let delta = cell.borrow().scroll_top - before;
    assert!(
        delta > 5.0 && delta < 20.0,
        "16ms 相当の増分に収まること: delta={delta}"
    );
}

#[test]
fn as_sm_04_stops_at_bottom_and_resumes_when_reversing_and_cancels_on_unavailable() {
    let t0 = Instant::now();
    let (src, cell) = mock_source(400.0, 200.0, 200.0);
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::EmbeddedChat(1),
        src,
        point(px(150.0), px(150.0)),
        false,
        t0
    ));

    // 既に下端到達済みで下方向へ動かしても予約しない
    assert!(matches!(
        ctrl.on_mouse_move(
            point(px(150.0), px(210.0)),
            Some(MouseButton::Middle),
            t0 + Duration::from_millis(16),
        ),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: None,
            ..
        }
    ));
    assert!(!ctrl.frame_scheduled());

    // 上方向（dy = -42 px）へ反転すると再開する
    let t1 = t0 + Duration::from_millis(32);
    assert!(matches!(
        ctrl.on_mouse_move(point(px(150.0), px(108.0)), Some(MouseButton::Middle), t1,),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: Some(_),
            ..
        }
    ));
    assert!(ctrl.frame_scheduled());
    assert_eq!(
        ctrl.step_frame(t1 + Duration::from_millis(16)),
        AutoScrollTickOutcome::ScrolledContinue
    );
    assert!(cell.borrow().scroll_top < 200.0);

    // snapshot() == None になったらセッション自体を強制解除
    cell.borrow_mut().available = false;
    assert_eq!(
        ctrl.step_frame(t1 + Duration::from_millis(32)),
        AutoScrollTickOutcome::CancelledUnavailable
    );
    assert!(!ctrl.is_active());
}

#[test]
fn as_sm_05_clamp_anchor_center_stays_inside_window_margin() {
    let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(300.0), px(200.0)));
    assert_eq!(
        clamp_anchor_center(point(px(0.0), px(0.0)), bounds),
        (22.0, 32.0)
    );
    assert_eq!(
        clamp_anchor_center(point(px(500.0), px(500.0)), bounds),
        (298.0, 208.0)
    );
    assert_eq!(
        clamp_anchor_center(point(px(150.0), px(120.0)), bounds),
        (150.0, 120.0)
    );
}

#[test]
fn as_sm_06_sub_threshold_tiny_velocity_stops_idle_instead_of_busy_looping() {
    let t0 = Instant::now();
    let (src, _cell) = mock_source(400.0, 1000.0, 500.0);
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src,
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    // 通常速度でループを起動する
    let t1 = t0 + Duration::from_millis(16);
    assert!(matches!(
        ctrl.on_mouse_move(point(px(100.0), px(250.0)), Some(MouseButton::Middle), t1,),
        AutoScrollMoveOutcome::Active {
            schedule_session_id: Some(_),
            ..
        }
    ));
    assert!(ctrl.frame_scheduled());

    // 不感帯直外（d = 0.005 px -> v = 0.14 px/s -> 50ms でも 0.007 < 0.01 px）へ移動
    let t2 = t1 + Duration::from_millis(16);
    let _ = ctrl.on_mouse_move(point(px(100.0), px(212.005)), Some(MouseButton::Middle), t2);
    // PendingContinue で無限 VSync 回転せず StoppedIdle で完全停止すること
    assert_eq!(
        ctrl.step_frame(t2 + Duration::from_millis(16)),
        AutoScrollTickOutcome::StoppedIdle
    );
    assert!(!ctrl.frame_scheduled());
}

#[test]
fn as_sm_07_stale_session_frame_callback_ignored_after_same_frame_restart() {
    let t0 = Instant::now();
    let (src, cell) = mock_source(400.0, 1000.0, 500.0);
    let mut ctrl = AutoScrollController::new();

    // セッション 1 開始・フレーム予約
    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    let stale_id = match ctrl.on_mouse_move(
        point(px(100.0), px(260.0)),
        Some(MouseButton::Middle),
        t0 + Duration::from_millis(5),
    ) {
        AutoScrollMoveOutcome::Active {
            schedule_session_id: Some(id),
            ..
        } => id,
        other => panic!("expected session 1 schedule, got {other:?}"),
    };

    // 同一フレーム内で解除→セッション 2 開始・フレーム予約
    assert!(ctrl.cancel());
    assert!(ctrl.start(
        ScrollTargetKey::SearchList,
        src,
        point(px(100.0), px(200.0)),
        false,
        t0 + Duration::from_millis(6)
    ));
    let fresh_id = match ctrl.on_mouse_move(
        point(px(100.0), px(260.0)),
        Some(MouseButton::Middle),
        t0 + Duration::from_millis(7),
    ) {
        AutoScrollMoveOutcome::Active {
            schedule_session_id: Some(id),
            ..
        } => id,
        other => panic!("expected session 2 schedule, got {other:?}"),
    };
    assert_ne!(stale_id, fresh_id);

    // 旧セッションの予約コールバックが到着しても無視され、現行セッションの frame_scheduled も壊さない
    let before = cell.borrow().scroll_top;
    assert_eq!(
        ctrl.step_frame_for(stale_id, t0 + Duration::from_millis(16)),
        AutoScrollTickOutcome::Inactive
    );
    assert_eq!(cell.borrow().scroll_top, before);
    assert!(ctrl.frame_scheduled());

    // 現行セッションのコールバックのみ正常に 1 回進行する
    assert_eq!(
        ctrl.step_frame_for(fresh_id, t0 + Duration::from_millis(23)),
        AutoScrollTickOutcome::ScrolledContinue
    );
    assert!(cell.borrow().scroll_top > before);
}

#[test]
fn as_sm_08_idle_session_cancels_when_source_becomes_unavailable() {
    let t0 = Instant::now();
    let (src, cell) = mock_source(400.0, 1000.0, 0.0);
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::MainScroll,
        src,
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    assert!(ctrl.on_middle_up(t0 + Duration::from_millis(50)));
    assert_eq!(ctrl.phase(), AutoScrollPhase::Toggled);
    assert!(!ctrl.frame_scheduled());

    // 静止中にリスト縮小で snapshot() == None -> paint 検証または移動で確実に解除される
    cell.borrow_mut().available = false;
    assert!(ctrl.validate_source_or_cancel());
    assert!(!ctrl.is_active());

    // 再開後に on_mouse_move 側でも同様に解除されることを確認
    cell.borrow_mut().available = true;
    let (src2, cell2) = mock_source(400.0, 1000.0, 0.0);
    assert!(ctrl.start(
        ScrollTargetKey::MainScroll,
        src2,
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    assert!(ctrl.on_middle_up(t0 + Duration::from_millis(50)));
    cell2.borrow_mut().available = false;
    assert_eq!(
        ctrl.on_mouse_move(
            point(px(100.0), px(205.0)),
            None,
            t0 + Duration::from_millis(80),
        ),
        AutoScrollMoveOutcome::Cancelled
    );
    assert!(!ctrl.is_active());
}

#[test]
fn as_sm_09_outside_window_middle_release_detected_on_mouse_move() {
    let t0 = Instant::now();
    let (src, _) = mock_source(400.0, 1000.0, 100.0);

    // ホールドでドラッグ後にウィンドウ外で中ボタンを離して戻ってきた場合 -> 終了
    let mut ctrl = AutoScrollController::new();
    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    let _ = ctrl.on_mouse_move(
        point(px(100.0), px(230.0)),
        Some(MouseButton::Middle),
        t0 + Duration::from_millis(50),
    );
    assert_eq!(
        ctrl.on_mouse_move(
            point(px(100.0), px(235.0)),
            None,
            t0 + Duration::from_millis(120),
        ),
        AutoScrollMoveOutcome::Cancelled
    );
    assert!(!ctrl.is_active());

    // 短時間・微小移動で同一フレーム解放が漏れた場合 -> 最初の移動で Toggled へ遷移
    let mut ctrl2 = AutoScrollController::new();
    assert!(ctrl2.start(
        ScrollTargetKey::FeedList,
        src,
        point(px(100.0), px(200.0)),
        false,
        t0
    ));
    let outcome = ctrl2.on_mouse_move(
        point(px(101.0), px(201.0)),
        None,
        t0 + Duration::from_millis(20),
    );
    assert!(matches!(
        outcome,
        AutoScrollMoveOutcome::Active {
            needs_refresh: true,
            ..
        }
    ));
    assert_eq!(ctrl2.phase(), AutoScrollPhase::Toggled);
}

#[test]
fn sb_state_01_reset_interaction_clears_drag_and_hover() {
    let mut state = ScrollbarState::new();
    assert!(!state.reset_interaction());

    assert!(state.set_hovered(true));
    state.begin_drag(12.0);
    assert!(state.is_hovered());
    assert!(state.is_dragging());

    assert!(state.reset_interaction());
    assert!(!state.is_hovered());
    assert!(!state.is_dragging());
    assert!(!state.reset_interaction());
}

#[test]
fn as_sm_10_start_blocked_by_overlay_does_not_mutate_session_id() {
    let mut ctrl = AutoScrollController::new();
    let (src, _data) = mock_source(300.0, 1000.0, 100.0);
    let t0 = Instant::now();
    let initial_next_id = ctrl.next_session_id;

    assert!(!ctrl.start(
        ScrollTargetKey::FeedList,
        src.clone(),
        point(px(200.0), px(200.0)),
        true,
        t0,
    ));
    assert!(!ctrl.is_active());
    assert!(!ctrl.frame_scheduled());
    assert_eq!(ctrl.next_session_id, initial_next_id);

    assert!(ctrl.start(
        ScrollTargetKey::FeedList,
        src,
        point(px(200.0), px(200.0)),
        false,
        t0,
    ));
    assert!(ctrl.is_active());
    assert_eq!(
        ctrl.session.as_ref().map(|s| s.session_id),
        Some(initial_next_id)
    );
}

/// SB-LIST-01: 非スクロール化時の `reset_scrollbar_on_unavailable` が `ListState` の
/// スクロールバードラッグ高さ凍結（`is_scrollbar_dragging`）を確実に解除する。
#[test]
fn sb_list_01_reset_on_unavailable_ends_list_drag() {
    let list_state = gpui::ListState::new(10, gpui::ListAlignment::Top, px(200.0));
    let source = ScrollbarSource::List(list_state.clone());
    let mut sb_state = ScrollbarState::new();
    sb_state.begin_drag(4.0);
    source.scrollbar_drag_started();
    assert!(sb_state.is_dragging());
    assert!(list_state.is_scrollbar_dragging());

    super::overlay::reset_scrollbar_on_unavailable(&mut sb_state, &source, true, false);
    assert!(!sb_state.is_dragging());
    assert!(!list_state.is_scrollbar_dragging());
}

/// SB-LIST-02: `sync_binding` でドラッグ中に別 `ListState`・別 `ElementId`・別バリアントへ
/// 切り替わった際、旧 `ListState` の高さ凍結とドラッグ状態が確実に解放されること（#710）。
/// 同一 `id` かつ同一 `ListState` の再バインドではドラッグが継続すること。
#[test]
fn sb_list_02_sync_binding_releases_previous_list_drag_on_source_switch() {
    let theme = crate::theme::Theme::dark();
    let list_a = gpui::ListState::new(10, gpui::ListAlignment::Top, px(200.0));
    let list_b = gpui::ListState::new(10, gpui::ListAlignment::Top, px(200.0));
    let src_a = ScrollbarSource::List(list_a.clone());
    let src_b = ScrollbarSource::List(list_b.clone());
    let (mock, _) = mock_source(200.0, 600.0, 0.0);

    let mut view = VerticalScrollbarView::new();
    view.sync_binding("chat-sb", src_a.clone(), theme, None, None, None);
    assert!(super::overlay::start_scrollbar_drag(
        &mut view.state,
        &src_a,
        6.0
    ));
    assert!(view.is_dragging());
    assert!(list_a.is_scrollbar_dragging());

    // 同一 id + 同一 ListState の再バインドではドラッグ継続
    view.sync_binding("chat-sb", src_a.clone(), theme, None, None, None);
    assert!(view.is_dragging());
    assert!(list_a.is_scrollbar_dragging());

    // 同一 id でも未ドラッグの新規 ListState へ切り替わると旧 ListState を解放する
    view.sync_binding("chat-sb", src_b.clone(), theme, None, None, None);
    assert!(!view.is_dragging());
    assert!(!list_a.is_scrollbar_dragging());
    assert!(!list_b.is_scrollbar_dragging());

    // 別 id の ListState へ切り替わると（新側が別ドラッグ中でも）旧 ListState を解放する
    view.sync_binding("chat-sb", src_a.clone(), theme, None, None, None);
    assert!(super::overlay::start_scrollbar_drag(
        &mut view.state,
        &src_a,
        6.0
    ));
    list_b.scrollbar_drag_started();
    view.sync_binding("other-sb", src_b, theme, None, None, None);
    assert!(!view.is_dragging());
    assert!(!list_a.is_scrollbar_dragging());
    assert!(
        list_b.is_scrollbar_dragging(),
        "切り替え先 ListState のドラッグ状態には触れないこと"
    );
    list_b.scrollbar_drag_ended();

    // 同一 id でも別バリアント（Mock）へ切り替わると旧 ListState を解放する
    view.sync_binding("chat-sb", src_a.clone(), theme, None, None, None);
    assert!(super::overlay::start_scrollbar_drag(
        &mut view.state,
        &src_a,
        6.0
    ));
    view.sync_binding("chat-sb", mock, theme, None, None, None);
    assert!(!view.is_dragging());
    assert!(!list_a.is_scrollbar_dragging());
}

/// SB-LIST-03: `start_scrollbar_drag` は非有限 `grab_offset_y` で `begin_drag` が失敗した場合に
/// `ListState::scrollbar_drag_started()` を呼ばず、既にドラッグ中なら凍結も解放すること（#710）。
#[test]
fn sb_list_03_start_scrollbar_drag_guards_non_finite_offset() {
    let list_state = gpui::ListState::new(10, gpui::ListAlignment::Top, px(200.0));
    let source = ScrollbarSource::List(list_state.clone());
    let mut sb_state = ScrollbarState::new();

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(!super::overlay::start_scrollbar_drag(
            &mut sb_state,
            &source,
            bad
        ));
        assert!(!sb_state.is_dragging());
        assert!(!list_state.is_scrollbar_dragging());
    }

    assert!(super::overlay::start_scrollbar_drag(
        &mut sb_state,
        &source,
        8.0
    ));
    assert!(sb_state.is_dragging());
    assert!(list_state.is_scrollbar_dragging());

    assert!(!super::overlay::start_scrollbar_drag(
        &mut sb_state,
        &source,
        f32::NAN
    ));
    assert!(!sb_state.is_dragging());
    assert!(!list_state.is_scrollbar_dragging());
}
