use super::*;

#[test]
fn p6_geo_001_mpv_geometry_text_is_parsed() {
    assert_eq!(parse_geometry(""), Ok(None));
    assert_eq!(
        parse_geometry("480x270"),
        Ok(Some(GeometrySpec {
            width: 480,
            height: 270,
            x: None,
            y: None,
        }))
    );
    assert_eq!(
        parse_geometry("480x270-40+30"),
        Ok(Some(GeometrySpec {
            width: 480,
            height: 270,
            x: Some(-40),
            y: Some(30),
        }))
    );
    assert!(parse_geometry("0x270").is_err());
    assert!(parse_geometry("480x270+10").is_err());
    assert!(parse_geometry("garbage").is_err());
}

#[test]
fn p6_win_005_window_id_initialization_is_queued_for_observers() {
    let link = WindowPlaybackLink::new();
    link.set_window_id(42);
    assert_eq!(
        link.drain_window_notifications(),
        vec![("window-id", WindowPropertyValue::U64(42))]
    );
    assert!(link.drain_window_notifications().is_empty());
}

#[test]
fn slot_01_consume_due_frame_waits_before_take_and_refreshes_master_clock() {
    use std::cell::RefCell;

    let events = RefCell::new(Vec::new());
    let (taken, refreshed) = present::consume_due_frame_with_slot_wait(
        10.0,
        true,
        || events.borrow_mut().push("wait"),
        || {
            events.borrow_mut().push("refresh");
            10.064
        },
        |master| {
            events.borrow_mut().push("take");
            Some(master)
        },
    );
    assert_eq!(events.into_inner(), vec!["wait", "refresh", "take"]);
    assert!((refreshed - 10.064).abs() < 1e-9);
    assert_eq!(taken, Some(10.064));

    let skipped_events = RefCell::new(Vec::new());
    let (taken_skip, kept_master) = present::consume_due_frame_with_slot_wait(
        12.0,
        false,
        || skipped_events.borrow_mut().push("wait"),
        || {
            skipped_events.borrow_mut().push("refresh");
            99.0
        },
        |master| {
            skipped_events.borrow_mut().push("take");
            Some(master)
        },
    );
    assert_eq!(skipped_events.into_inner(), vec!["take"]);
    assert!((kept_master - 12.0).abs() < 1e-9);
    assert_eq!(taken_skip, Some(12.0));
}

#[test]
fn p6_win_007_ipc_update_discards_pending_os_mode_notification() {
    let link = WindowPlaybackLink::new();
    let revision = link.window_control_revision();
    assert!(link.sync_window_mode_if_revision(false, true, revision));
    link.set_maximized(false);
    assert!(
        link.drain_window_notifications().is_empty(),
        "IPC 更新時に古い OS 通知が残っていないこと"
    );
}

#[test]
fn p6_win_008_stale_revision_does_not_overwrite_ipc_mode_update() {
    let link = WindowPlaybackLink::new();
    let stale_revision = link.window_control_revision();
    link.set_maximized(true);
    assert!(!link.sync_window_mode_if_revision(false, false, stale_revision));
    assert!(link.window_control_state().maximized);
}

#[test]
fn p2_sync_002_video_only_fallback_clock_pauses_and_resumes() {
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_playback(None, None, 0.2, 1.0, 1);
    std::thread::sleep(Duration::from_millis(10));
    link.set_paused(true);
    let paused = link.fallback_seconds();
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(link.fallback_seconds(), paused);
    link.set_paused(false);
    std::thread::sleep(Duration::from_millis(5));
    let resumed = link.fallback_seconds();
    assert!(resumed >= paused, "paused={paused}, resumed={resumed}");
    assert!(resumed < paused + 0.2, "paused={paused}, resumed={resumed}");
}
#[test]
fn p9c_input_003_volume_events_coalesce_and_input_queue_is_bounded() {
    let link = WindowPlaybackLink::new();
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(0.5));
    link.push_input_event(WindowInputEvent::SilentFrameStep);
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.5));
    let events = link.drain_input_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], WindowInputEvent::AdjustVolumeTicks(2.0));
    assert_eq!(events[1], WindowInputEvent::SilentFrameStep);

    for _ in 0..(WINDOW_INPUT_QUEUE_CAPACITY + 20) {
        link.push_input_event(WindowInputEvent::SilentFrameBackStep);
    }
    assert_eq!(link.drain_input_events().len(), WINDOW_INPUT_QUEUE_CAPACITY);
}

#[test]
fn p9c_input_000_mouse_wheel_and_unmodified_keys_map_to_window_events() {
    assert_eq!(
        mouse_wheel_volume_ticks(MouseScrollDelta::LineDelta(0.0, 2.0)),
        2.0
    );
    assert_eq!(
        mouse_wheel_volume_ticks(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 60.0
        ))),
        2.0
    );
    assert_eq!(
        unmodified_frame_step_key(",", ModifiersState::empty()),
        Some(WindowInputEvent::SilentFrameBackStep)
    );
    assert_eq!(
        unmodified_frame_step_key(".", ModifiersState::empty()),
        Some(WindowInputEvent::SilentFrameStep)
    );
    assert_eq!(unmodified_frame_step_key(",", ModifiersState::SHIFT), None);
    assert_eq!(
        unmodified_frame_step_key("x", ModifiersState::empty()),
        None
    );
}

#[test]
fn p9d_window_001_paused_or_empty_queue_waits_without_timer_wakeup() {
    let now = Instant::now();
    let interval = 1.0 / 60.0;
    assert_eq!(
        window_wake_schedule(now, false, false, Some(1.0), 0.0, 1.0, interval),
        WindowWakeSchedule::Wait
    );
    assert_eq!(
        window_wake_schedule(now, true, false, None, 0.0, 1.0, interval),
        WindowWakeSchedule::Wait
    );
}

#[test]
fn p9d_window_002_playing_frame_deadline_and_step_frame_are_scheduled() {
    let now = Instant::now();
    let interval = 0.02;
    assert_eq!(
        window_wake_schedule(now, true, true, None, 0.0, 1.0, interval),
        WindowWakeSchedule::WakeAt(now)
    );
    // tolerance = 0.01s なので (0.21 - 0.01 - 0.0) / 2.0 = 0.10s
    assert_eq!(
        window_wake_schedule(now, true, false, Some(0.21), 0.0, 2.0, interval),
        WindowWakeSchedule::WakeAt(now + Duration::from_millis(100))
    );
}

#[test]
fn v41_pace_001_wake_schedule_matches_due_frame_tolerance_and_avoids_busy_spin() {
    let now = Instant::now();
    let interval = 1.0 / 60.0;
    let tol = due_frame_tolerance(interval);
    // select_due_frame が受理する境界内は即時再描画（0ms）になること
    assert_eq!(
        window_wake_schedule(now, true, false, Some(1.0), 1.0 - tol, 1.0, interval),
        WindowWakeSchedule::WakeAt(now)
    );
    // 境界より 0.1ms 手前は 0ms スピンせず最低 1ms 待機すること
    assert_eq!(
        window_wake_schedule(
            now,
            true,
            false,
            Some(1.0),
            1.0 - tol - 0.0001,
            1.0,
            interval
        ),
        WindowWakeSchedule::WakeAt(now + Duration::from_millis(1))
    );
    // 60fps で現在フレーム表示直後（next_pts = master + interval）は interval/2（約 8.33ms）で起床し、
    // WASAPI 10ms 刻みや OS 揺らぎがあっても次々フレームと同時消費しない余白を確保すること
    match window_wake_schedule(now, true, false, Some(interval), 0.0, 1.0, interval) {
        WindowWakeSchedule::WakeAt(deadline) => {
            let wait = deadline.duration_since(now);
            assert!(
                wait >= Duration::from_millis(8) && wait <= Duration::from_millis(9),
                "60fps の次フレーム起床間隔は 約 8.33ms のはず: {wait:?}"
            );
        }
        WindowWakeSchedule::Wait => panic!("再生中は WaitAt が返ること"),
    }
}

#[test]
fn pace_jump_01_wake_schedule_shortens_wait_for_pending_audio_jump_without_busy_spin() {
    use super::event_loop::window_wake_schedule_with_jump;

    let now = Instant::now();
    let interval = 1.0 / 60.0;
    // 1. +8.0s ジャンプ予約中（残音声 1.45s）は 9.44s ではなく 1.45s で起床する
    match window_wake_schedule_with_jump(
        now,
        true,
        false,
        Some(109.5),
        100.05,
        1.0,
        interval,
        Some((1.45, 8.0)),
    ) {
        WindowWakeSchedule::WakeAt(deadline) => {
            let wait = deadline.duration_since(now);
            assert!(
                wait >= Duration::from_millis(1440) && wait <= Duration::from_millis(1460),
                "ジャンプ境界消費直後（約 1.45s）に起床すること: {wait:?}"
            );
        }
        WindowWakeSchedule::Wait => panic!("再生中は WakeAt が返ること"),
    }
    // 2. ジャンプ後でも PTS がまだ先（110.5s）ならジャンプ後到着時刻（約 2.44s）で起床する
    match window_wake_schedule_with_jump(
        now,
        true,
        false,
        Some(110.5),
        100.05,
        1.0,
        interval,
        Some((1.45, 8.0)),
    ) {
        WindowWakeSchedule::WakeAt(deadline) => {
            let wait = deadline.duration_since(now);
            assert!(
                wait >= Duration::from_millis(2430) && wait <= Duration::from_millis(2460),
                "ジャンプ後到着時刻（約 2.44s）で起床すること: {wait:?}"
            );
        }
        WindowWakeSchedule::Wait => panic!("再生中は WakeAt が返ること"),
    }
    // 3. 倍速 scratch 先読み等で remaining_audio=0 になっても 0ms スピンせず min_wait を保つ
    match window_wake_schedule_with_jump(
        now,
        true,
        false,
        Some(108.0),
        100.05,
        2.0,
        interval,
        Some((0.0, 8.0)),
    ) {
        WindowWakeSchedule::WakeAt(deadline) => {
            let wait = deadline.duration_since(now);
            assert!(
                wait >= Duration::from_millis(8) && wait <= Duration::from_millis(9),
                "最小待機幅（interval/2 ≒ 8.33ms）を保つこと: {wait:?}"
            );
        }
        WindowWakeSchedule::Wait => panic!("再生中は WakeAt が返ること"),
    }
}

#[test]
fn p9d_window_003_window_notification_wakes_session_notifier() {
    let link = WindowPlaybackLink::new();
    let calls = Arc::new(AtomicU64::new(0));
    let counting = Arc::clone(&calls);
    link.set_session_notify(Some(Arc::new(move || {
        counting.fetch_add(1, Ordering::SeqCst);
    })));
    link.queue_window_notification("window-id", WindowPropertyValue::U64(1));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let revision = link.window_control_revision();
    assert!(link.sync_window_mode_if_revision(true, false, revision));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn p9d_window_005_generation_sync_discards_stale_frame() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
    let frame = TimedYuv420Frame::new(
        0.0,
        crate::model::Yuv420Frame::new_planar(
            2,
            2,
            8,
            1,
            1,
            false,
            vec![0; 4],
            vec![128; 1],
            vec![128; 1],
        ),
    );
    app.current_frame = Some(frame);
    app.surface_cleared = true;

    app.sync_current_frame_generation(7);

    assert_eq!(app.current_generation, Some(7));
    assert!(app.current_frame.is_none());
    assert!(!app.surface_cleared);
}

#[test]
fn p9d_window_004_fallback_clock_speed_is_used_for_frame_deadline() {
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_playback(None, None, 0.0, 1.0, 1);
    link.set_speed(2.0);
    assert_eq!(link.playback_speed(), 2.0);
}

#[test]
fn v42_pace_003_redundant_present_guard_frame_arrival_routing_and_paused_step() {
    // 予定起床由来かつ新規フレーム未到達かつ表示中フレームありのときのみ重複 Present を抑止する
    assert!(should_skip_redundant_present(true, false, true, false));
    // 新規フレーム到着・OS 再描画（scheduled_only=false）・フレーム未保持・クリア直後は描画を省略しない
    assert!(!should_skip_redundant_present(true, true, true, false));
    assert!(!should_skip_redundant_present(false, false, true, false));
    assert!(!should_skip_redundant_present(true, false, false, false));
    assert!(!should_skip_redundant_present(true, false, true, true));

    // 一時停止中でも step_pending は即時起床になること
    let now = Instant::now();
    assert_eq!(
        window_wake_schedule(now, false, true, None, 0.0, 1.0, 1.0 / 60.0),
        WindowWakeSchedule::WakeAt(now)
    );

    // フレーム到着通知は frame_wake_notify へ分離配送され、wake_notify の強制再描画を誘発しないこと
    let link = WindowPlaybackLink::new();
    let wake_calls = Arc::new(AtomicU64::new(0));
    let frame_calls = Arc::new(AtomicU64::new(0));
    let session_calls = Arc::new(AtomicU64::new(0));
    link.set_wake_notify(Some(Arc::new({
        let c = Arc::clone(&wake_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    link.set_frame_wake_notify(Some(Arc::new({
        let c = Arc::clone(&frame_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    link.set_session_notify(Some(Arc::new({
        let c = Arc::clone(&session_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));

    link.notify_frame_arrival();
    assert_eq!(wake_calls.load(Ordering::SeqCst), 0);
    assert_eq!(frame_calls.load(Ordering::SeqCst), 1);
    assert_eq!(session_calls.load(Ordering::SeqCst), 1);

    link.notify_wake();
    assert_eq!(wake_calls.load(Ordering::SeqCst), 1);
    assert_eq!(frame_calls.load(Ordering::SeqCst), 1);
    assert_eq!(session_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn v42_pace_005_unpresented_frame_and_hidden_step_drain_converge() {
    // Skipped / Failed / hidden ドレイン直後のように current_frame_presented == false のときは、
    // scheduled_only かつ新規フレーム未到達でも再提示をスキップしないこと。
    assert!(!should_skip_redundant_present(true, false, false, false));
    // 実際に SurfaceDrawResult::Presented 済みなら重複 Present をスキップすること。
    assert!(should_skip_redundant_present(true, false, true, false));

    // 非表示中の一時停止コマ送りドレインを模擬: step_frame 消費後は has_step_frame() == false
    // になり、window_wake_schedule が一時停止中 Wait へ収束すること。
    let shared = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
        crate::model::VideoParams {
            width: 2,
            height: 2,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        crate::hdr::VideoColorMetadata::default(),
        1024,
    );
    let step = TimedYuv420Frame::new(
        1.0,
        crate::model::Yuv420Frame::new_planar(
            2,
            2,
            8,
            1,
            1,
            false,
            vec![0; 4],
            vec![128; 1],
            vec![128; 1],
        ),
    );
    shared.present_step_frame(step);
    assert!(shared.has_step_frame());

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
    app.current_frame_presented = true;
    if let Some(frame) = shared.take_due_frame(0.0) {
        app.current_frame = Some(frame);
        app.current_frame_presented = false;
    }
    assert!(!app.current_frame_presented);
    assert!(!shared.has_step_frame());
    assert_eq!(
        window_wake_schedule(
            Instant::now(),
            false,
            shared.has_step_frame(),
            shared.front_pts_seconds(),
            0.0,
            1.0,
            1.0 / 60.0
        ),
        WindowWakeSchedule::Wait
    );
}

#[test]
fn p11_hit_001_right_click_pause_suppression_and_slop() {
    let mut tracker = RightClickPauseTracker::default();

    // Zone 4 押下 -> 移動 3 px 以内で Zone 4 解放 -> TogglePause 発火
    tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
    assert!(tracker.on_release(HitZone::VideoCanvas, (203.0, 124.0), false));

    // 移動距離 > 5.0 px で抑止
    tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
    assert!(!tracker.on_release(HitZone::VideoCanvas, (206.0, 120.0), false));

    // タイトルバー (Zone 2 / Zone 3) 上での右クリックは抑止
    tracker.on_press(HitZone::TitleBarDrag, (100.0, 18.0), false);
    assert!(!tracker.on_release(HitZone::TitleBarDrag, (100.0, 18.0), false));
    tracker.on_press(
        HitZone::TitleBarButton(TitleBarButton::Close),
        (455.0, 18.0),
        false,
    );
    assert!(!tracker.on_release(
        HitZone::TitleBarButton(TitleBarButton::Close),
        (455.0, 18.0),
        false
    ));

    // 左ドラッグ実行中は抑止
    tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), true);
    assert!(!tracker.on_release(HitZone::VideoCanvas, (200.0, 120.0), true));
    tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
    assert!(!tracker.on_release(HitZone::VideoCanvas, (200.0, 120.0), true));

    // 一度 5 px 超へ離れてから元位置付近へ戻した場合も抑止されること
    tracker.on_press(HitZone::VideoCanvas, (200.0, 120.0), false);
    tracker.on_move((220.0, 120.0));
    tracker.on_move((201.0, 120.0));
    assert!(!tracker.on_release(HitZone::VideoCanvas, (201.0, 120.0), false));
}

#[test]
fn p11_aspect_001_eight_direction_dar_resize_anchor_clamp_and_reference_area_roundtrip() {
    let work = PixelRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    };
    let start = PixelRect {
        x: 200,
        y: 150,
        width: 640,
        height: 360,
    };
    let dar = 16.0 / 9.0;
    let start_right = start.x + start.width;
    let start_bottom = start.y + start.height;
    let start_cx = start.x as f64 + start.width as f64 * 0.5;
    let start_cy = start.y as f64 + start.height as f64 * 0.5;

    // 8 方向すべての対向辺・対向角不変性と DAR 固定を検証
    for (edge, delta) in [
        (ResizeEdge::East, (160, 0)),
        (ResizeEdge::West, (-160, 0)),
        (ResizeEdge::South, (0, 90)),
        (ResizeEdge::North, (0, -90)),
        (ResizeEdge::SouthEast, (160, 90)),
        (ResizeEdge::SouthWest, (-160, 90)),
        (ResizeEdge::NorthEast, (160, -90)),
        (ResizeEdge::NorthWest, (-160, -90)),
    ] {
        let next = compute_dar_resize_rect(
            edge,
            start,
            (0, 0),
            (500, 300),
            (500 + delta.0, 300 + delta.1),
            dar,
            1.0,
            work,
        );
        let actual_dar = next.width as f64 / next.height as f64;
        assert!(
            (actual_dar - dar).abs() < 0.02,
            "{edge:?} で DAR が維持されること: actual={actual_dar}, expected={dar}"
        );
        match edge {
            ResizeEdge::East => {
                assert_eq!(next.x, start.x);
                let cy = next.y as f64 + next.height as f64 * 0.5;
                assert!((cy - start_cy).abs() <= 1.0);
            }
            ResizeEdge::West => {
                assert_eq!(next.x + next.width, start_right);
                let cy = next.y as f64 + next.height as f64 * 0.5;
                assert!((cy - start_cy).abs() <= 1.0);
            }
            ResizeEdge::South => {
                assert_eq!(next.y, start.y);
                let cx = next.x as f64 + next.width as f64 * 0.5;
                assert!((cx - start_cx).abs() <= 1.0);
            }
            ResizeEdge::North => {
                assert_eq!(next.y + next.height, start_bottom);
                let cx = next.x as f64 + next.width as f64 * 0.5;
                assert!((cx - start_cx).abs() <= 1.0);
            }
            ResizeEdge::SouthEast => {
                assert_eq!((next.x, next.y), (start.x, start.y));
            }
            ResizeEdge::SouthWest => {
                assert_eq!((next.x + next.width, next.y), (start_right, start.y));
            }
            ResizeEdge::NorthEast => {
                assert_eq!((next.x, next.y + next.height), (start.x, start_bottom));
            }
            ResizeEdge::NorthWest => {
                assert_eq!(
                    (next.x + next.width, next.y + next.height),
                    (start_right, start_bottom)
                );
            }
        }
    }

    // 最小短辺クランプ (160 px @ 100% DPI -> 16:9 で高さ 160 px, 幅 284 px)
    let shrunk = compute_dar_resize_rect(
        ResizeEdge::SouthEast,
        start,
        (0, 0),
        (840, 510),
        (200, 150),
        dar,
        1.0,
        work,
    );
    assert_eq!(shrunk.height, 160);
    assert!((shrunk.width - 284).abs() <= 1);

    // --border=yes 相当の外枠差分 (16, 39) がクライアント比を壊さないこと
    let bordered = compute_dar_resize_rect(
        ResizeEdge::SouthEast,
        PixelRect {
            x: 100,
            y: 100,
            width: 640 + 16,
            height: 360 + 39,
        },
        (16, 39),
        (756, 499),
        (916, 589),
        dar,
        1.0,
        work,
    );
    let client_dar = (bordered.width - 16) as f64 / (bordered.height - 39) as f64;
    assert!((client_dar - dar).abs() < 0.02);

    // reference_area_px 基準での 16:9 -> 9:16 -> 16:9 往復一致
    let ref_area = 480.0 * 270.0;
    let (w1, h1) = compute_size_for_reference_area(ref_area, 16.0 / 9.0, 1.0, Some(work), (0, 0));
    let (w_vert, h_vert) =
        compute_size_for_reference_area(ref_area, 9.0 / 16.0, 1.0, Some(work), (0, 0));
    let (w2, h2) = compute_size_for_reference_area(ref_area, 16.0 / 9.0, 1.0, Some(work), (0, 0));
    assert_eq!((w1, h1), (480, 270));
    assert_eq!((w_vert, h_vert), (270, 480));
    assert_eq!((w2, h2), (480, 270));
}

#[test]
fn p11_move_001_proportional_anchor_same_dpi_and_cross_dpi_shrink() {
    // 同一 DPI での 1:1 追従
    let size = (480, 270);
    let grab_ratio = (120.0 / 480.0, 20.0 / 270.0);
    let p0 = compute_proportional_move_position((220, 120), grab_ratio, size);
    let p1 = compute_proportional_move_position((300, 155), grab_ratio, size);
    assert_eq!(p0, (100, 100));
    assert_eq!(p1, (180, 135));

    // 150% (720x405) -> 100% (480x270) 縮小時もカーソル相対掴み位置を維持する
    let ratio_mid = (0.5, 0.25);
    let cursor = (1000, 200);
    let pos_150 = compute_proportional_move_position(cursor, ratio_mid, (720, 405));
    let pos_100 = compute_proportional_move_position(cursor, ratio_mid, (480, 270));
    assert_eq!(pos_150, (640, 99));
    assert_eq!(pos_100, (760, 133));
    let rel_x_100 = (cursor.0 - pos_100.0) as f64 / 480.0;
    let rel_y_100 = (cursor.1 - pos_100.1) as f64 / 270.0;
    assert!((rel_x_100 - ratio_mid.0).abs() < 0.01);
    assert!((rel_y_100 - ratio_mid.1).abs() < 0.01);
}

#[test]
fn p11_aspect_002_non_windows_dar_correction_and_geometry_revision_reapply() {
    let work = PixelRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let dar = 16.0 / 9.0;

    // 水平辺ドラッグ（幅のみ変化）で幅基準に高さが追従し、元の幅へ戻されないこと
    let east_drag =
        compute_non_windows_dar_corrected_size(Some((480, 270)), (640, 270), dar, 1.0, Some(work));
    assert_eq!(east_drag, Some((640, 360)));

    // 垂直辺ドラッグ（高さのみ変化）で高さ基準に幅が追従すること
    let south_drag =
        compute_non_windows_dar_corrected_size(Some((480, 270)), (480, 360), dar, 1.0, Some(work));
    assert_eq!(south_drag, Some((640, 360)));

    // 既に DAR かつ上下限を満たす寸法は補正不要 (None)
    assert_eq!(
        compute_non_windows_dar_corrected_size(Some((480, 270)), (640, 360), dar, 1.0, Some(work)),
        None
    );

    // 最小短辺 (160 px) を下回る縮小はクランプされること
    let clamped_min =
        compute_non_windows_dar_corrected_size(Some((480, 270)), (100, 100), dar, 1.0, Some(work));
    assert_eq!(clamped_min, Some((284, 160)));

    // 同一 geometry 文字列の連続 set_geometry でも geometry_revision が増加し再整列 (Tile) が効くこと
    let link = WindowPlaybackLink::new();
    let rev0 = link.geometry_revision();
    link.set_geometry(Some("960x540+0+270".to_string()));
    let rev1 = link.geometry_revision();
    link.set_geometry(Some("960x540+0+270".to_string()));
    let rev2 = link.geometry_revision();
    assert!(rev1 > rev0 && rev2 > rev1);
}

#[test]
fn should_apply_window_level_reapplies_ontop_when_exiting_fullscreen() {
    // フルスクリーン解除時に ontop=true なら HWND_TOPMOST 脱落対策で再適用する
    assert!(should_apply_window_level(true, true, true));
    assert!(should_reapply_topmost_on_fullscreen_exit(true, true));
    // 通常時の変化なしは不要
    assert!(!should_apply_window_level(true, true, false));
    assert!(!should_reapply_topmost_on_fullscreen_exit(true, false));
    assert!(!should_apply_window_level(false, false, false));
    assert!(!should_reapply_topmost_on_fullscreen_exit(false, false));
    // フルスクリーン解除時でも ontop=false のままなら再適用不要
    assert!(!should_apply_window_level(false, false, true));
    assert!(!should_reapply_topmost_on_fullscreen_exit(false, true));
    // ontop の明示切替は常に適用する
    assert!(should_apply_window_level(false, true, false));
    assert!(should_apply_window_level(true, false, false));
    assert!(should_apply_window_level(true, false, true));
    assert!(should_apply_window_level(false, true, true));
}

#[test]
fn resolve_preferred_monitor_uses_current_at_runtime_and_configured_at_startup() {
    // 起動直後の初期配置は設定モニター (--screen) を優先する
    assert_eq!(
        resolve_preferred_monitor(false, Some("mon1"), Some("mon2"), Some("mon0")),
        Some("mon2")
    );
    assert_eq!(
        resolve_preferred_monitor(false, Some("mon1"), None, Some("mon0")),
        Some("mon1")
    );
    // 実行時操作（フルスクリーン切替・整列）は現在表示中モニターを優先する
    assert_eq!(
        resolve_preferred_monitor(true, Some("mon1"), Some("mon2"), Some("mon0")),
        Some("mon1")
    );
    // 現在モニターが取れない場合は設定モニター→先頭モニターへフォールバックする
    assert_eq!(
        resolve_preferred_monitor(true, None, Some("mon2"), Some("mon0")),
        Some("mon2")
    );
    assert_eq!(
        resolve_preferred_monitor(true, None, None, Some("mon0")),
        Some("mon0")
    );
    assert_eq!(
        resolve_preferred_monitor::<&str>(true, None, None, None),
        None
    );
}

#[test]
fn non_windows_resize_action_guards_mode_transition_programmatic_and_unloaded_dar() {
    // 1) プログラム側リサイズ（Some(actual) 同期返却含む）の期待寸法一致は reference_area_px を変えず消費
    assert_eq!(
        decide_non_windows_resize_action(Some((270, 480)), (270, 480), false, false, true),
        NonWindowsResizeAction::ConsumeProgrammatic
    );
    // モード遷移中であっても、期待したプログラム側復帰寸法に一致すれば消費して last_inner_size を同期する
    assert_eq!(
        decide_non_windows_resize_action(Some((270, 480)), (271, 480), false, true, true),
        NonWindowsResizeAction::ConsumeProgrammatic
    );
    // 2) OS/WM 主導の全画面・最大化やモード遷移中の中間 Resized は無視して reference_area_px を守る
    assert_eq!(
        decide_non_windows_resize_action(None, (1920, 1080), true, false, true),
        NonWindowsResizeAction::IgnoreModeTransition
    );
    assert_eq!(
        decide_non_windows_resize_action(Some((270, 480)), (480, 270), false, true, true),
        NonWindowsResizeAction::IgnoreModeTransition
    );
    // 3) 映像未ロード（DAR 未確定）時は非 16:9 初期 geometry を仮 16:9 へ強制変形しない
    assert_eq!(
        decide_non_windows_resize_action(None, (360, 640), false, false, false),
        NonWindowsResizeAction::RecordWithoutDarCorrection
    );
    // 4) 通常時のユーザー手動リサイズのみ DAR 補正＋reference_area_px 更新へ進む
    assert_eq!(
        decide_non_windows_resize_action(None, (640, 270), false, false, true),
        NonWindowsResizeAction::ApplyUserResize
    );
}

#[test]
fn hover_clear_after_geometry_change_handles_mode_and_bounds() {
    // モード遷移（フルスクリーン突入・解除）は押下中でなければ即クリア
    assert!(should_clear_hover_after_geometry_change(
        true,
        Some((460.0, 18.0)),
        (480.0, 270.0),
        false,
    ));
    // ボタン押下ホールド中はクリアしない
    assert!(!should_clear_hover_after_geometry_change(
        true,
        Some((460.0, 18.0)),
        (480.0, 270.0),
        true,
    ));
    // DAR 縮小で旧カーソルが新クライアント幅外へ出たらクリア
    assert!(should_clear_hover_after_geometry_change(
        false,
        Some((460.0, 18.0)),
        (270.0, 480.0),
        false,
    ));
    // DAR 縮小後も上端 36 px 帯内に残っていれば維持
    assert!(!should_clear_hover_after_geometry_change(
        false,
        Some((120.0, 18.0)),
        (270.0, 480.0),
        false,
    ));
}

#[test]
fn p12_drag_001_coalescer_batches_moves_skips_duplicates_and_tracks_dpi_size_changes() {
    let start_rect = PixelRect {
        x: 100,
        y: 200,
        width: 480,
        height: 270,
    };
    let mut coalescer = DragCoalescer::default();
    coalescer.start(Some(start_rect));

    // 1) 未保留かつ force=false では計算クロージャを呼ばず None を返す
    let mut calls = 0usize;
    assert_eq!(
        coalescer.take_update(false, || {
            calls += 1;
            Some(start_rect)
        }),
        None
    );
    assert_eq!(calls, 0);

    // 2) 初期矩形と同値なら SetWindowPos を再発行しない
    coalescer.mark_pending();
    assert_eq!(coalescer.take_update(false, || Some(start_rect)), None);

    // 3) 連続 mark_pending() を 1 回の take_update へコアレスし、2 回目は未保留でスキップ
    coalescer.mark_pending();
    coalescer.mark_pending();
    coalescer.mark_pending();
    let moved_rect = PixelRect {
        x: 140,
        y: 230,
        width: 480,
        height: 270,
    };
    assert_eq!(
        coalescer.take_update(false, || Some(moved_rect)),
        Some(moved_rect)
    );
    assert_eq!(coalescer.take_update(false, || Some(moved_rect)), None);

    // 4) 異 DPI 跨ぎ等で座標が同一でも幅高が変わった場合は同値扱いせず更新を返す
    coalescer.mark_pending();
    let dpi_resized_rect = PixelRect {
        x: 140,
        y: 230,
        width: 720,
        height: 405,
    };
    assert_eq!(
        coalescer.take_update(false, || Some(dpi_resized_rect)),
        Some(dpi_resized_rect)
    );

    // 5) Left Released 相当の force=true は未保留でも最新位置を取りこぼさず適用する
    let final_rect = PixelRect {
        x: 160,
        y: 250,
        width: 720,
        height: 405,
    };
    assert_eq!(
        coalescer.take_update(true, || Some(final_rect)),
        Some(final_rect)
    );
    // 同じ矩形の再 force は重複適用しない
    assert_eq!(coalescer.take_update(true, || Some(final_rect)), None);

    // 6) reset() で保留と直前矩形が初期化され、次ドラッグで旧最終矩形でも適用可能になる
    coalescer.mark_pending();
    coalescer.reset();
    assert_eq!(coalescer.take_update(false, || Some(final_rect)), None);
    coalescer.mark_pending();
    assert_eq!(
        coalescer.take_update(false, || Some(final_rect)),
        Some(final_rect)
    );
}

#[test]
fn p12_wait_001_nonblocking_waitable_decision_and_retry_schedule_merge() {
    let t0 = Instant::now();

    // 1) slot 取得成功時は即 Proceed
    assert_eq!(
        decide_resize_waitable_step(t0, true, Some(t0), None),
        ResizeWaitableDecision::Proceed
    );

    // 2) slot 未取得かつ経過 < 32 ms は 2 ms 後の deadline を設定して延期
    let first_deadline = t0 + RESIZE_RETRY_INTERVAL;
    assert_eq!(
        decide_resize_waitable_step(t0, false, Some(t0), None),
        ResizeWaitableDecision::Defer {
            next_deadline: first_deadline,
        }
    );

    // 3) 延期中の連続 WM_SIZE（1 ms 後）で既存の未期限切れ deadline を後ろ倒ししない（飢餓防止）
    let t_mid = t0 + Duration::from_millis(1);
    assert_eq!(
        decide_resize_waitable_step(t_mid, false, Some(t0), Some(first_deadline)),
        ResizeWaitableDecision::Defer {
            next_deadline: first_deadline,
        }
    );

    // 4) 既存 deadline に到達済み（<= now）かつ < 32 ms なら新しく now + 2 ms を設定する
    assert_eq!(
        decide_resize_waitable_step(first_deadline, false, Some(t0), Some(first_deadline)),
        ResizeWaitableDecision::Defer {
            next_deadline: first_deadline + RESIZE_RETRY_INTERVAL,
        }
    );

    // 5) 経過 >= 32 ms で上限フォールバック（Proceed）
    let t_fallback = t0 + RESIZE_WAITABLE_FALLBACK_MAX;
    assert_eq!(
        decide_resize_waitable_step(t_fallback, false, Some(t0), Some(first_deadline)),
        ResizeWaitableDecision::Proceed
    );

    // 6) about_to_wait 合流: hidden=true は期限到達済みでも再描画せずスケジュール不変
    assert_eq!(
        merge_resize_retry_schedule(
            first_deadline,
            true,
            WindowWakeSchedule::Wait,
            Some(first_deadline),
        ),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::Wait,
            remaining_deadline: Some(first_deadline),
            trigger_resize_redraw: false,
        }
    );

    // 7) !hidden かつ未到達: 一時停止中（Wait）を retry_at へ繰り上げる
    assert_eq!(
        merge_resize_retry_schedule(t0, false, WindowWakeSchedule::Wait, Some(first_deadline)),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(first_deadline),
            remaining_deadline: Some(first_deadline),
            trigger_resize_redraw: false,
        }
    );

    // 8) !hidden かつ未到達: 再生中（+10ms）は retry_at（+2ms）へ繰り上げ、
    //    既に提示期限到来のフレーム（now）や retry_at より早い起床（+1ms）でも
    //    waitable ビジー中の 0 ms request_redraw ビジースピンを防ぐため retry_at までクールダウンする
    assert_eq!(
        merge_resize_retry_schedule(
            t0,
            false,
            WindowWakeSchedule::WakeAt(t0 + Duration::from_millis(10)),
            Some(first_deadline),
        ),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(first_deadline),
            remaining_deadline: Some(first_deadline),
            trigger_resize_redraw: false,
        }
    );
    assert_eq!(
        merge_resize_retry_schedule(
            t0,
            false,
            WindowWakeSchedule::WakeAt(t0),
            Some(first_deadline),
        ),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(first_deadline),
            remaining_deadline: Some(first_deadline),
            trigger_resize_redraw: false,
        }
    );
    let earlier_frame = t0 + Duration::from_millis(1);
    assert_eq!(
        merge_resize_retry_schedule(
            t0,
            false,
            WindowWakeSchedule::WakeAt(earlier_frame),
            Some(first_deadline),
        ),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(first_deadline),
            remaining_deadline: Some(first_deadline),
            trigger_resize_redraw: false,
        }
    );

    // 9) !hidden かつ期限到達: deadline を消費して redraw を発火し、一時停止中なら即 Wait へ収束
    assert_eq!(
        merge_resize_retry_schedule(
            first_deadline,
            false,
            WindowWakeSchedule::Wait,
            Some(first_deadline),
        ),
        ResizeRetryScheduleMerge {
            schedule: WindowWakeSchedule::Wait,
            remaining_deadline: None,
            trigger_resize_redraw: true,
        }
    );
}

#[test]
fn overlay_auto_hide_schedule_separates_1ms_timer_and_converges_to_wait() {
    let t0 = Instant::now();
    let hide_at = t0 + OVERLAY_AUTO_HIDE_DELAY;

    // 1) 一時停止中（frame_or_resize == Wait）に 2.5s 後の自動非表示を設定:
    //    最終スケジュールは WakeAt(hide_at) になるが、frame_or_resize は Wait のまま（1ms タイマー非起動）
    let frame_schedule = WindowWakeSchedule::Wait;
    let m1 = merge_overlay_hide_schedule(t0, false, frame_schedule, Some(hide_at));
    assert_eq!(
        m1,
        OverlayHideScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(hide_at),
            remaining_deadline: Some(hide_at),
            expired: false,
        }
    );

    // 2) 2.5s 期限到達: expired = true、残期限 None、一時停止中なら即 Wait へ収束（M5 0.0 回/分維持）
    let m2 = merge_overlay_hide_schedule(hide_at, false, frame_schedule, Some(hide_at));
    assert_eq!(
        m2,
        OverlayHideScheduleMerge {
            schedule: WindowWakeSchedule::Wait,
            remaining_deadline: None,
            expired: true,
        }
    );

    // 3) バー上ホバー・ドラッグ中は hide_deadline == None のため即 Wait
    let m3 = merge_overlay_hide_schedule(t0, false, WindowWakeSchedule::Wait, None);
    assert_eq!(
        m3,
        OverlayHideScheduleMerge {
            schedule: WindowWakeSchedule::Wait,
            remaining_deadline: None,
            expired: false,
        }
    );

    // 4) 再生中（+16ms 次フレーム）と 2.5s 非表示期限の合流は早い方（+16ms）を採る
    let next_frame = t0 + Duration::from_millis(16);
    let m4 = merge_overlay_hide_schedule(
        t0,
        false,
        WindowWakeSchedule::WakeAt(next_frame),
        Some(hide_at),
    );
    assert_eq!(
        m4,
        OverlayHideScheduleMerge {
            schedule: WindowWakeSchedule::WakeAt(next_frame),
            remaining_deadline: Some(hide_at),
            expired: false,
        }
    );

    // 5) hidden == true（最小化・幅高 0）時は期限破棄かつ expired == false（再描画要求を発行しない）
    let m5 = merge_overlay_hide_schedule(hide_at, true, WindowWakeSchedule::Wait, Some(hide_at));
    assert_eq!(
        m5,
        OverlayHideScheduleMerge {
            schedule: WindowWakeSchedule::Wait,
            remaining_deadline: None,
            expired: false,
        }
    );

    // 6) カーソルアイコンと右クリック一時停止抑止（下部コントロールバー領域）
    assert_eq!(
        cursor_icon_for_hit(HitZone::ControlBarWidget(ControlWidget::PlayPause)),
        winit::window::CursorIcon::Pointer
    );
    assert_eq!(
        cursor_icon_for_hit(HitZone::ControlBarBackground),
        winit::window::CursorIcon::Default
    );
    let mut rclick = RightClickPauseTracker::default();
    rclick.on_press(HitZone::ControlBarBackground, (240.0, 240.0), false);
    assert!(!rclick.on_release(HitZone::ControlBarBackground, (240.0, 240.0), false));
    rclick.on_press(
        HitZone::ControlBarWidget(ControlWidget::Mute),
        (48.0, 240.0),
        false,
    );
    assert!(!rclick.on_release(
        HitZone::ControlBarWidget(ControlWidget::Mute),
        (48.0, 240.0),
        false,
    ));
}

#[test]
fn seek_release_dedup_pending_preview_and_cursor_left_while_pressed() {
    // 1) 同値解放時は二重 SeekAbsolute を抑止し、1ms 超の移動があれば確定送出する
    assert!(!should_emit_seek_on_release(Some(30.0), 30.0));
    assert!(!should_emit_seek_on_release(Some(30.0), 30.0005));
    assert!(should_emit_seek_on_release(Some(30.0), 30.2));
    assert!(should_emit_seek_on_release(None, 12.0));

    // 2) pending_seek_preview は notify_seek による seek_revision 更新まで目標秒を保持し、
    //    更新後は実再生位置へ自然復帰する
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_playback(None, None, 5.0, 120.0, 1);
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    let rev_before = link.seek_revision();
    app.pending_seek_preview = Some((42.0, rev_before));
    assert!((app.current_playback_position_seconds() - 42.0).abs() < 1e-6);

    link.notify_seek(42.0, 1);
    assert_ne!(link.seek_revision(), rev_before);
    assert!((app.current_playback_position_seconds() - 42.0).abs() < 0.5);

    // 3) ボタン押下中の handle_cursor_left でも last_cursor_logical とホバー状態はクリアされ、
    //    押下状態と可視性だけが維持されること（窓外解放での誤発火防止）
    app.overlay_visible = true;
    app.last_cursor_logical = Some((458.0, 18.0));
    app.pressed_button = Some(TitleBarButton::Close);
    app.hovered_button = Some(TitleBarButton::Close);
    app.hovered_control = Some(ControlWidget::Mute);
    app.hover_seek_preview = Some(super::overlay_sync::HoverSeekPreview {
        preview_ms: 10_000,
        x_px: 100,
        rel_x_px: Some(0),
    });
    app.handle_cursor_left();
    assert_eq!(app.last_cursor_logical, None);
    assert_eq!(app.hovered_button, None);
    assert_eq!(app.hovered_control, None);
    assert_eq!(app.hover_seek_preview, None);
    assert_eq!(app.pressed_button, Some(TitleBarButton::Close));
    assert!(app.overlay_visible);

    // 4) WindowPlaybackLink::set_paused は overlay_snapshot.pause と世代番号も同期する
    let snap_rev = link.overlay_snapshot_revision();
    link.set_paused(true);
    assert!(link.overlay_snapshot().pause);
    assert!(link.overlay_snapshot_revision() > snap_rev);
    link.set_paused(false);
    assert!(!link.overlay_snapshot().pause);
}

#[test]
fn p2_win_001_popover_auto_hide_suppression_rearm_and_wait_recovery() {
    use crate::model::SidSelection;
    use crate::overlay::{PopoverItemId, PopoverKind};

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(300.0);
        snap.sub_tracks = vec![
            OverlaySubTrack {
                id: 7,
                language: "日本語".to_string(),
                automatic: false,
            },
            OverlaySubTrack {
                id: 9,
                language: "English".to_string(),
                automatic: true,
            },
        ];
    });

    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    let size = (640.0, 360.0);
    app.overlay_visible = true;
    app.last_cursor_logical = Some((320.0, 180.0)); // VideoCanvas

    // 1) ポップオーバー展開中は自動非表示タイマーを抑止し ControlFlow::Wait を維持する
    app.navigate_popover(PopoverKind::Speed, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Speed));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert!(app.overlay_visible);
    assert!(app.overlay_hide_deadline.is_none());
    let wait_while_open =
        merge_overlay_hide_schedule(Instant::now(), false, WindowWakeSchedule::Wait, None);
    assert_eq!(wait_while_open.schedule, WindowWakeSchedule::Wait);
    assert!(!wait_while_open.expired);

    // 2) 別種ポップオーバー切替でスクロール位置が 0 へリセットされる
    app.popover_scroll_offset = 2;
    app.navigate_popover(PopoverKind::Subtitle, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Subtitle));
    assert_eq!(app.popover_scroll_offset, 0);

    // 3) 項目選択で WindowInputEvent::SetSid が送出され、閉鎖後に VideoCanvas 上なら
    //    自動非表示タイマーが再設定され、期限到達後に ControlFlow::Wait へ復帰する
    app.apply_popover_item_selection(PopoverItemId::SubtitleTrack(7), size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::SetSid(SidSelection::Track(7))]
    );
    let post_hit = app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert_eq!(post_hit, Some(HitZone::VideoCanvas));
    let deadline = app
        .overlay_hide_deadline
        .expect("閉鎖後に VideoCanvas 上なら自動非表示タイマーが再設定されること");

    let expired = merge_overlay_hide_schedule(
        deadline + Duration::from_millis(1),
        false,
        WindowWakeSchedule::Wait,
        Some(deadline),
    );
    assert!(expired.expired);
    assert_eq!(expired.remaining_deadline, None);
    assert_eq!(expired.schedule, WindowWakeSchedule::Wait);

    // 4) 速度項目選択で SetSpeed が送出される
    app.navigate_popover(PopoverKind::Speed, size);
    app.apply_popover_item_selection(PopoverItemId::Speed(150), size);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::SetSpeed(1.5)]
    );

    // 5) ポップオーバー外クリック閉鎖: VideoCanvas 上なら自動非表示タイマー再設定、
    //    ControlBarBackground 上ならタイマー抑止維持
    app.navigate_popover(PopoverKind::Speed, size);
    app.last_cursor_logical = Some((300.0, 180.0)); // VideoCanvas
    let outside_video = app.dismiss_popover_outside_click(size, 1.0, 640);
    assert_eq!(app.open_popover, None);
    assert_eq!(outside_video, Some(HitZone::VideoCanvas));
    assert!(app.overlay_hide_deadline.is_some());

    app.navigate_popover(PopoverKind::Speed, size);
    app.last_cursor_logical = Some((320.0, 340.0)); // ControlBarBackground
    let outside_bar = app.dismiss_popover_outside_click(size, 1.0, 640);
    assert_eq!(app.open_popover, None);
    assert_eq!(outside_bar, Some(HitZone::ControlBarBackground));
    assert!(app.overlay_hide_deadline.is_none());
}

#[test]
fn p2_win_002_popover_wheel_scroll_consumption_and_resize_auto_close() {
    use crate::overlay::PopoverKind;

    // 1) 端数蓄積スクロール: 整数 1 ノッチは即時移動、高分解能 0.125x8 は 8 回目で 1 行移動、方向反転で端数破棄
    let mut accum = 0.0;
    assert_eq!(accumulate_popover_wheel_scroll(0, 122, &mut accum, -1.0), 1);
    assert_eq!(accumulate_popover_wheel_scroll(1, 122, &mut accum, -5.0), 6);
    assert_eq!(
        accumulate_popover_wheel_scroll(120, 122, &mut accum, -10.0),
        122
    );
    assert_eq!(accum, 0.0);
    assert_eq!(accumulate_popover_wheel_scroll(3, 122, &mut accum, 10.0), 0);
    assert_eq!(accum, 0.0);
    assert_eq!(accumulate_popover_wheel_scroll(5, 0, &mut accum, -1.0), 0);

    let mut frac_offset = 0;
    let mut frac_accum = 0.0;
    for step in 0..7 {
        frac_offset = accumulate_popover_wheel_scroll(frac_offset, 122, &mut frac_accum, -0.125);
        assert_eq!(
            frac_offset, 0,
            "高分解能ホイール {step} 回目までは 1 行未満で暴走しないこと"
        );
    }
    frac_offset = accumulate_popover_wheel_scroll(frac_offset, 122, &mut frac_accum, -0.125);
    assert_eq!(frac_offset, 1, "8 回目で合計 -1.0 に達し 1 行進むこと");
    assert_eq!(frac_accum, 0.0);
    // 途中まで下方向蓄積後に上方向へ反転すると下方向端数を破棄して上方向蓄積へ切り替わる
    frac_offset = accumulate_popover_wheel_scroll(frac_offset, 122, &mut frac_accum, -0.5);
    assert_eq!(frac_offset, 1);
    frac_offset = accumulate_popover_wheel_scroll(frac_offset, 122, &mut frac_accum, 0.5);
    assert_eq!(frac_offset, 1);
    frac_offset = accumulate_popover_wheel_scroll(frac_offset, 122, &mut frac_accum, 0.5);
    assert_eq!(frac_offset, 0);

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(600.0);
        snap.sub_tracks = (1..=128)
            .map(|id| OverlaySubTrack {
                id,
                language: format!("Lang {id:03}"),
                automatic: false,
            })
            .collect();
    });

    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    let size = (640.0, 400.0);
    app.overlay_visible = true;
    app.navigate_popover(PopoverKind::Subtitle, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Subtitle));

    // 展開中かつポップオーバー内カーソル位置でのホイールはスクロールへ消費され、音量調整へ漏れない
    let keys_open = app.build_overlay_visual_keys(640, 400);
    let pop_key = keys_open
        .popover
        .expect("ポップオーバー展開中は PopoverVisualKey が生成されること");
    let inside_popover = (
        f64::from(pop_key.x_px) + f64::from(pop_key.width_px) * 0.5,
        f64::from(pop_key.y_px) + f64::from(pop_key.height_px) * 0.5,
    );
    app.last_cursor_logical = Some(inside_popover);
    app.handle_mouse_wheel_at_size(MouseScrollDelta::LineDelta(0.0, -3.0), Some(size));
    assert_eq!(app.popover_scroll_offset, 3);
    assert!(
        link.drain_input_events().is_empty(),
        "ポップオーバー内ホイールは AdjustVolumeTicks へ漏れないこと"
    );

    app.handle_mouse_wheel_at_size(MouseScrollDelta::LineDelta(0.0, 2.0), Some(size));
    assert_eq!(app.popover_scroll_offset, 1);
    assert!(link.drain_input_events().is_empty());

    // タッチパッド PixelDelta の微小連続入力（-10 px × 3 = -30 px = 1 行）で暴走しないこと
    app.handle_mouse_wheel_at_size(
        MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -10.0)),
        Some(size),
    );
    assert_eq!(app.popover_scroll_offset, 1);
    app.handle_mouse_wheel_at_size(
        MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -10.0)),
        Some(size),
    );
    assert_eq!(app.popover_scroll_offset, 1);
    app.handle_mouse_wheel_at_size(
        MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -10.0)),
        Some(size),
    );
    assert_eq!(app.popover_scroll_offset, 2);
    assert!(link.drain_input_events().is_empty());

    // ポップオーバー外の映像領域上ではホイールが MouseWheelTicks として送出される
    app.last_cursor_logical = Some((40.0, 180.0));
    app.handle_mouse_wheel_at_size(MouseScrollDelta::LineDelta(0.0, 1.0), Some(size));
    assert_eq!(app.popover_scroll_offset, 2);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::MouseWheelTicks(1.0)]
    );

    // 極狭幅 (< 116 px) リサイズで歯車アンカーボタン非表示 -> 自動閉鎖 & 自動非表示タイマー再評価
    app.validate_open_popover_for_size((110.0, 360.0), 1.0, 110);
    assert_eq!(app.open_popover, None);
    assert_eq!(app.popover_scroll_offset, 0);
    assert_eq!(app.popover_wheel_accum, 0.0);
    assert!(app.overlay_hide_deadline.is_some());
    assert!(app.build_overlay_visual_keys(110, 360).popover.is_none());

    // 狭高 (180 px, 3 行未満) では開けない・リサイズで自動閉鎖される
    app.navigate_popover(PopoverKind::Subtitle, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Subtitle));
    app.validate_open_popover_for_size((480.0, 180.0), 1.0, 480);
    assert_eq!(app.open_popover, None);

    app.navigate_popover(PopoverKind::Speed, (480.0, 180.0));
    assert_eq!(
        app.open_popover, None,
        "極小高 (180 px) ではポップオーバーが開いたまま残らないこと"
    );
}

#[test]
fn p2_win_003_popover_resize_passthrough_scale_factor_and_pending_resize_validation() {
    use crate::overlay::{PopoverItemId, PopoverKind};

    // 1) ポップオーバー展開中の Zone 1 リサイズ帯左押下は外クリック閉鎖へ吸収せずリサイズ開始経路へ通す
    for edge in [
        ResizeEdge::North,
        ResizeEdge::South,
        ResizeEdge::East,
        ResizeEdge::West,
        ResizeEdge::NorthEast,
        ResizeEdge::NorthWest,
        ResizeEdge::SouthEast,
        ResizeEdge::SouthWest,
    ] {
        assert_eq!(
            classify_left_press_while_popover_open(HitZone::Resize(edge)),
            PopoverLeftPressDecision::PassthroughResize
        );
    }
    assert_eq!(
        classify_left_press_while_popover_open(HitZone::PopoverItem(PopoverItemId::Speed(125))),
        PopoverLeftPressDecision::PressItem(PopoverItemId::Speed(125))
    );
    assert_eq!(
        classify_left_press_while_popover_open(HitZone::PopoverBackground),
        PopoverLeftPressDecision::ConsumeBackground
    );
    assert_eq!(
        classify_left_press_while_popover_open(HitZone::ControlBarWidget(
            ControlWidget::SettingsButton
        )),
        PopoverLeftPressDecision::PressAnchor(ControlWidget::SettingsButton)
    );
    for outside in [
        HitZone::VideoCanvas,
        HitZone::ControlBarBackground,
        HitZone::TitleBarDrag,
        HitZone::TitleBarButton(TitleBarButton::Close),
        HitZone::ControlBarWidget(ControlWidget::PlayPause),
    ] {
        assert_eq!(
            classify_left_press_while_popover_open(outside),
            PopoverLeftPressDecision::DismissOutside
        );
    }

    // 2) ScaleFactorChanged で物理寸法不変のまま論理寸法が縮小（480x360 @ 1.0 -> 240x180 @ 2.0）したとき、
    //    非描画の open_popover が残留せず自動閉鎖・タイマー再評価されること
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    app.overlay_visible = true;
    app.last_scale_factor = 1.0;
    app.pending_resize = Some((480, 360));
    app.last_cursor_logical = Some((120.0, 90.0)); // VideoCanvas
    app.navigate_popover(PopoverKind::Speed, (480.0, 360.0));
    assert_eq!(app.open_popover, Some(PopoverKind::Speed));
    assert_eq!(app.effective_overlay_pixel_dimensions(), Some((480, 360)));

    app.handle_scale_factor_changed(2.0);
    assert_eq!(app.open_popover, None);
    assert!(
        app.overlay_hide_deadline.is_some(),
        "ScaleFactorChanged による自動閉鎖後に VideoCanvas 上なら自動非表示タイマーが再設定されること"
    );
}

#[test]
fn i482_win_01_video_decode_error_warning_deduplicates_by_generation_and_message() {
    let mut last_logged: Option<(u64, String)> = None;

    // 同一 (generation, error) の連続発生は 1 回目のみ true、2 回目以降は false
    assert!(present::should_log_video_decode_error(
        &mut last_logged,
        1,
        Some("Invalid data found when processing input"),
    ));
    assert!(!present::should_log_video_decode_error(
        &mut last_logged,
        1,
        Some("Invalid data found when processing input"),
    ));

    // 同一世代でも別エラー文言に変われば再出力する
    assert!(present::should_log_video_decode_error(
        &mut last_logged,
        1,
        Some("decoder hardware failure"),
    ));
    assert!(!present::should_log_video_decode_error(
        &mut last_logged,
        1,
        Some("decoder hardware failure"),
    ));

    // 世代が進めば同一文言でも再出力する
    assert!(present::should_log_video_decode_error(
        &mut last_logged,
        2,
        Some("decoder hardware failure"),
    ));
    assert!(!present::should_log_video_decode_error(
        &mut last_logged,
        2,
        Some("decoder hardware failure"),
    ));

    // None でエラー解消後は再クリアされ、再発時は再び出力する
    assert!(!present::should_log_video_decode_error(
        &mut last_logged,
        2,
        None,
    ));
    assert!(last_logged.is_none());
    assert!(present::should_log_video_decode_error(
        &mut last_logged,
        2,
        Some("decoder hardware failure"),
    ));

    // PlayerWindowApp の世代切替でも重複抑止状態がリセットされる
    let mut app = PlayerWindowApp::new(Arc::new(WindowPlaybackLink::new()), "test".into(), None);
    app.sync_current_frame_generation(1);
    assert!(present::should_log_video_decode_error(
        &mut app.last_logged_video_error,
        1,
        Some("err"),
    ));
    assert!(app.last_logged_video_error.is_some());
    assert!(app.sync_current_frame_generation(2));
    assert!(app.last_logged_video_error.is_none());
}

#[test]
fn popover_scrollbar_right_strip_left_press_consumes_background_without_selecting_item() {
    // POP-HIT-03: スクロールバー付き字幕ポップオーバーの右端帯クリックは ConsumeBackground、左側は PressItem
    let win = (640.0, 400.0);
    let ctrl = compute_control_bar_layout(win, false, false).expect("ctrl");
    let tracks: Vec<OverlaySubTrack> = (1..=16)
        .map(|id| OverlaySubTrack {
            id,
            language: format!("lang-{id}"),
            automatic: false,
        })
        .collect();
    let sub_ids = crate::overlay::build_popover_item_ids(
        PopoverKind::Subtitle,
        &crate::overlay::PopoverData {
            lang: crate::model::OverlayLang::Ja,
            is_live: false,
            speed_centi: 100,
            sid: crate::model::SidSelection::No,
            sub_tracks: &tracks,
            audio_device: "auto",
            audio_devices: &[],
            audio_devices_rev: 0,
            audio_devices_loading: false,
            quality_options: &[],
            quality_options_rev: 0,
            loop_mode: crate::model::OverlayLoopMode::None,
            can_bookmark: false,
            can_chat_popout: false,
            ab_loop_a: None,
            ab_loop_b: None,
        },
    );
    let pop =
        crate::overlay::compute_popover_layout(PopoverKind::Subtitle, win, &ctrl, &sub_ids, 0)
            .expect("popover");
    let ctx = crate::overlay::HitTestContext {
        window_size_logical: win,
        overlay_visible: true,
        fullscreen: false,
        maximized: false,
        is_live: false,
        has_hour: false,
        popover: Some(&pop),
    };
    let row0_y = pop.items[0].rect.y + pop.items[0].rect.height * 0.5;

    let sb_hit =
        crate::overlay::hit_test_window_with_context((pop.rect.right() - 2.0, row0_y), &ctx);
    assert_eq!(sb_hit, HitZone::PopoverBackground);
    assert_eq!(
        classify_left_press_while_popover_open(sb_hit),
        PopoverLeftPressDecision::ConsumeBackground
    );

    let item_hit = crate::overlay::hit_test_window_with_context((pop.rect.x + 12.0, row0_y), &ctx);
    assert_eq!(
        item_hit,
        HitZone::PopoverItem(PopoverItemId::BackToSettings)
    );
    assert_eq!(
        classify_left_press_while_popover_open(item_hit),
        PopoverLeftPressDecision::PressItem(PopoverItemId::BackToSettings)
    );
}

#[test]
fn w2b_2_notify_frame_arrival_separates_session_wake_except_protected_conditions() {
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_window_mode(true);
    let frame_calls = Arc::new(AtomicU64::new(0));
    let session_calls = Arc::new(AtomicU64::new(0));
    link.set_frame_wake_notify(Some(Arc::new({
        let c = Arc::clone(&frame_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    link.set_session_notify(Some(Arc::new({
        let c = Arc::clone(&session_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));

    // 1. 初回フレーム到着（first_frame_pending=true）はセッションも起床させること。
    link.notify_frame_arrival();
    assert_eq!(frame_calls.load(Ordering::SeqCst), 1);
    assert_eq!(session_calls.load(Ordering::SeqCst), 1);

    // 2. 定常の窓モード再生中はフレーム到着してもセッションを起床させないこと（60Hz 起床分離）。
    link.notify_frame_arrival();
    link.notify_frame_arrival();
    assert_eq!(frame_calls.load(Ordering::SeqCst), 3);
    assert_eq!(session_calls.load(Ordering::SeqCst), 1);

    // 3. paused_for_cache=true のときはキャッシュ復帰のためセッションを即時起床させること。
    link.set_session_paused_for_cache(true);
    link.notify_frame_arrival();
    assert_eq!(frame_calls.load(Ordering::SeqCst), 4);
    assert_eq!(session_calls.load(Ordering::SeqCst), 2);
    link.set_session_paused_for_cache(false);

    // 4. ヘッドレス時の映像のみ再生（video_only_eof_wait）ではフレーム到着でセッションを起床させること。
    let video_shared = Arc::new(crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
        crate::model::VideoParams {
            width: 2,
            height: 2,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        crate::hdr::VideoColorMetadata::default(),
        1024,
    ));
    link.set_window_mode(false);
    link.set_playback(Some(Arc::clone(&video_shared)), None, 0.0, 1.0, 1);
    let baseline = session_calls.load(Ordering::SeqCst);
    // 1 回目（first_frame_pending=true）と 2 回目（video_only_eof_wait=true）の双方で起床する。
    link.notify_frame_arrival();
    link.notify_frame_arrival();
    assert_eq!(session_calls.load(Ordering::SeqCst), baseline + 2);
}

#[test]
fn sleep_01_playback_execution_state_transitions_and_raii_drop() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let calls = Rc::new(RefCell::new(Vec::<bool>::new()));
    let fail_next = Rc::new(RefCell::new(false));
    {
        let calls_ref = Rc::clone(&calls);
        let fail_ref = Rc::clone(&fail_next);
        let mut guard = PlaybackExecutionState::with_applier(move |keep_awake| {
            calls_ref.borrow_mut().push(keep_awake);
            if *fail_ref.borrow() {
                *fail_ref.borrow_mut() = false;
                false
            } else {
                true
            }
        });

        // 初期状態（アイドル）での false 指定は API を呼ばない。
        assert!(!guard.is_active());
        guard.set_active(false);
        assert!(calls.borrow().is_empty());

        // 再生開始 → 継続（重複抑止）→ 一時停止 → 再開 → キャッシュ待機 → 復帰 → EOF → 次動画。
        guard.set_active(true);
        guard.set_active(true);
        assert!(guard.is_active());
        guard.set_active(false);
        guard.set_active(false);
        assert!(!guard.is_active());
        guard.set_active(true);
        guard.set_active(false);
        guard.set_active(true);
        guard.set_active(false);
        guard.set_active(true);

        // 有効化失敗時は active=false を維持し次エッジで再試行できる。
        guard.set_active(false);
        *fail_next.borrow_mut() = true;
        guard.set_active(true);
        assert!(!guard.is_active());
        guard.set_active(true);
        assert!(guard.is_active());
        // スコープ終了（異常終了を含む Drop）で自動的に解除される。
    }
    assert_eq!(
        *calls.borrow(),
        vec![true, false, true, false, true, false, true, false, true, true, false]
    );
}

#[test]
fn sleep_02_should_keep_display_awake_truth_table() {
    for has_media in [false, true] {
        for paused in [false, true] {
            for paused_for_cache in [false, true] {
                for eof_reached in [false, true] {
                    let expected = has_media && !paused && !paused_for_cache && !eof_reached;
                    assert_eq!(
                        should_keep_display_awake(
                            has_media,
                            paused,
                            paused_for_cache,
                            eof_reached,
                        ),
                        expected,
                        "has_media={has_media}, paused={paused}, paused_for_cache={paused_for_cache}, eof_reached={eof_reached}"
                    );
                }
            }
        }
    }
}

#[test]
fn sleep_03_link_state_wake_notify_fires_only_on_value_edge() {
    let link = Arc::new(WindowPlaybackLink::new());
    let state_calls = Arc::new(AtomicU64::new(0));
    let wake_calls = Arc::new(AtomicU64::new(0));
    let session_calls = Arc::new(AtomicU64::new(0));
    link.set_state_wake_notify(Some(Arc::new({
        let c = Arc::clone(&state_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    link.set_wake_notify(Some(Arc::new({
        let c = Arc::clone(&wake_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    link.set_session_notify(Some(Arc::new({
        let c = Arc::clone(&session_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));

    // 同値（初期 false -> false）では起床しない。
    link.set_session_paused_for_cache(false);
    link.set_session_eof_reached(false);
    assert_eq!(state_calls.load(Ordering::SeqCst), 0);
    assert_eq!(wake_calls.load(Ordering::SeqCst), 0);
    assert_eq!(session_calls.load(Ordering::SeqCst), 0);

    // 変化エッジのみ state_wake_notify を呼び、wake_notify/session_notify は呼ばない。
    link.set_session_paused_for_cache(true);
    link.set_session_paused_for_cache(true);
    assert_eq!(state_calls.load(Ordering::SeqCst), 1);
    link.set_session_paused_for_cache(false);
    assert_eq!(state_calls.load(Ordering::SeqCst), 2);

    link.set_session_eof_reached(true);
    link.set_session_eof_reached(true);
    assert_eq!(state_calls.load(Ordering::SeqCst), 3);
    assert!(link.session_eof_reached());
    link.set_session_eof_reached(false);
    assert_eq!(state_calls.load(Ordering::SeqCst), 4);
    assert!(!link.session_eof_reached());

    assert_eq!(wake_calls.load(Ordering::SeqCst), 0);
    assert_eq!(session_calls.load(Ordering::SeqCst), 0);

    // set_playback / clear_playback は eof_reached を false にリセットする。
    link.set_session_eof_reached(true);
    assert!(link.session_eof_reached());
    link.clear_playback(1);
    assert!(!link.session_eof_reached());
}

#[test]
fn devlost_01_device_recovery_exponential_backoff_exhaustion_and_reset() {
    let mut state = DeviceRecoveryState::default();
    assert!(state.is_healthy());
    assert_eq!(state.next_retry_at(), None);
    assert_eq!(device_recovery_wake_override(&state), None);

    let t0 = Instant::now();
    let expected_delays = [
        DEVICE_RECOVERY_BASE_BACKOFF,
        Duration::from_millis(200),
        Duration::from_millis(400),
        Duration::from_millis(800),
        DEVICE_RECOVERY_MAX_BACKOFF,
    ];
    assert_eq!(expected_delays.len() as u32, DEVICE_RECOVERY_MAX_RETRIES);

    for (idx, expected_delay) in expected_delays.iter().enumerate() {
        let now = t0 + Duration::from_secs(idx as u64);
        let decision = state.record_failure(now, 1, format!("attempt {} failed", idx + 1));
        assert_eq!(
            decision,
            DeviceRecoveryDecision::RetryAt(now + *expected_delay),
            "失敗 {} 回目は {:?} バックオフとなること",
            idx + 1,
            expected_delay
        );
        assert_eq!(state.next_retry_at(), Some(now + *expected_delay));
        assert_eq!(
            device_recovery_wake_override(&state),
            Some(WindowWakeSchedule::WakeAt(now + *expected_delay))
        );
    }

    // 途中成功時は連続失敗回数が 0 へリセットされ、次の失敗は再び 100ms から始まる。
    state.record_success();
    assert!(state.is_healthy());
    assert_eq!(state.next_retry_at(), None);
    assert_eq!(device_recovery_wake_override(&state), None);

    for (idx, expected_delay) in expected_delays.iter().enumerate() {
        let now = t0 + Duration::from_secs(10 + idx as u64);
        assert_eq!(
            state.record_failure(now, 1, format!("second wave {}", idx + 1)),
            DeviceRecoveryDecision::RetryAt(now + *expected_delay)
        );
    }

    // 上限（初回 + 5 回リトライ = 6 回失敗）を超過すると Exhausted へ遷移し Wait へ収束する。
    let exhausted_at = t0 + Duration::from_secs(20);
    assert_eq!(
        state.record_failure(exhausted_at, 1, "final failure"),
        DeviceRecoveryDecision::Exhausted("final failure".to_string())
    );
    assert_eq!(state.next_retry_at(), None);
    assert_eq!(
        device_recovery_wake_override(&state),
        Some(WindowWakeSchedule::Wait)
    );
    // Exhausted 後の追加失敗も既存の Exhausted 理由を保持する。
    assert_eq!(
        state.record_failure(exhausted_at + Duration::from_secs(1), 1, "ignored"),
        DeviceRecoveryDecision::Exhausted("final failure".to_string())
    );
    // 同一世代またはメディアなし状態では再試行しないが、別世代の新規メディア開始時は再試行可能になる。
    assert!(!state.should_retry_after_exhausted(false, 2));
    assert!(!state.should_retry_after_exhausted(true, 1));
    assert!(state.should_retry_after_exhausted(true, 2));
    state.reset_for_new_session();
    assert!(state.is_healthy());
}

#[test]
fn devlost_02_device_recovery_exhaustion_sets_unavailable_and_render_failure_without_repaint() {
    let link = Arc::new(WindowPlaybackLink::new());
    let session_calls = Arc::new(AtomicU64::new(0));
    link.set_session_notify(Some(Arc::new({
        let c = Arc::clone(&session_calls);
        move || {
            c.fetch_add(1, Ordering::SeqCst);
        }
    })));
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    let base = Instant::now();

    // 1..=5 回目の失敗では PendingRetry（force_repaint=false、render_failure 未設定）。
    for idx in 0..DEVICE_RECOVERY_MAX_RETRIES {
        app.force_repaint = true;
        app.scheduled_frame_redraw = true;
        app.apply_device_recovery_failure(
            base + Duration::from_secs(u64::from(idx)),
            format!("DXGI_ERROR_DEVICE_REMOVED code=0x887A0005 try {idx}"),
        );
        assert!(!app.force_repaint);
        assert!(!app.scheduled_frame_redraw);
        assert!(link.render_failure().is_none());
        assert_eq!(session_calls.load(Ordering::SeqCst), 0);
    }

    // 6 回目（上限超過）で Exhausted へ遷移し、render_failure 通知・Wait 収束・`=` 非含有を確認。
    app.force_repaint = true;
    app.apply_device_recovery_failure(
        base + Duration::from_secs(10),
        "DXGI_ERROR_DEVICE_REMOVED code=0x887A0005".to_string(),
    );
    assert!(!app.force_repaint);
    assert!(!app.scheduled_frame_redraw);
    assert!(link.renderer().is_none());
    assert_eq!(
        device_recovery_wake_override(&app.device_recovery),
        Some(WindowWakeSchedule::Wait)
    );
    let failure = link
        .render_failure()
        .expect("上限超過時に render_failure が記録されること");
    assert_eq!(failure.stage, crate::model::StreamErrorStage::Render);
    assert!(
        failure.message.contains("stage: render"),
        "診断メッセージに stage: render が含まれること: {}",
        failure.message
    );
    assert!(
        !failure.message.contains('='),
        "診断メッセージに `=` を含めないこと: {}",
        failure.message
    );
    assert_eq!(session_calls.load(Ordering::SeqCst), 1);

    // first-write-wins: 追加呼び出しで上書きも再通知もしない。
    app.apply_device_recovery_failure(base + Duration::from_secs(11), "later error".to_string());
    assert_eq!(link.render_failure(), Some(failure));
    assert_eq!(session_calls.load(Ordering::SeqCst), 1);
}

#[cfg(windows)]
#[test]
fn devlost_03_wait_for_newer_renderer_wakes_on_new_generation_and_unavailable() {
    let link = Arc::new(WindowPlaybackLink::new());
    let old_renderer = Arc::new(GpuYuvRenderer::new_headless_warp().expect("old warp renderer"));
    let old_gen = old_renderer.device_generation();
    link.set_renderer_ready(Arc::clone(&old_renderer));

    // 旧世代のままだと待たされ、recovering 経由で新世代が公開されると即起床して新世代を返す。
    link.set_renderer_recovering();
    assert!(link.renderer().is_none());

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiter = std::thread::spawn({
        let link = Arc::clone(&link);
        let cancel = Arc::clone(&cancel);
        move || link.wait_for_newer_renderer(old_gen, Duration::from_secs(5), Some(&cancel))
    });

    // 待機スレッドが Condvar::wait_timeout に到達したことを決定論的に確定する。
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while link.renderer_waiter_count() == 0 && Instant::now() < wait_deadline {
        std::thread::yield_now();
    }
    assert_eq!(
        link.renderer_waiter_count(),
        1,
        "待機スレッドが Condvar 待機へ入った状態で新世代レンダラを公開すること"
    );

    let new_renderer = Arc::new(GpuYuvRenderer::new_headless_warp().expect("new warp renderer"));
    let new_gen = new_renderer.device_generation();
    assert!(new_gen > old_gen);
    link.set_renderer_ready(Arc::clone(&new_renderer));

    let acquired = waiter
        .join()
        .expect("waiter thread")
        .expect("新世代レンダラを取得できること");
    assert_eq!(acquired.device_generation(), new_gen);

    // Unavailable 遷移時は待機せず即時 None を返す。
    link.set_renderer_unavailable();
    assert!(link
        .wait_for_newer_renderer(new_gen, Duration::from_secs(5), Some(&cancel))
        .is_none());
}

#[test]
fn devlost_09_exhausted_clears_render_failure_on_playback_change_and_retries_next_generation() {
    let link = Arc::new(WindowPlaybackLink::new());
    let video_gen1 = Arc::new(crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
        crate::model::VideoParams {
            width: 16,
            height: 16,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        crate::hdr::VideoColorMetadata::default(),
        1024,
    ));
    link.set_playback(Some(Arc::clone(&video_gen1)), None, 0.0, 10.0, 1);

    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    let base = Instant::now();
    for idx in 0..=DEVICE_RECOVERY_MAX_RETRIES {
        app.apply_device_recovery_failure(
            base + Duration::from_secs(u64::from(idx)),
            format!("attempt {idx}"),
        );
    }
    assert!(link.render_failure().is_some());
    assert!(!app.device_recovery.should_retry_after_exhausted(true, 1));

    // 現行ストリーム終了（clear_playback）で古い render_failure が消費・消去され、
    // 次動画へ連鎖エラーを持ち越さないこと。
    link.clear_playback(1);
    assert!(link.render_failure().is_none());
    assert!(!app.device_recovery.should_retry_after_exhausted(false, 1));

    // 別世代（generation=2）の新規再生開始時は Exhausted から再試行可能となること。
    link.report_render_failure("[stage: render, reason: stale] stale".to_string());
    link.set_playback(Some(video_gen1), None, 0.0, 10.0, 2);
    assert!(
        link.render_failure().is_none(),
        "set_playback でも旧 render_failure がクリアされること"
    );
    assert!(app.device_recovery.should_retry_after_exhausted(true, 2));
    app.device_recovery.reset_for_new_session();
    assert!(app.is_device_recovery_healthy());
}

#[cfg(windows)]
#[test]
fn devlost_11_incompatible_gpu_frame_is_pruned_before_clear_surface_branch() {
    let renderer_old = GpuYuvRenderer::new_headless_warp().expect("old warp renderer");
    let renderer_new = Arc::new(GpuYuvRenderer::new_headless_warp().expect("new warp renderer"));
    let old_ctx = renderer_old.shared_device_context();
    let mut ring = crate::render::D3d11ZeroCopyRing::new(old_ctx.clone());
    let desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC {
        Width: 16,
        Height: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
        BindFlags: windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: `old_ctx.device()` は有効な D3D11 デバイス COM 参照、`desc` は有効な NV12 記述子であり、
    // 生成されたテクスチャの COM 所有権は `Option<ID3D11Texture2D>` へ受け取り Drop で解放される。
    unsafe {
        old_ctx
            .device()
            .CreateTexture2D(&desc, None, Some(&mut tex))
    }
    .expect("create nv12 tex");
    let tex = tex.expect("nv12 tex");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let stale_gpu = ring
        .copy_from_array_slice(&tex, 0, 16, 16, false, &cancel)
        .expect("ring copy")
        .expect("gpu frame");
    let stale_frame = TimedYuv420Frame::new(
        1.0,
        crate::model::Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, stale_gpu),
    );
    let cpu_frame = TimedYuv420Frame::new(
        2.0,
        crate::model::Yuv420Frame::new_planar(
            16,
            16,
            8,
            1,
            1,
            false,
            vec![16; 256],
            vec![128; 64],
            vec![128; 64],
        ),
    );

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
    app.renderer = Some(renderer_new);
    app.surface_cleared = false;
    app.current_frame_presented = true;

    // 新規取得した旧世代 GPU フレームは拒否され、current_frame へ格納されない。
    assert!(!app.accept_due_frame(stale_frame.clone()));
    assert!(app.current_frame.is_none());
    assert_eq!(app.last_consumed_seek_revision, None);

    // 既存 current_frame に旧世代 GPU フレームが残っていた場合は破棄され、
    // should_skip_redundant_present=false かつ current_frame=None で初回 clear_surface_once 経路へ合流する。
    app.current_frame = Some(stale_frame);
    app.current_frame_presented = true;
    app.prune_incompatible_current_frame();
    assert!(app.current_frame.is_none());
    assert!(!app.current_frame_presented);
    assert!(!should_skip_redundant_present(
        true,
        false,
        app.current_frame_presented,
        app.surface_cleared,
    ));

    // CPU フレームは新世代レンダラでも互換として受理される。
    assert!(app.accept_due_frame(cpu_frame));
    assert!(app.current_frame.is_some());
    assert!(!app.current_frame_presented);
    assert_eq!(
        app.last_consumed_seek_revision,
        Some(app.link.seek_revision())
    );
}

#[test]
fn smtc_link_updates_revision_and_notifies_state_wake_only_on_change() {
    let link = WindowPlaybackLink::new();
    let state_wakes = Arc::new(AtomicU64::new(0));
    let full_wakes = Arc::new(AtomicU64::new(0));

    let state_cb = Arc::clone(&state_wakes);
    link.set_state_wake_notify(Some(Arc::new(move || {
        state_cb.fetch_add(1, Ordering::AcqRel);
    })));
    let wake_cb = Arc::clone(&full_wakes);
    link.set_wake_notify(Some(Arc::new(move || {
        wake_cb.fetch_add(1, Ordering::AcqRel);
    })));

    assert_eq!(link.smtc_revision(), 0);
    assert!(link.smtc_state().enabled);

    // 既定値と同一の enabled=true 設定では起床しないこと。
    link.set_smtc_enabled(true);
    assert_eq!(link.smtc_revision(), 0);
    assert_eq!(state_wakes.load(Ordering::Acquire), 0);
    assert_eq!(full_wakes.load(Ordering::Acquire), 0);

    // 実変化時は smtc_revision と state_wake_notify のみ進み、wake_notify は呼ばれないこと。
    link.update_smtc_state(WindowSmtcPatch {
        title: Some(Some("Live Concert".to_string())),
        artist: Some(Some("Channel".to_string())),
        can_next: Some(true),
        can_previous: Some(false),
        enabled: Some(true),
    });
    assert_eq!(link.smtc_revision(), 1);
    assert_eq!(state_wakes.load(Ordering::Acquire), 1);
    assert_eq!(full_wakes.load(Ordering::Acquire), 0);

    // media_title 更新も変化時のみ media_title_revision を進めること。
    assert_eq!(link.media_title_revision(), 0);
    link.set_media_title(Some("Media A".to_string()));
    assert_eq!(link.media_title_revision(), 1);
    link.set_media_title(Some("Media A".to_string()));
    assert_eq!(link.media_title_revision(), 1);
}

#[test]
fn ovl_key_cache_01_window_control_flags_sync_all_write_paths() {
    let link = WindowPlaybackLink::new();
    let assert_matches_state = |ctx: &str| {
        let state = link.window_control_state();
        let flags = link.window_control_flags();
        assert_eq!(flags.fullscreen, state.fullscreen, "{ctx}: fullscreen");
        assert_eq!(flags.maximized, state.maximized, "{ctx}: maximized");
        assert_eq!(flags.ontop, state.ontop, "{ctx}: ontop");
        assert_eq!(flags.border, state.border, "{ctx}: border");
    };

    assert_matches_state("default");
    assert!(link.window_control_flags().ontop);

    link.configure_window_control(WindowControlState {
        fullscreen: true,
        maximized: false,
        ontop: false,
        border: true,
        geometry: Some("640x360".to_string()),
    });
    assert_matches_state("configure_window_control");

    link.set_fullscreen(false);
    assert_matches_state("set_fullscreen");

    link.set_maximized(true);
    assert_matches_state("set_maximized");

    link.set_ontop(true);
    assert_matches_state("set_ontop");

    link.set_fullscreen_from_ui(true);
    assert_matches_state("set_fullscreen_from_ui");

    link.set_ontop_from_ui(false);
    assert_matches_state("set_ontop_from_ui");

    link.set_border(false);
    assert_matches_state("set_border");

    let rev = link.window_control_revision();
    assert!(!link.sync_window_mode_if_revision(false, false, rev.wrapping_add(1)));
    assert_matches_state("sync_window_mode_if_revision mismatch");
    assert!(link.window_control_flags().fullscreen);
    assert!(link.window_control_flags().maximized);

    assert!(link.sync_window_mode_if_revision(false, false, rev));
    assert_matches_state("sync_window_mode_if_revision matched");
}

#[test]
fn ovl_key_cache_02_steady_frame_hits_stamp_cache_without_rebuild_or_ref_clone() {
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_media_title(Some("Steady Title".to_string()));
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(3600.0);
        snap.volume = 80.0;
        snap.sub_tracks = vec![OverlaySubTrack {
            id: 1,
            language: "ja".to_string(),
            automatic: false,
        }];
    });
    link.set_playback(None, None, 120.0, 3600.0, 1);

    let mut app = PlayerWindowApp::new(Arc::clone(&link), "fallback".to_string(), None);
    app.overlay_visible = true;
    app.open_popover = Some(PopoverKind::Subtitle);

    app.ensure_overlay_visual_keys(1280, 720);
    assert_eq!(app.overlay_key_build_count, 1);
    let initial_gen = app.cached_overlay_keys_gen;

    // 同一秒・同一 seek_fill_px・無関係フラグ（maximized / border）変更では再構築しない。
    link.set_playback(None, None, 120.05, 3600.0, 1);
    link.set_maximized(true);
    link.set_border(true);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_eq!(app.overlay_key_build_count, 1);
    assert_eq!(app.cached_overlay_keys_gen, initial_gen);

    // 3 種のキャッシュの ensure_rendered_ref がキー参照のまま再利用できること。
    let title_key = app.cached_overlay_keys.title_bar.as_ref().expect("title");
    let control_key = app
        .cached_overlay_keys
        .control_bar
        .as_ref()
        .expect("control");
    let popover_key = app.cached_overlay_keys.popover.as_ref().expect("popover");

    let rev1_t = app
        .overlay_cache
        .ensure_rendered_ref(title_key)
        .expect("title render")
        .revision;
    let rev2_t = app
        .overlay_cache
        .ensure_rendered_ref(title_key)
        .expect("title cached")
        .revision;
    assert_eq!(rev1_t, rev2_t);
    assert_eq!(app.overlay_cache.rasterize_count(), 1);

    let rev1_c = app
        .control_bar_cache
        .ensure_rendered_ref(control_key)
        .expect("control render")
        .revision;
    let rev2_c = app
        .control_bar_cache
        .ensure_rendered_ref(control_key)
        .expect("control cached")
        .revision;
    assert_eq!(rev1_c, rev2_c);
    assert_eq!(app.control_bar_cache.rasterize_count(), 1);

    let rev1_p = app
        .popover_cache
        .ensure_rendered_ref(popover_key)
        .expect("popover render")
        .revision;
    let rev2_p = app
        .popover_cache
        .ensure_rendered_ref(popover_key)
        .expect("popover cached")
        .revision;
    assert_eq!(rev1_p, rev2_p);
    assert_eq!(app.popover_cache.rasterize_count(), 1);
}

#[test]
fn ovl_key_cache_03_invalidation_on_seek_fill_scale_title_snapshot_and_hover() {
    let link = Arc::new(WindowPlaybackLink::new());
    link.set_media_title(Some("Title A".to_string()));
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(10.0);
        snap.volume = 100.0;
    });
    link.set_playback(None, None, 1.0, 10.0, 1);

    let mut app = PlayerWindowApp::new(Arc::clone(&link), "fallback".to_string(), None);
    app.overlay_visible = true;
    app.ensure_overlay_visual_keys(1280, 720);
    let mut prev_builds = app.overlay_key_build_count;
    let mut prev_gen = app.cached_overlay_keys_gen;
    let assert_rebuilt_and_changed =
        |app: &mut PlayerWindowApp, prev_builds: &mut u64, prev_gen: &mut u64, label: &str| {
            assert!(
                app.overlay_key_build_count > *prev_builds,
                "{label}: build_count should increase"
            );
            assert_ne!(
                app.cached_overlay_keys_gen, *prev_gen,
                "{label}: keys_gen should advance"
            );
            *prev_builds = app.overlay_key_build_count;
            *prev_gen = app.cached_overlay_keys_gen;
        };

    // 同一整数秒内でも seek_fill_px が変化すれば再構築・世代進行する。
    link.set_playback(None, None, 1.4, 10.0, 1);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "seek_fill_px");

    // scale_milli 変化。
    app.last_scale_factor = 1.5;
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "scale_milli");

    // media_title 変化。
    link.set_media_title(Some("Title B".to_string()));
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "media_title");

    // ontop / fullscreen フラグ変化。
    link.set_ontop(false);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "ontop");

    link.set_fullscreen(true);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "fullscreen");

    // hover 変化。
    app.hovered_control = Some(ControlWidget::PlayPause);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "hover");

    // 量子化後に同一となる snapshot 更新では keys_gen を進めない（M5 0.0 Hz 維持）。
    link.update_overlay_snapshot(|snap| {
        snap.volume = 100.1;
    });
    app.ensure_overlay_visual_keys(1280, 720);
    assert!(app.overlay_key_build_count > prev_builds);
    assert_eq!(app.cached_overlay_keys_gen, prev_gen);
    prev_builds = app.overlay_key_build_count;

    // is_live 切替（量子化後の視覚変化あり）は世代を進める。
    link.set_is_live(true);
    app.ensure_overlay_visual_keys(1280, 720);
    assert_rebuilt_and_changed(&mut app, &mut prev_builds, &mut prev_gen, "is_live");

    // 非表示時はデフォルトキーへ戻り世代を進める。
    app.overlay_visible = false;
    app.ensure_overlay_visual_keys(1280, 720);
    assert_ne!(app.cached_overlay_keys_gen, prev_gen);
    assert_eq!(app.cached_overlay_keys, OverlayFrameVisualKeys::default());
}

#[test]
fn cur_hide_01_should_hide_os_cursor_truth_table() {
    for focused in [false, true] {
        for hidden in [false, true] {
            for overlay_visible in [false, true] {
                for cursor_in_window in [false, true] {
                    for is_dragging in [false, true] {
                        for has_active_interaction in [false, true] {
                            for has_status_badge in [false, true] {
                                let expected = focused
                                    && !hidden
                                    && !overlay_visible
                                    && cursor_in_window
                                    && !is_dragging
                                    && !has_active_interaction
                                    && !has_status_badge;
                                assert_eq!(
                                    should_hide_os_cursor(
                                        focused,
                                        hidden,
                                        overlay_visible,
                                        cursor_in_window,
                                        is_dragging,
                                        has_active_interaction,
                                        has_status_badge,
                                    ),
                                    expected,
                                    "focused={focused} hidden={hidden} overlay={overlay_visible} in_win={cursor_in_window} drag={is_dragging} inter={has_active_interaction} badge={has_status_badge}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn cur_hide_02_clear_without_repaint_and_all_restore_paths() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "cursor-test".to_string(), None);

    // 1) clear_overlay_state_without_repaint() 単体では OS カーソルを非表示へ倒さない。
    assert!(app.cursor_visible);
    app.overlay_visible = true;
    app.last_cursor_logical = Some((200.0, 120.0));
    app.clear_overlay_state_without_repaint();
    assert!(!app.overlay_visible);
    assert!(app.cursor_visible);

    // 2) overlay_hide_deadline 満了時のみ条件充足で非表示になる。
    app.overlay_visible = true;
    app.last_cursor_logical = Some((200.0, 120.0));
    app.window_focused = true;
    app.hide_overlay_on_deadline_expired(false);
    assert!(!app.overlay_visible);
    assert!(!app.cursor_visible);

    // 3) handle_cursor_moved による復帰（window=None でも内部状態は即時復帰）。
    app.handle_cursor_moved(PhysicalPosition::new(100.0, 100.0));
    assert!(app.cursor_visible);

    // 4) handle_cursor_left による復帰。
    app.set_os_cursor_visible(false);
    app.handle_cursor_left();
    assert!(app.cursor_visible);

    // 5) Focused(false) および Focused(true) 分岐による復帰とフォーカス状態更新。
    app.set_os_cursor_visible(false);
    app.handle_window_focused(false);
    assert!(!app.window_focused);
    assert!(app.cursor_visible);
    app.set_os_cursor_visible(false);
    app.handle_window_focused(true);
    assert!(app.window_focused);
    assert!(app.cursor_visible);

    // 6) hidden 遷移による復帰。
    app.set_os_cursor_visible(false);
    app.handle_window_hidden_if_needed(true);
    assert!(app.cursor_visible);

    // 7) CloseRequested / Destroyed 共通後処理による復帰。
    app.set_os_cursor_visible(false);
    app.restore_cursor_and_release_interaction();
    assert!(app.cursor_visible);

    // 8) Drop 経由での復帰（drop 完了前に cursor_visible = true へ戻ること）。
    app.set_os_cursor_visible(false);
    drop(app);
}

#[test]
fn cur_hide_03_deadline_convergence_keeps_zero_hz_wait() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "cursor-wait".to_string(), None);
    let t0 = Instant::now();
    let deadline = t0 + OVERLAY_AUTO_HIDE_DELAY;
    app.overlay_visible = true;
    app.last_cursor_logical = Some((320.0, 180.0));
    app.overlay_hide_deadline = Some(deadline);

    let merged = merge_overlay_hide_schedule(
        deadline,
        false,
        WindowWakeSchedule::Wait,
        app.overlay_hide_deadline,
    );
    assert!(merged.expired);
    assert_eq!(merged.remaining_deadline, None);
    assert_eq!(merged.schedule, WindowWakeSchedule::Wait);
    app.overlay_hide_deadline = merged.remaining_deadline;
    app.hide_overlay_on_deadline_expired(false);
    assert!(!app.overlay_visible);
    assert!(!app.cursor_visible);

    // Focused(true) / Focused(false) 後も新規タイマーを作らず Wait (0.0 Hz) を維持する。
    app.handle_window_focused(false);
    assert!(app.cursor_visible);
    assert_eq!(app.overlay_hide_deadline, None);
    app.handle_window_focused(true);
    assert!(app.cursor_visible);
    assert_eq!(app.overlay_hide_deadline, None);
    let steady = merge_overlay_hide_schedule(
        t0,
        false,
        WindowWakeSchedule::Wait,
        app.overlay_hide_deadline,
    );
    assert_eq!(steady.schedule, WindowWakeSchedule::Wait);
    assert!(!steady.expired);
}

#[test]
fn status_badge_01_priority_order_error_reconnecting_buffering_none() {
    let cases = [
        (false, false, false, PlaybackStatusBadge::None),
        (false, false, true, PlaybackStatusBadge::Buffering),
        (false, true, false, PlaybackStatusBadge::Reconnecting),
        (false, true, true, PlaybackStatusBadge::Reconnecting),
        (true, false, false, PlaybackStatusBadge::Error),
        (true, false, true, PlaybackStatusBadge::Error),
        (true, true, false, PlaybackStatusBadge::Error),
        (true, true, true, PlaybackStatusBadge::Error),
    ];
    for (has_error, reconnecting, buffering, expected) in cases {
        assert_eq!(
            PlaybackStatusBadge::resolve(has_error, reconnecting, buffering),
            expected,
            "error={has_error} reconnecting={reconnecting} buffering={buffering}"
        );
    }
    assert_eq!(PlaybackStatusBadge::None.label(), None);
    assert!(PlaybackStatusBadge::Buffering.label().is_some());
    assert!(PlaybackStatusBadge::Reconnecting.label().is_some());
    assert!(PlaybackStatusBadge::Error.label().is_some());
}

#[test]
fn status_badge_02_link_bridge_flags_and_single_static_raster() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "badge-test".to_string(), None);
    let t0 = Instant::now();

    assert_eq!(
        app.sync_status_badge_for_test(t0),
        PlaybackStatusBadge::None
    );
    link.set_session_paused_for_cache(true);
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::Buffering);
    assert_eq!(
        app.sync_status_badge_for_test(t0),
        PlaybackStatusBadge::None
    );
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Buffering
    );
    link.set_session_reconnecting(true);
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Reconnecting
    );
    link.set_session_playback_error(true);
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Error
    );

    // clear_playback でセッション橋渡しフラグが一括クリアされること。
    link.clear_playback(1);
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::None
    );

    // render_failure も Error 優先へ反映され、set_playback でクリアされること。
    link.report_render_failure("render failed".to_string());
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Error
    );
    link.set_playback(None, None, 0.0, 60.0, 2);
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::None
    );

    // 状態変化時のみ 1 回だけ静的ラスタライズし、同一状態ではキャッシュ命中すること。
    let mut cache = ControlBarOverlayCache::new();
    let mut base_key = ControlBarVisualKey {
        surface_width: 640,
        surface_height: 360,
        bar_height_px: 64,
        scale_milli: 1000,
        paused: false,
        is_live: false,
        position_sec: 10,
        duration_sec: Some(120),
        seek_fill_px: 32,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 100,
        muted: false,
        lang: crate::model::OverlayLang::Ja,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: PlaybackStatusBadge::None,
    };
    let _ = cache.ensure_rendered(base_key.clone()).expect("none");
    assert_eq!(cache.static_rasterize_count(), 1);
    let _ = cache.ensure_rendered(base_key.clone()).expect("none hit");
    assert_eq!(cache.static_rasterize_count(), 1);

    for (idx, badge) in [
        PlaybackStatusBadge::Buffering,
        PlaybackStatusBadge::Reconnecting,
        PlaybackStatusBadge::Error,
        PlaybackStatusBadge::None,
    ]
    .into_iter()
    .enumerate()
    {
        base_key.status_badge = badge;
        let _ = cache.ensure_rendered(base_key.clone()).expect("badge");
        assert_eq!(
            cache.static_rasterize_count(),
            idx as u64 + 2,
            "状態遷移ごとに 1 回だけ再ラスタライズされること ({badge:?})"
        );
        // 同一状態での再描画はキャッシュ命中（増分 0）。
        let _ = cache.ensure_rendered(base_key.clone()).expect("badge hit");
        assert_eq!(cache.static_rasterize_count(), idx as u64 + 2);
    }

    // 狭幅（AboveBar ヘッドルーム配置）かつ live 時もパニックせず、ベースバー上に重ならず描画完了すること。
    let mut narrow_live_key = base_key;
    narrow_live_key.surface_width = 360;
    narrow_live_key.is_live = true;
    narrow_live_key.status_badge = PlaybackStatusBadge::Reconnecting;
    let rendered = cache.ensure_rendered(narrow_live_key).expect("narrow live");
    assert_eq!(rendered.width, 360);
    assert_eq!(
        rendered.height,
        64 + crate::overlay::control_bar_badge_headroom_px(1.0, 360, 64)
    );
}

#[test]
fn status_badge_03_suppresses_auto_hide_and_keeps_wait_zero_hz() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "badge-wait".to_string(), None);
    let size = (640.0, 360.0);

    // オーバーレイ非表示中でも状態バッジ確定後は control_bar のみ構築され title_bar は出ない。
    let t0 = Instant::now();
    link.set_session_paused_for_cache(true);
    assert_eq!(
        app.sync_status_badge_for_test(t0),
        PlaybackStatusBadge::None
    );
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Buffering
    );
    app.overlay_visible = false;
    app.ensure_overlay_visual_keys(640, 360);
    assert!(app.cached_overlay_keys.title_bar.is_none());
    assert!(app.cached_overlay_keys.control_bar.is_some());
    assert_eq!(
        app.cached_overlay_keys
            .control_bar
            .as_ref()
            .map(|k| k.status_badge),
        Some(PlaybackStatusBadge::Buffering)
    );

    // バッジ表示中は overlay_hide_deadline が必ず None となり Wait (0.0 Hz) へ収束する。
    app.overlay_visible = true;
    app.last_cursor_logical = Some((320.0, 180.0)); // VideoCanvas
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert_eq!(app.overlay_hide_deadline, None);
    let merged = merge_overlay_hide_schedule(
        Instant::now(),
        false,
        WindowWakeSchedule::Wait,
        app.overlay_hide_deadline,
    );
    assert_eq!(merged.schedule, WindowWakeSchedule::Wait);
    assert!(!merged.expired);

    // バッジ表示中は自動非表示満了経路でも OS カーソルを隠さない。
    app.hide_overlay_on_deadline_expired(false);
    assert!(app.cursor_visible);

    // バッジ解除後は最小表示時間満了で消灯し、VideoCanvas ホバー時に自動非表示タイマーが再設定される。
    link.set_session_paused_for_cache(false);
    assert_eq!(
        app.sync_status_badge_for_test(
            t0 + STATUS_BADGE_SHOW_DELAY + STATUS_BADGE_MIN_VISIBLE_DURATION
        ),
        PlaybackStatusBadge::None
    );
    app.overlay_visible = true;
    app.last_cursor_logical = Some((320.0, 180.0));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert!(app.overlay_hide_deadline.is_some());
}

#[test]
fn cur_hide_04_rearms_cursor_hide_after_buffering_clears_without_showing_overlay() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "cursor-rebuffer".to_string(), None);
    let size = (640.0, 360.0);

    // 1) 映像中央上で期限満了し、通常操作バー・OS カーソルとも非表示になる。
    app.window_focused = true;
    app.overlay_visible = true;
    app.last_cursor_logical = Some((320.0, 180.0));
    app.hide_overlay_on_deadline_expired(false);
    assert!(!app.overlay_visible);
    assert!(!app.cursor_visible);

    // 2) バッファ待ち発生でバッジ表示・カーソル再表示（通常操作バーは非表示のまま）。
    link.set_session_paused_for_cache(true);
    app.overlay_hide_deadline = None;
    app.set_os_cursor_visible(true);
    assert!(!app.overlay_visible);
    assert!(app.cursor_visible);

    // 3) バッファ解除時に通常操作バーを再表示せずカーソル自動非表示期限だけ再開する。
    let t_clear = Instant::now();
    link.set_session_paused_for_cache(false);
    app.handle_status_badge_cleared(t_clear, size, 1.0, 640);
    assert!(!app.overlay_visible);
    assert!(app.cursor_visible);
    let deadline = app
        .overlay_hide_deadline
        .expect("操作バー非表示中でもカーソル再非表示期限が再設定されること");
    assert_eq!(deadline, t_clear + OVERLAY_AUTO_HIDE_DELAY);

    // 4) 再開後の期限満了で再びカーソルが非表示となり Wait (0.0 Hz) へ収束する。
    let merged = merge_overlay_hide_schedule(
        deadline,
        false,
        WindowWakeSchedule::Wait,
        app.overlay_hide_deadline,
    );
    assert!(merged.expired);
    assert_eq!(merged.schedule, WindowWakeSchedule::Wait);
    app.overlay_hide_deadline = merged.remaining_deadline;
    app.hide_overlay_on_deadline_expired(false);
    assert!(!app.overlay_visible);
    assert!(!app.cursor_visible);

    // 5) 非フォーカス中・リサイズ帯上・窓離脱時は期限を再設定しない。
    app.set_os_cursor_visible(true);
    app.window_focused = false;
    app.handle_status_badge_cleared(t_clear, size, 1.0, 640);
    assert_eq!(app.overlay_hide_deadline, None);

    app.window_focused = true;
    app.last_cursor_logical = Some((2.0, 180.0)); // 左端リサイズ帯
    app.handle_status_badge_cleared(t_clear, size, 1.0, 640);
    assert_eq!(app.overlay_hide_deadline, None);

    app.last_cursor_logical = None; // 窓外
    app.handle_status_badge_cleared(t_clear, size, 1.0, 640);
    assert_eq!(app.overlay_hide_deadline, None);
}

#[test]
fn status_badge_narrow_popover_avoids_above_bar_badge_overlap() {
    use crate::overlay::{compute_status_badge_placement, PopoverKind, StatusBadgeSlot};

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(300.0);
        snap.sub_tracks = (1..=8)
            .map(|id| OverlaySubTrack {
                id,
                language: format!("Track {id}"),
                automatic: false,
            })
            .collect();
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "narrow-pop".to_string(), None);
    app.overlay_visible = true;
    app.open_popover = Some(PopoverKind::Subtitle);

    // 1) 360x360 狭幅 + バッファ待ち（AboveBar）: 描画とヒットテストが同一の回避配置になり交差しない。
    let size = (360.0, 360.0);
    let t0 = Instant::now();
    link.set_session_paused_for_cache(true);
    assert_eq!(
        app.sync_status_badge_for_test(t0),
        PlaybackStatusBadge::None
    );
    assert_eq!(
        app.sync_status_badge_for_test(t0 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Buffering
    );
    let snap = link.overlay_snapshot();
    let ctrl = compute_control_bar_layout(size, false, false).expect("360 ctrl");
    let badge = compute_status_badge_placement(&ctrl).expect("badge");
    assert_eq!(badge.slot, StatusBadgeSlot::AboveBar);

    let pop = app
        .current_popover_layout(size, &snap, false)
        .expect("shifted popover");
    assert!(
        pop.rect.bottom() <= badge.rect.y,
        "ポップオーバー ({:?}) と AboveBar バッジ ({:?}) が重なってはならない",
        pop.rect,
        badge.rect
    );
    let keys = app.build_overlay_visual_keys(360, 360);
    let pop_key = keys.popover.expect("popover key");
    assert_eq!(pop_key.y_px, pop.rect.y.round() as i32);

    // ヒットテストも同じオフセット済み矩形を参照すること。
    let first_item = pop.items[0].rect;
    let hit = hit_test_window_with_context(
        (
            first_item.x + first_item.width * 0.5,
            first_item.y + first_item.height * 0.5,
        ),
        &HitTestContext {
            window_size_logical: size,
            overlay_visible: true,
            fullscreen: false,
            maximized: false,
            is_live: false,
            has_hour: false,
            popover: Some(&pop),
        },
    );
    assert_eq!(hit, HitZone::PopoverItem(pop.items[0].id));

    // 2) バッジ解除後（最小表示時間満了）は通常位置（バー上 6px）へ戻ること。
    let t1 = t0 + STATUS_BADGE_SHOW_DELAY + STATUS_BADGE_MIN_VISIBLE_DURATION;
    link.set_session_paused_for_cache(false);
    assert_eq!(
        app.sync_status_badge_for_test(t1),
        PlaybackStatusBadge::None
    );
    let pop_normal = app
        .current_popover_layout(size, &snap, false)
        .expect("normal popover");
    assert!((pop_normal.rect.bottom() - (ctrl.bar_rect.y - 6.0)).abs() < 1e-6);

    // 3) 通常幅（640x360, StaticRow2）では追加オフセット 0 であること。
    link.set_session_paused_for_cache(true);
    assert_eq!(
        app.sync_status_badge_for_test(t1),
        PlaybackStatusBadge::None
    );
    assert_eq!(
        app.sync_status_badge_for_test(t1 + STATUS_BADGE_SHOW_DELAY),
        PlaybackStatusBadge::Buffering
    );
    let wide_ctrl = compute_control_bar_layout((640.0, 360.0), false, false).expect("640 ctrl");
    let wide_pop = app
        .current_popover_layout((640.0, 360.0), &snap, false)
        .expect("wide popover");
    assert!((wide_pop.rect.bottom() - (wide_ctrl.bar_rect.y - 6.0)).abs() < 1e-6);

    // 4) 狭幅かつ短高（360x270）で AboveBar バッジ表示中は行数を縮小して非重複を維持すること。
    let short_pop = app
        .current_popover_layout((360.0, 270.0), &snap, false)
        .expect("short shifted popover");
    let short_ctrl = compute_control_bar_layout((360.0, 270.0), false, false).expect("360x270");
    let short_badge = compute_status_badge_placement(&short_ctrl).expect("short badge");
    assert!(short_pop.rect.bottom() <= short_badge.rect.y);
    assert!(short_pop.visible_items >= 3);
    assert!(short_pop.rect.y >= 40.0);

    // 5) 極小高（360x196）で AboveBar バッジ表示中は 3 行未満となるため自動閉鎖（None）になること。
    assert!(app
        .current_popover_layout((360.0, 196.0), &snap, false)
        .is_none());

    // 6) UI-B（右側 92px）では 400x216 は StaticRow2 へ改善し、380x216 で AboveBar 表示中に
    //    横方向に離れた再生速度メニューが通常位置のまま Some(...) で開き 2D AABB 非交差であること。
    let wide_400_ctrl = compute_control_bar_layout((400.0, 216.0), false, false).expect("400x216");
    let wide_400_badge = compute_status_badge_placement(&wide_400_ctrl).expect("400x216 badge");
    assert_eq!(wide_400_badge.slot, StatusBadgeSlot::StaticRow2);

    let speed_size = (380.0, 216.0);
    app.open_popover = Some(PopoverKind::Speed);
    let speed_ctrl = compute_control_bar_layout(speed_size, false, false).expect("380x216 ctrl");
    let speed_badge = compute_status_badge_placement(&speed_ctrl).expect("380x216 badge");
    assert_eq!(speed_badge.slot, StatusBadgeSlot::AboveBar);
    let speed_pop = app
        .current_popover_layout(speed_size, &snap, false)
        .expect("380x216 speed popover must stay open");
    assert!(
        (speed_pop.rect.bottom() - (speed_ctrl.bar_rect.y - 6.0)).abs() < 1e-6,
        "横方向に非交差な再生速度メニューは不要な縦オフセットを受けないこと"
    );
    let speed_overlaps = speed_pop.rect.x < speed_badge.rect.right()
        && speed_pop.rect.right() > speed_badge.rect.x
        && speed_pop.rect.y < speed_badge.rect.bottom()
        && speed_pop.rect.bottom() > speed_badge.rect.y;
    assert!(
        !speed_overlaps,
        "再生速度メニュー ({:?}) と AboveBar バッジ ({:?}) が 2D AABB で交差してはならない",
        speed_pop.rect, speed_badge.rect
    );
    let speed_keys = app.build_overlay_visual_keys(380, 216);
    assert_eq!(
        speed_keys.popover.expect("speed popover key").y_px,
        speed_pop.rect.y.round() as i32
    );
}

#[test]
fn demux_recon_badge_03_window_link_generation_isolation_and_badge_priority() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "demux-badge-test".to_string(), None);
    let mut t = Instant::now();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_count_cb = Arc::clone(&wake_count);
    link.set_state_wake_notify(Some(Arc::new(move || {
        wake_count_cb.fetch_add(1, Ordering::AcqRel);
    })));

    let make_signal = |generation: u64| {
        let weak = Arc::downgrade(&link);
        Arc::new(crate::model::DemuxReconnectSignal::new(Some(Arc::new(
            move |_| {
                if let Some(link) = weak.upgrade() {
                    link.sync_demux_reconnecting(generation);
                }
            },
        ))))
    };

    // 世代 1 登録と 0 -> 1 -> 2 遷移での起床回数検証。
    link.set_playback(None, None, 0.0, 60.0, 1);
    let sig_g1 = make_signal(1);
    link.set_demux_reconnect_signal(1, Some(Arc::clone(&sig_g1)));
    assert!(!link.demux_reconnecting());
    assert_eq!(wake_count.load(Ordering::Acquire), 0);

    let g1_video = sig_g1.enter_episode();
    assert!(link.demux_reconnecting());
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::Reconnecting);
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    t += STATUS_BADGE_SHOW_DELAY;
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );
    assert_eq!(wake_count.load(Ordering::Acquire), 1);

    let g1_audio = sig_g1.enter_episode();
    assert!(link.demux_reconnecting());
    assert_eq!(wake_count.load(Ordering::Acquire), 1);
    // 同値の再同期は起床させない（定常 0.0 Hz 維持）。
    link.sync_demux_reconnecting(1);
    assert_eq!(wake_count.load(Ordering::Acquire), 1);

    // 世代 2 へ切り替え時に demux_reconnecting が即座に false へリセットされ、
    // 旧世代 sig_g1 の通知・登録が新世代へ干渉しないこと。
    link.set_playback(None, None, 0.0, 60.0, 2);
    assert!(!link.demux_reconnecting());
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    let wake_after_g2 = wake_count.load(Ordering::Acquire);

    drop(g1_video);
    drop(g1_audio);
    let g1_late = sig_g1.enter_episode();
    link.set_demux_reconnect_signal(1, Some(Arc::clone(&sig_g1)));
    assert!(!link.demux_reconnecting());
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    assert_eq!(wake_count.load(Ordering::Acquire), wake_after_g2);
    drop(g1_late);

    // 優先度（Error > Reconnecting > Buffering > None）と session_reconnecting との直交性。
    let sig_g2 = make_signal(2);
    link.set_demux_reconnect_signal(2, Some(Arc::clone(&sig_g2)));
    link.set_session_paused_for_cache(true);
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::Buffering);
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    t += STATUS_BADGE_SHOW_DELAY;
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Buffering
    );

    let g2_scope = sig_g2.enter_episode();
    assert!(link.demux_reconnecting());
    assert!(!link.session_reconnecting());
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );

    link.set_session_reconnecting(true);
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );
    link.set_session_reconnecting(false);
    assert!(link.demux_reconnecting());
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );

    link.set_session_playback_error(true);
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Error
    );
    link.set_session_playback_error(false);
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::Reconnecting);
    // Error 解除直後は即座に下位状態（PendingShow）へ再評価されること。
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    t += STATUS_BADGE_SHOW_DELAY;
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );

    link.report_render_failure("render failed".to_string());
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Error
    );

    // clear_playback で原子的にクリアされ、旧ガード解放で再点灯・起床しないこと。
    link.clear_playback(2);
    assert!(!link.demux_reconnecting());
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    let wake_after_clear = wake_count.load(Ordering::Acquire);
    drop(g2_scope);
    assert!(!link.demux_reconnecting());
    assert_eq!(wake_count.load(Ordering::Acquire), wake_after_clear);

    // 登録前に既に active だったシグナルも set_demux_reconnect_signal 時に即時同期されること。
    let sig_g3 = make_signal(3);
    let g3_scope = sig_g3.enter_episode();
    link.set_playback(None, None, 0.0, 60.0, 3);
    assert!(!link.demux_reconnecting());
    let wake_before_reg = wake_count.load(Ordering::Acquire);
    link.set_demux_reconnect_signal(3, Some(Arc::clone(&sig_g3)));
    assert!(link.demux_reconnecting());
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::Reconnecting);
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    t += STATUS_BADGE_SHOW_DELAY;
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );
    assert_eq!(wake_count.load(Ordering::Acquire), wake_before_reg + 1);
    drop(g3_scope);
    assert!(!link.demux_reconnecting());
    assert_eq!(app.raw_status_badge(), PlaybackStatusBadge::None);
    // 最小表示時間中は維持し、満了後に Hidden へ遷移すること。
    assert_eq!(
        app.sync_status_badge_for_test(t),
        PlaybackStatusBadge::Reconnecting
    );
    t += STATUS_BADGE_MIN_VISIBLE_DURATION;
    assert_eq!(app.sync_status_badge_for_test(t), PlaybackStatusBadge::None);
    assert_eq!(wake_count.load(Ordering::Acquire), wake_before_reg + 2);
}

#[test]
fn status_badge_04_stabilizer_debounce_min_visible_promotion_and_wait() {
    let normal = StatusBadgeContext {
        window_hidden: false,
        suppress_transient: false,
        boundary_reset: false,
    };
    let suppressed = StatusBadgeContext {
        window_hidden: false,
        suppress_transient: true,
        boundary_reset: false,
    };
    let hidden = StatusBadgeContext {
        window_hidden: true,
        suppress_transient: false,
        boundary_reset: false,
    };
    let boundary = StatusBadgeContext {
        window_hidden: false,
        suppress_transient: false,
        boundary_reset: true,
    };
    let t0 = Instant::now();
    let mut stab = StatusBadgeStabilizer::default();

    // 1) 短時間ブリップ（< 400ms）は表示も起床も残さず Hidden へ戻る。
    let u = stab.update(t0, PlaybackStatusBadge::Buffering, normal);
    assert_eq!(u.displayed, PlaybackStatusBadge::None);
    assert_eq!(u.next_deadline, Some(t0 + STATUS_BADGE_SHOW_DELAY));
    let u = stab.update(
        t0 + Duration::from_millis(250),
        PlaybackStatusBadge::None,
        normal,
    );
    assert_eq!(u.displayed, PlaybackStatusBadge::None);
    assert_eq!(u.next_deadline, None);

    // 2) PendingShow 中の Buffering -> Reconnecting 昇格では show_at を後ろ倒ししない。
    let show_at = t0 + STATUS_BADGE_SHOW_DELAY;
    assert_eq!(
        stab.update(t0, PlaybackStatusBadge::Buffering, normal)
            .next_deadline,
        Some(show_at)
    );
    let promo = stab.update(
        t0 + Duration::from_millis(200),
        PlaybackStatusBadge::Reconnecting,
        normal,
    );
    assert_eq!(promo.displayed, PlaybackStatusBadge::None);
    assert_eq!(promo.next_deadline, Some(show_at));
    let shown = stab.update(show_at, PlaybackStatusBadge::Reconnecting, normal);
    assert_eq!(shown.displayed, PlaybackStatusBadge::Reconnecting);
    // 継続中は next_deadline = None として ControlFlow::Wait (0.0 Hz) へ収束する。
    assert_eq!(shown.next_deadline, None);

    // 3) Visible 中の早期解除は hold_until（500ms）まで維持し、満了で 1 回だけ Hidden へ戻る。
    let hold_until = show_at + STATUS_BADGE_MIN_VISIBLE_DURATION;
    let holding = stab.update(
        show_at + Duration::from_millis(50),
        PlaybackStatusBadge::None,
        normal,
    );
    assert_eq!(holding.displayed, PlaybackStatusBadge::Reconnecting);
    assert_eq!(holding.next_deadline, Some(hold_until));
    let cleared = stab.update(hold_until, PlaybackStatusBadge::None, normal);
    assert_eq!(cleared.displayed, PlaybackStatusBadge::None);
    assert_eq!(cleared.next_deadline, None);

    // 4) 継続表示が min_visible を超えた後の解除は即座に Hidden へ戻る。
    stab.update(t0, PlaybackStatusBadge::Buffering, normal);
    let shown_buf = stab.update(show_at, PlaybackStatusBadge::Buffering, normal);
    assert_eq!(shown_buf.displayed, PlaybackStatusBadge::Buffering);
    assert_eq!(shown_buf.next_deadline, None);
    let long_after = show_at + STATUS_BADGE_MIN_VISIBLE_DURATION + Duration::from_secs(2);
    assert_eq!(
        stab.update(long_after, PlaybackStatusBadge::Buffering, normal)
            .next_deadline,
        None
    );
    let immediate_clear = stab.update(long_after, PlaybackStatusBadge::None, normal);
    assert_eq!(immediate_clear.displayed, PlaybackStatusBadge::None);
    assert_eq!(immediate_clear.next_deadline, None);

    // 5) Error はウィンドウ非表示時を除き 0ms 即表示、抑制中でも維持し、解除時は即再評価。
    let err = stab.update(t0, PlaybackStatusBadge::Error, suppressed);
    assert_eq!(err.displayed, PlaybackStatusBadge::Error);
    assert_eq!(err.next_deadline, None);
    let err_hidden = stab.update(t0, PlaybackStatusBadge::Error, hidden);
    assert_eq!(err_hidden.displayed, PlaybackStatusBadge::None);
    assert_eq!(err_hidden.next_deadline, None);
    stab.update(t0, PlaybackStatusBadge::Error, normal);
    let err_to_none = stab.update(
        t0 + Duration::from_millis(10),
        PlaybackStatusBadge::None,
        normal,
    );
    assert_eq!(err_to_none.displayed, PlaybackStatusBadge::None);
    assert_eq!(err_to_none.next_deadline, None);
    stab.update(t0, PlaybackStatusBadge::Error, normal);
    let err_to_buf = stab.update(
        t0 + Duration::from_millis(10),
        PlaybackStatusBadge::Buffering,
        normal,
    );
    assert_eq!(err_to_buf.displayed, PlaybackStatusBadge::None);
    assert_eq!(
        err_to_buf.next_deadline,
        Some(t0 + Duration::from_millis(10) + STATUS_BADGE_SHOW_DELAY)
    );

    // 6) 一時停止・EOF（suppress_transient）は Error を除き即 Hidden。
    stab.update(t0, PlaybackStatusBadge::Buffering, normal);
    stab.update(show_at, PlaybackStatusBadge::Buffering, normal);
    let paused_reset = stab.update(
        show_at + Duration::from_millis(10),
        PlaybackStatusBadge::Buffering,
        suppressed,
    );
    assert_eq!(paused_reset.displayed, PlaybackStatusBadge::None);
    assert_eq!(paused_reset.next_deadline, None);

    // 7) 境界リセット（シーク・世代変化）は旧表示を即クリアしつつ継続中なら新規 400ms で再武装。
    stab.update(t0, PlaybackStatusBadge::Buffering, normal);
    stab.update(show_at, PlaybackStatusBadge::Buffering, normal);
    let t_seek = show_at + Duration::from_millis(20);
    let after_seek = stab.update(t_seek, PlaybackStatusBadge::Buffering, boundary);
    assert_eq!(after_seek.displayed, PlaybackStatusBadge::None);
    assert_eq!(
        after_seek.next_deadline,
        Some(t_seek + STATUS_BADGE_SHOW_DELAY)
    );

    // 8) merge_status_badge_schedule の非表示破棄・満了・最小期限選択。
    let d1 = t0 + Duration::from_millis(200);
    let d2 = t0 + Duration::from_millis(400);
    let m_hidden = merge_status_badge_schedule(t0, true, WindowWakeSchedule::Wait, Some(d1));
    assert_eq!(m_hidden.schedule, WindowWakeSchedule::Wait);
    assert_eq!(m_hidden.remaining_deadline, None);
    assert!(!m_hidden.expired);
    let m_min = merge_status_badge_schedule(t0, false, WindowWakeSchedule::WakeAt(d2), Some(d1));
    assert_eq!(m_min.schedule, WindowWakeSchedule::WakeAt(d1));
    assert_eq!(m_min.remaining_deadline, Some(d1));
    assert!(!m_min.expired);
    let m_exp = merge_status_badge_schedule(d1, false, WindowWakeSchedule::Wait, Some(d1));
    assert_eq!(m_exp.schedule, WindowWakeSchedule::Wait);
    assert_eq!(m_exp.remaining_deadline, None);
    assert!(m_exp.expired);
}

#[test]
fn status_badge_05_sync_and_apply_no_churn_on_blip_and_injects_clear_deadline() {
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "badge-apply".to_string(), None);
    app.pending_resize = Some((640, 360));
    app.window_focused = true;
    app.overlay_visible = false;
    app.cursor_visible = false;
    app.last_cursor_logical = Some((320.0, 180.0));
    let t0 = Instant::now();

    // 1) 400ms 未満の Buffering 往復ではカーソル復帰・再描画・視覚キー構築を起こさない。
    link.set_session_paused_for_cache(true);
    let d_pending = app.sync_and_apply_status_badge(t0, false, false, 0);
    assert_eq!(d_pending, Some(t0 + STATUS_BADGE_SHOW_DELAY));
    assert_eq!(app.active_status_badge(), PlaybackStatusBadge::None);
    assert!(!app.cursor_visible);
    assert!(!app.force_repaint);
    assert_eq!(app.overlay_key_build_count, 0);

    link.set_session_paused_for_cache(false);
    let d_cancelled =
        app.sync_and_apply_status_badge(t0 + Duration::from_millis(250), false, false, 0);
    assert_eq!(d_cancelled, None);
    assert_eq!(app.active_status_badge(), PlaybackStatusBadge::None);
    assert!(!app.cursor_visible);
    assert!(!app.force_repaint);
    assert_eq!(app.overlay_key_build_count, 0);

    // 2) 400ms 経過で確定表示され、カーソル復帰・バッジ状態更新が行われる。
    //    （ヘッドレス環境では surface_dimensions() が None のため force_repaint は実サーフェス有無に依存。）
    link.set_session_paused_for_cache(true);
    let t_start = t0 + Duration::from_secs(1);
    let _ = app.sync_and_apply_status_badge(t_start, false, false, 0);
    let t_show = t_start + STATUS_BADGE_SHOW_DELAY;
    let d_visible = app.sync_and_apply_status_badge(t_show, false, false, 0);
    assert_eq!(d_visible, None);
    assert_eq!(app.active_status_badge(), PlaybackStatusBadge::Buffering);
    assert_eq!(app.last_status_badge, PlaybackStatusBadge::Buffering);
    assert!(app.cursor_visible);
    assert_eq!(app.overlay_hide_deadline, None);

    // 3) 最小表示時間中の早期解除では再描画要求を出さず保持し、満了後の消灯で
    //    キャッシュ破棄・force_repaint 発行・注入時刻 now + OVERLAY_AUTO_HIDE_DELAY 設定が行われる。
    app.ensure_overlay_visual_keys(640, 360);
    assert_eq!(app.overlay_key_build_count, 1);
    assert_eq!(
        app.cached_overlay_keys
            .control_bar
            .as_ref()
            .map(|k| k.status_badge),
        Some(PlaybackStatusBadge::Buffering)
    );
    app.force_repaint = false;
    link.set_session_paused_for_cache(false);
    let t_early = t_show + Duration::from_millis(100);
    let d_hold = app.sync_and_apply_status_badge(t_early, false, false, 0);
    assert_eq!(d_hold, Some(t_show + STATUS_BADGE_MIN_VISIBLE_DURATION));
    assert_eq!(app.active_status_badge(), PlaybackStatusBadge::Buffering);
    assert_eq!(app.last_status_badge, PlaybackStatusBadge::Buffering);
    assert!(!app.force_repaint);
    assert!(app.cached_overlay_keys.control_bar.is_some());

    let t_clear = t_show + STATUS_BADGE_MIN_VISIBLE_DURATION;
    let d_cleared = app.sync_and_apply_status_badge(t_clear, false, false, 0);
    assert_eq!(d_cleared, None);
    assert_eq!(app.active_status_badge(), PlaybackStatusBadge::None);
    assert_eq!(app.last_status_badge, PlaybackStatusBadge::None);
    assert!(app.cached_overlay_keys.control_bar.is_none());
    assert!(app.force_repaint);
    assert_eq!(
        app.overlay_hide_deadline,
        Some(t_clear + OVERLAY_AUTO_HIDE_DELAY)
    );
}

#[test]
fn pause_guard_01_blocks_stale_frames_and_allows_first_seek_and_step() {
    // 1) 純粋判定関数の全真理値表検証。
    for paused in [false, true] {
        for has_current in [false, true] {
            for seek_pending in [false, true] {
                for step_pending in [false, true] {
                    let expected = !paused || !has_current || seek_pending || step_pending;
                    assert_eq!(
                        should_consume_due_frame(paused, has_current, seek_pending, step_pending),
                        expected,
                        "consume paused={paused} has_current={has_current} seek={seek_pending} step={step_pending}"
                    );
                    for healthy in [false, true] {
                        for hidden in [false, true] {
                            let expected_redraw = healthy
                                && !hidden
                                && (!has_current || (paused && (seek_pending || step_pending)));
                            assert_eq!(
                                should_request_redraw_on_frame_arrived(
                                    healthy,
                                    hidden,
                                    paused,
                                    has_current,
                                    seek_pending,
                                    step_pending,
                                ),
                                expected_redraw,
                                "redraw healthy={healthy} hidden={hidden} paused={paused} has_current={has_current} seek={seek_pending} step={step_pending}"
                            );
                        }
                    }
                }
            }
        }
    }

    // 2) accept_due_frame_for_seek_revision / notify_seek / sync_current_frame_generation の連携検証。
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "pause-guard".to_string(), None);
    link.set_playback(None, None, 0.0, 60.0, 1);
    let make_frame = |pts: f64| {
        TimedYuv420Frame::new(
            pts,
            crate::model::Yuv420Frame::new_planar(
                16,
                16,
                8,
                1,
                1,
                false,
                vec![16; 256],
                vec![128; 64],
                vec![128; 64],
            ),
        )
    };

    let rev1 = link.seek_revision();
    assert!(app.sync_current_frame_generation(1));
    assert_eq!(app.last_consumed_seek_revision, None);

    // 受理時のみ last_consumed_seek_revision が記録される。
    assert!(app.accept_due_frame_for_seek_revision(make_frame(10.0), rev1));
    assert_eq!(app.last_consumed_seek_revision, Some(rev1));
    let seek_pending_after_accept = app.last_consumed_seek_revision != Some(link.seek_revision());
    assert!(!seek_pending_after_accept);
    assert!(!should_consume_due_frame(
        true,
        true,
        seek_pending_after_accept,
        false
    ));

    // notify_seek 後は seek_revision が進み、1 枚反映が許可される。
    link.notify_seek(20.0, 1);
    let rev2 = link.seek_revision();
    assert_ne!(rev2, rev1);
    let seek_pending_after_seek = app.last_consumed_seek_revision != Some(rev2);
    assert!(seek_pending_after_seek);
    assert!(should_consume_due_frame(
        true,
        true,
        seek_pending_after_seek,
        false
    ));
    assert!(app.accept_due_frame_for_seek_revision(make_frame(20.0), rev2));
    assert_eq!(app.last_consumed_seek_revision, Some(rev2));

    // 世代変化で current_frame と last_consumed_seek_revision がクリアされる。
    assert!(app.sync_current_frame_generation(2));
    assert!(app.current_frame.is_none());
    assert_eq!(app.last_consumed_seek_revision, None);
}

/// PR-04: `PlayerWindowApp` のフィールド宣言順（`surface` → `renderer` → 非 Windows `instance` → `window`）
/// および `Drop` での `surface` → `renderer` 明示先行解放を検証する。
#[test]
fn pr04_player_window_app_drop_releases_surface_and_renderer_before_window() {
    let src = include_str!("mod.rs");
    let struct_start = src
        .find("struct PlayerWindowApp {")
        .expect("PlayerWindowApp struct definition");
    let struct_body = &src[struct_start..];
    let struct_end = struct_body.find("\n}").expect("PlayerWindowApp struct end");
    let struct_def = &struct_body[..struct_end];

    let win_surface = struct_def
        .find("surface: Option<D3d11WindowSurface>")
        .expect("Windows surface field");
    let nonwin_surface = struct_def
        .find("surface: Option<wgpu::Surface<'static>>")
        .expect("non-Windows surface field");
    let renderer = struct_def
        .find("renderer: Option<Arc<GpuYuvRenderer>>")
        .expect("renderer field");
    let instance = struct_def
        .find("instance: Option<wgpu::Instance>")
        .expect("non-Windows instance field");
    let window = struct_def
        .find("window: Option<Arc<Window>>")
        .expect("window field");
    assert!(win_surface < renderer);
    assert!(nonwin_surface < renderer);
    assert!(renderer < instance);
    assert!(instance < window);

    let drop_start = src
        .find("impl Drop for PlayerWindowApp {")
        .expect("PlayerWindowApp Drop impl");
    let drop_body = &src[drop_start..];
    let drop_end = drop_body.find("\n}").expect("PlayerWindowApp Drop end");
    let drop_impl = &drop_body[..drop_end];

    let drop_surface = drop_impl
        .find("self.surface = None;")
        .expect("explicit surface release in Drop");
    let drop_renderer = drop_impl
        .find("self.renderer = None;")
        .expect("explicit renderer release in Drop");
    let drop_instance = drop_impl
        .find("self.instance = None;")
        .expect("explicit instance release in Drop");
    assert!(drop_surface < drop_renderer);
    assert!(drop_renderer < drop_instance);
    if let Some(drop_window) = drop_impl.find("self.window = None;") {
        assert!(drop_instance < drop_window);
    }

    let link = Arc::new(WindowPlaybackLink::new());
    let app = PlayerWindowApp::new(link, "pr04-drop-test".to_string(), None);
    drop(app);
}

/// PR-05: `Outdated | Lost` 時に再構成成功・可視・復旧健全であれば `force_repaint = true` と
/// 再描画要求を発行することを検証する。
#[test]
fn pr05_handle_clear_result_outdated_lost_sets_force_repaint_when_reconfigure_succeeds_and_healthy()
{
    use crate::render::SurfaceDrawResult;
    for result in [SurfaceDrawResult::Outdated, SurfaceDrawResult::Lost] {
        let link = Arc::new(WindowPlaybackLink::new());
        let mut app = PlayerWindowApp::new(link, "pr05-ok".to_string(), None);
        app.test_reconfigure_result = Some(true);
        app.test_window_hidden_override = Some(false);
        app.surface_cleared = true;
        app.force_repaint = false;

        app.handle_clear_result(result);

        assert!(!app.surface_cleared);
        assert!(app.force_repaint);
        assert_eq!(app.test_redraw_request_count, 1);
    }

    // `redraw` 側の共通分岐（`handle_surface_outdated_or_lost`）も同じ条件で再描画を予約する。
    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(link, "pr05-redraw-ok".to_string(), None);
    app.test_reconfigure_result = Some(true);
    app.test_window_hidden_override = Some(false);
    app.handle_surface_outdated_or_lost();
    assert!(app.force_repaint);
    assert_eq!(app.test_redraw_request_count, 1);
}

/// PR-05: 再構成失敗・復旧非健全・ウィンドウ非表示のいずれかでは
/// `Outdated | Lost` 後に `force_repaint` や再描画要求を立てないことを検証する。
#[test]
fn pr05_outdated_lost_does_not_schedule_repaint_when_reconfigure_fails_or_unhealthy_or_hidden() {
    use crate::render::SurfaceDrawResult;
    for case in ["reconfigure_fail", "unhealthy", "hidden"] {
        for result in [SurfaceDrawResult::Outdated, SurfaceDrawResult::Lost] {
            let link = Arc::new(WindowPlaybackLink::new());
            let mut app = PlayerWindowApp::new(link, format!("pr05-{case}"), None);
            app.test_reconfigure_result = Some(case != "reconfigure_fail");
            app.test_window_hidden_override = Some(case == "hidden");
            if case == "unhealthy" {
                app.apply_device_recovery_failure(Instant::now(), "simulated failure".to_string());
                assert!(!app.is_device_recovery_healthy());
            }
            app.force_repaint = false;

            app.handle_clear_result(result);

            assert!(!app.force_repaint, "case={case} should not force_repaint");
            assert_eq!(
                app.test_redraw_request_count, 0,
                "case={case} should not request redraw"
            );
        }
    }
}

/// PR-06: `set_fullscreen` / `set_maximized` / `set_ontop` が `window_control` ロック内で
/// フラグ更新・保留通知除去・revision 加算を完了し、ロック解放後に `notify_wake()` を呼ぶことを検証する。
#[test]
fn pr06_set_window_flags_clear_pending_notification_before_revision_bump_and_wake() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    for case in ["fullscreen", "maximized", "ontop"] {
        let link = Arc::new(WindowPlaybackLink::new());
        let init_rev = link.window_control_revision();
        match case {
            "fullscreen" => link.set_fullscreen_from_ui(true),
            "maximized" => assert!(link.sync_window_mode_if_revision(false, true, init_rev)),
            "ontop" => link.set_ontop_from_ui(true),
            _ => unreachable!(),
        }

        let rev_before = link.window_control_revision();
        let expected_rev = rev_before + 1;
        let woke = Arc::new(AtomicBool::new(false));
        let observed_rev = Arc::new(AtomicU64::new(0));
        let lock_released_on_wake = Arc::new(AtomicBool::new(false));
        let notifications_empty_on_wake = Arc::new(AtomicBool::new(false));
        let flag_updated_on_wake = Arc::new(AtomicBool::new(false));

        let weak = Arc::downgrade(&link);
        let woke_cb = Arc::clone(&woke);
        let observed_rev_cb = Arc::clone(&observed_rev);
        let lock_released_cb = Arc::clone(&lock_released_on_wake);
        let notifications_empty_cb = Arc::clone(&notifications_empty_on_wake);
        let flag_updated_cb = Arc::clone(&flag_updated_on_wake);
        link.set_wake_notify(Some(Arc::new(move || {
            let link = weak.upgrade().expect("link alive");
            woke_cb.store(true, Ordering::Release);
            let unlocked = link.is_window_control_unlocked_for_test();
            lock_released_cb.store(unlocked, Ordering::Release);
            observed_rev_cb.store(link.window_control_revision(), Ordering::Release);
            notifications_empty_cb.store(
                link.drain_window_notifications().is_empty(),
                Ordering::Release,
            );
            let state = link.window_control_state();
            let flag_ok = match case {
                "fullscreen" => !state.fullscreen,
                "maximized" => !state.maximized,
                "ontop" => !state.ontop,
                _ => false,
            };
            flag_updated_cb.store(flag_ok, Ordering::Release);
        })));

        match case {
            "fullscreen" => link.set_fullscreen(false),
            "maximized" => link.set_maximized(false),
            "ontop" => link.set_ontop(false),
            _ => unreachable!(),
        }

        assert!(woke.load(Ordering::Acquire), "{case}: wake not fired");
        assert!(
            lock_released_on_wake.load(Ordering::Acquire),
            "{case}: window_control lock must be released before notify_wake"
        );
        assert_eq!(observed_rev.load(Ordering::Acquire), expected_rev);
        assert!(
            notifications_empty_on_wake.load(Ordering::Acquire),
            "{case}: pending notification must be cleared before revision bump and wake"
        );
        assert!(
            flag_updated_on_wake.load(Ordering::Acquire),
            "{case}: flag must be updated before wake"
        );
    }
}

/// PR-11: `AdjustVolumeTicks` の逆順合算が `SetVolume` をまたいで行われないことを検証する。
#[test]
fn pr11_adjust_volume_ticks_does_not_coalesce_across_set_volume() {
    let link = WindowPlaybackLink::new();
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.0));
    link.push_input_event(WindowInputEvent::SetVolume(50.0));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(2.0));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(3.0));

    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::AdjustVolumeTicks(1.0),
            WindowInputEvent::SetVolume(50.0),
            WindowInputEvent::AdjustVolumeTicks(5.0),
        ]
    );

    // `SetVolume` を挟まない場合は従来どおり合算される。
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.0));
    link.push_input_event(WindowInputEvent::TogglePause);
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(2.0));
    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::AdjustVolumeTicks(3.0),
            WindowInputEvent::TogglePause,
        ]
    );
}

/// PR-12: 最大化中の全画面化で `pre_fullscreen_pos` をクリアし、
/// 全画面解除時は通常復帰・最大化復帰・geometry 適用のいずれでも消費・クリアすることを検証する。
#[test]
fn pr12_fullscreen_from_maximized_clears_pre_fullscreen_pos_and_exit_consumes_it() {
    let saved = PhysicalPosition::new(120, 80);
    let mut pre_fullscreen_pos = None;

    // 通常窓から全画面化 → 位置を保存。
    borderless_win32::update_pre_fullscreen_pos_on_enter(
        &mut pre_fullscreen_pos,
        false,
        Some(saved),
    );
    assert_eq!(pre_fullscreen_pos, Some(saved));

    // 最大化中から全画面化 → 古い復帰位置をクリア。
    borderless_win32::update_pre_fullscreen_pos_on_enter(
        &mut pre_fullscreen_pos,
        true,
        Some(PhysicalPosition::new(0, 0)),
    );
    assert_eq!(pre_fullscreen_pos, None);

    // 通常復帰時は保存位置を返しつつ消費する。
    pre_fullscreen_pos = Some(saved);
    assert_eq!(
        borderless_win32::take_pre_fullscreen_pos_on_exit(&mut pre_fullscreen_pos, false, false),
        Some(saved)
    );
    assert_eq!(pre_fullscreen_pos, None);

    // 最大化復帰時は破棄する。
    pre_fullscreen_pos = Some(saved);
    assert_eq!(
        borderless_win32::take_pre_fullscreen_pos_on_exit(&mut pre_fullscreen_pos, true, false),
        None
    );
    assert_eq!(pre_fullscreen_pos, None);

    // 新規 geometry 適用時も破棄する。
    pre_fullscreen_pos = Some(saved);
    assert_eq!(
        borderless_win32::take_pre_fullscreen_pos_on_exit(&mut pre_fullscreen_pos, false, true),
        None
    );
    assert_eq!(pre_fullscreen_pos, None);
}

/// P1-WIN-01: `MouseWheelTicks` の同方向コアレス、境界イベント跨ぎ禁止、
/// 逆符号合算禁止、および NaN/0/Inf 無視を検証する。
#[test]
fn p1_win_01_mouse_wheel_ticks_coalescing_boundaries_and_sign_reversal() {
    let link = WindowPlaybackLink::new();

    // 同方向は合算される
    link.push_input_event(WindowInputEvent::MouseWheelTicks(0.4));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(0.6));
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::MouseWheelTicks(1.0)]
    );

    // 逆符号は合算しない（SessionCore 側で端数リセットを効かせるため順序保持）
    link.push_input_event(WindowInputEvent::MouseWheelTicks(0.6));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(-0.4));
    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::MouseWheelTicks(0.6),
            WindowInputEvent::MouseWheelTicks(-0.4),
        ]
    );

    // 0.0 / NaN / Inf は積まない
    link.push_input_event(WindowInputEvent::MouseWheelTicks(0.0));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(f64::NAN));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(f64::INFINITY));
    assert!(link.drain_input_events().is_empty());

    // 境界イベントを跨いで合算しない
    for barrier in [
        WindowInputEvent::TogglePause,
        WindowInputEvent::MediaPlay,
        WindowInputEvent::MediaPause,
        WindowInputEvent::MediaStop,
        WindowInputEvent::SilentFrameStep,
        WindowInputEvent::SilentFrameBackStep,
        WindowInputEvent::RequestScreenshot,
        WindowInputEvent::JumpToLive,
        WindowInputEvent::AdjustVolumeTicks(1.0),
        WindowInputEvent::SetVolume(50.0),
        WindowInputEvent::SeekAbsolute(10.0),
        WindowInputEvent::SeekRelative(5.0),
    ] {
        link.push_input_event(WindowInputEvent::MouseWheelTicks(1.0));
        link.push_input_event(barrier);
        link.push_input_event(WindowInputEvent::MouseWheelTicks(2.0));
        assert_eq!(
            link.drain_input_events(),
            vec![
                WindowInputEvent::MouseWheelTicks(1.0),
                barrier,
                WindowInputEvent::MouseWheelTicks(2.0),
            ],
            "barrier {barrier:?} must prevent MouseWheelTicks coalescing"
        );
    }

    // 有限同士の加算がオーバーフローして INFINITY に化ける場合は合算せず順序を保持する
    link.push_input_event(WindowInputEvent::MouseWheelTicks(f64::MAX));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(f64::MAX));
    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::MouseWheelTicks(f64::MAX),
            WindowInputEvent::MouseWheelTicks(f64::MAX),
        ]
    );

    // AdjustVolumeTicks 側も MouseWheelTicks を跨いで合算せず、0/非有限値無視とオーバーフロー防止を行う
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.0));
    link.push_input_event(WindowInputEvent::MouseWheelTicks(-2.0));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.0));
    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::AdjustVolumeTicks(1.0),
            WindowInputEvent::MouseWheelTicks(-2.0),
            WindowInputEvent::AdjustVolumeTicks(1.0),
        ]
    );
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(0.0));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(f64::NAN));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(f64::INFINITY));
    assert!(link.drain_input_events().is_empty());
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(f64::MAX));
    link.push_input_event(WindowInputEvent::AdjustVolumeTicks(f64::MAX));
    assert_eq!(
        link.drain_input_events(),
        vec![
            WindowInputEvent::AdjustVolumeTicks(f64::MAX),
            WindowInputEvent::AdjustVolumeTicks(f64::MAX),
        ]
    );
}

/// P1-WIN-02: ControlWidget::Screenshot のヒット判定とポップオーバー展開中クリック分類を検証する。
/// （実 winit Window のマウス押下・解放イベントはヘッドレス環境で発火しないため別途手動確認。）
#[test]
fn p1_win_02_screenshot_widget_hit_test_and_action_dispatch() {
    let size = (480.0, 270.0);
    let layout = compute_control_bar_layout(size, false, false).expect("layout");
    let shot_rect = layout
        .widget_rect(ControlWidget::Screenshot)
        .expect("screenshot rect");

    let hit = hit_test_window_with_context(
        (
            shot_rect.x + shot_rect.width * 0.5,
            shot_rect.y + shot_rect.height * 0.5,
        ),
        &HitTestContext {
            window_size_logical: size,
            overlay_visible: true,
            fullscreen: false,
            maximized: false,
            is_live: false,
            has_hour: false,
            popover: None,
        },
    );
    assert_eq!(hit, HitZone::ControlBarWidget(ControlWidget::Screenshot));
    assert_eq!(
        classify_left_press_while_popover_open(hit),
        PopoverLeftPressDecision::DismissOutside
    );
}

/// OVM-WAKE-01: update_overlay_snapshot_state_changed が notify_wake を発火せず
/// state_wake_notify のみを呼び、同値更新ではどちらも呼ばないこと（M5 保護）。
#[test]
fn ovm_wake_01_state_changed_avoids_wake_repaint_and_handles_dedup() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let link = Arc::new(WindowPlaybackLink::new());
    let wake_count = Arc::new(AtomicUsize::new(0));
    let state_wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let state_cb = Arc::clone(&state_wake_count);
    link.set_wake_notify(Some(Arc::new(move || {
        wake_cb.fetch_add(1, Ordering::AcqRel);
    })));
    link.set_state_wake_notify(Some(Arc::new(move || {
        state_cb.fetch_add(1, Ordering::AcqRel);
    })));

    let rev0 = link.overlay_snapshot_revision();
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.lang = crate::model::OverlayLang::Ja;
    });
    assert_eq!(link.overlay_snapshot_revision(), rev0);
    assert_eq!(wake_count.load(Ordering::Acquire), 0);
    assert_eq!(state_wake_count.load(Ordering::Acquire), 0);

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.lang = crate::model::OverlayLang::En;
    });
    assert_eq!(link.overlay_snapshot_revision(), rev0 + 1);
    assert_eq!(wake_count.load(Ordering::Acquire), 0);
    assert_eq!(state_wake_count.load(Ordering::Acquire), 1);

    // 同値再送は起床ゼロ
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.lang = crate::model::OverlayLang::En;
    });
    assert_eq!(link.overlay_snapshot_revision(), rev0 + 1);
    assert_eq!(wake_count.load(Ordering::Acquire), 0);
    assert_eq!(state_wake_count.load(Ordering::Acquire), 1);
}

/// OVM-NAV-01: 歯車単一 Popover の遷移/維持/完了閉鎖の 3 分岐とホイール端数リセットを検証する。
#[test]
fn ovm_nav_01_settings_popover_three_way_branches_and_wheel_accum_reset() {
    use crate::overlay::{PopoverItemId, PopoverKind};

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "nav-test".to_string(), None);
    let size = (640.0, 400.0);
    app.overlay_visible = true;

    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));

    // 1) 階層遷移: 開いたまま scroll / wheel_accum / hover / press をリセット
    app.popover_scroll_offset = 2;
    app.popover_wheel_accum = -0.75;
    app.hovered_popover_item = Some(PopoverItemId::OpenAudioDevice);
    app.pressed_popover_item = Some(PopoverItemId::OpenAudioDevice);
    app.apply_popover_item_selection(PopoverItemId::OpenAudioDevice, size);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));
    assert_eq!(app.popover_scroll_offset, 0);
    assert_eq!(app.popover_wheel_accum, 0.0);
    assert_eq!(app.hovered_popover_item, None);
    assert_eq!(app.pressed_popover_item, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RefreshAudioDevices]
    );

    // 2) 維持アクション: loading 中は再読み込み重複抑止、非 loading 時は送出して維持
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = true;
    });
    app.apply_popover_item_selection(PopoverItemId::AudioDeviceRefresh, size);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));
    assert!(link.drain_input_events().is_empty());

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_loading = false;
        snap.audio_devices_loaded = true;
    });
    app.apply_popover_item_selection(PopoverItemId::AudioDeviceRefresh, size);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RefreshAudioDevices]
    );

    app.apply_popover_item_selection(PopoverItemId::BackToSettings, size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    app.apply_popover_item_selection(PopoverItemId::CycleAbLoop, size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::CycleAbLoop]
    );

    // 3) 完了閉鎖: AudioDeviceAuto / AudioDevice { rev, index }
    app.apply_popover_item_selection(PopoverItemId::OpenAudioDevice, size);
    assert!(
        link.drain_input_events().is_empty(),
        "loaded 済みなら自動再列挙しないこと"
    );
    app.apply_popover_item_selection(PopoverItemId::AudioDevice { rev: 5, index: 2 }, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::SelectAudioDevice { rev: 5, index: 2 }]
    );

    app.toggle_settings_popover(size);
    app.apply_popover_item_selection(PopoverItemId::AudioDeviceAuto, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::SelectAudioDeviceAuto]
    );

    // サブメニュー表示中でも歯車クリックで即閉鎖
    app.navigate_popover(PopoverKind::Speed, size);
    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, None);
}

/// OVM-WAKE-02: オーバーレイ非表示中における lang 変更は、状態バッジなしでは視覚キー世代を進めず、
/// 状態バッジ表示中には ControlBarVisualKey.lang を更新して世代を進めることを検証する。
#[test]
fn ovm_wake_02_lang_change_while_overlay_hidden_updates_keys_only_when_status_badge_active() {
    use crate::model::{OverlayLang, PlaybackStatusBadge};

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "lang-badge".to_string(), None);
    app.overlay_visible = false;
    app.last_scale_factor = 1.0;

    // 1) 状態バッジなし + オーバーレイ非表示では lang 変化でも control_bar は None で世代不変
    app.ensure_overlay_visual_keys(640, 360);
    let gen0 = app.cached_overlay_keys_gen;
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.lang = OverlayLang::En;
    });
    app.ensure_overlay_visual_keys(640, 360);
    assert_eq!(app.cached_overlay_keys_gen, gen0);
    assert!(app.cached_overlay_keys.control_bar.is_none());

    // 2) 状態バッジ表示中（Buffering）+ オーバーレイ非表示では lang 変化をキー反映して世代を進める
    app.displayed_status_badge = PlaybackStatusBadge::Buffering;
    app.ensure_overlay_visual_keys(640, 360);
    assert_eq!(
        app.cached_overlay_keys.control_bar.as_ref().map(|k| k.lang),
        Some(OverlayLang::En)
    );
    let gen_en = app.cached_overlay_keys_gen;

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.lang = OverlayLang::Ja;
    });
    app.ensure_overlay_visual_keys(640, 360);
    assert_eq!(
        app.cached_overlay_keys.control_bar.as_ref().map(|k| k.lang),
        Some(OverlayLang::Ja)
    );
    assert_ne!(app.cached_overlay_keys_gen, gen_en);
}

/// P2-WIN-004: ポップオーバー開口中のスナップショット更新（音声出力先の非同期列挙完了・再読み込み・減少・スクロール縮小）で
/// `sync_overlay_snapshot_revision` → `validate_open_popover_for_size` が
/// 静止カーソル下の `hovered_popover_item` と再描画要求を追従・解除することを検証する。
#[test]
fn p2_win_004_popover_snapshot_update_resyncs_hovered_item() {
    use crate::model::OverlayAudioDevice;
    use crate::overlay::{PopoverItemId, PopoverKind};

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(60.0);
        snap.is_live = false;
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "popover-hover-sync".to_string(), None);
    let size = (640.0, 360.0);
    app.last_scale_factor = 1.0;
    app.pending_resize = Some((640, 360));

    // 1) VOD 歯車メニューを開き、AudioDevice サブメニューへ遷移する
    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    app.apply_popover_item_selection(PopoverItemId::OpenAudioDevice, size);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));

    // 2) 空一覧 3 行の AudioDeviceRefresh 行中央に静止カーソルを置く
    //    （Phase 3 で SettingsRoot 行数が増えたため、AudioDevice 側の実レイアウト行を基準にする）
    let snap0 = link.overlay_snapshot();
    let audio_layout = app
        .current_popover_layout(size, &snap0, false)
        .expect("AudioDevice layout");
    let refresh_row = audio_layout
        .items
        .iter()
        .find(|row| row.id == PopoverItemId::AudioDeviceRefresh)
        .expect("AudioDeviceRefresh row");
    let stationary_cursor = (
        refresh_row.rect.x + refresh_row.rect.width / 2.0,
        refresh_row.rect.y + refresh_row.rect.height / 2.0,
    );
    app.last_cursor_logical = Some(stationary_cursor);
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert_eq!(
        app.hovered_popover_item,
        Some(PopoverItemId::AudioDeviceRefresh)
    );
    app.ensure_overlay_visual_keys(640, 360);
    app.last_drawn_overlay_visible = true;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.force_repaint = false;
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();

    // 3) 非同期列挙完了で実デバイス 2 件が追加され上方向へ拡張 -> 静止カーソル下は index 0 へ追従し再描画を要求する
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices = vec![
            OverlayAudioDevice {
                name: "dev-0".to_string(),
                description: "Speaker 0".to_string(),
            },
            OverlayAudioDevice {
                name: "dev-1".to_string(),
                description: "Headset 1".to_string(),
            },
        ];
        snap.audio_devices_rev = 1;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));
    assert_eq!(
        app.hovered_popover_item,
        Some(PopoverItemId::AudioDevice { rev: 1, index: 0 })
    );
    assert!(app.force_repaint);

    // 4) 再読み込み完了で rev のみ更新 -> 同じ静止カーソル位置で新 rev の項目へ追従する
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_rev = 2;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(
        app.hovered_popover_item,
        Some(PopoverItemId::AudioDevice { rev: 2, index: 0 })
    );

    // 5) 5 行構成の最上段（BackToSettings）へカーソルを移した状態でデバイス消失により 3 行へ縮小
    //    -> ポップオーバー上端がカーソルより下へ退くため hovered_popover_item が解除される
    let snap5 = link.overlay_snapshot();
    let expanded_layout = app
        .current_popover_layout(size, &snap5, false)
        .expect("expanded AudioDevice layout");
    let back_row = expanded_layout
        .items
        .iter()
        .find(|row| row.id == PopoverItemId::BackToSettings)
        .expect("BackToSettings row");
    app.last_cursor_logical = Some((
        back_row.rect.x + back_row.rect.width / 2.0,
        back_row.rect.y + back_row.rect.height / 2.0,
    ));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert_eq!(
        app.hovered_popover_item,
        Some(PopoverItemId::BackToSettings)
    );

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices.clear();
        snap.audio_devices_rev = 3;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.open_popover, Some(PopoverKind::AudioDevice));
    assert_eq!(app.hovered_popover_item, None);
    assert_eq!(app.hovered_button, None);
    assert_eq!(app.hovered_control, None);

    // 6) スクロール済みの多件数一覧から 2 件へ縮小した際は popover_scroll_offset がクランプされ
    //    静止カーソル下の行へ hovered_popover_item が追従する
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices = (0..12)
            .map(|i| OverlayAudioDevice {
                name: format!("dev-{i}"),
                description: format!("Device {i}"),
            })
            .collect();
        snap.audio_devices_rev = 4;
    });
    app.popover_scroll_offset = 4;
    app.sync_overlay_snapshot_revision(false);
    let snap6 = link.overlay_snapshot();
    let scrolled_layout = app
        .current_popover_layout(size, &snap6, false)
        .expect("scrolled AudioDevice layout");
    assert!(scrolled_layout.scroll_offset > 0);
    let scrolled_bottom_row = scrolled_layout.items.last().expect("scrolled bottom row");
    app.last_cursor_logical = Some((
        scrolled_bottom_row.rect.x + scrolled_bottom_row.rect.width / 2.0,
        scrolled_bottom_row.rect.y + scrolled_bottom_row.rect.height / 2.0,
    ));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert_eq!(app.hovered_popover_item, Some(scrolled_bottom_row.id));

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices.truncate(2);
        snap.audio_devices_rev = 5;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.popover_scroll_offset, 0);
    assert_eq!(
        app.hovered_popover_item,
        Some(PopoverItemId::AudioDevice { rev: 5, index: 1 })
    );
}

/// P2-WIN-005: カーソル窓外でポップオーバーが開いている最中にスナップショット更新経由で自動閉鎖し
/// `overlay_visible` が `true -> false` へ遷移した場合も、再描画要求（`force_repaint`）が発行されること。
/// また、元々非表示かつ状態バッジなしでは再描画要求を発行しないことも確認する。
#[test]
fn p2_win_005_snapshot_update_auto_close_requests_repaint_when_overlay_hides() {
    use crate::overlay::PopoverKind;

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(60.0);
        snap.is_live = false;
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "popover-autoclose".to_string(), None);
    let size = (640.0, 360.0);
    app.last_scale_factor = 1.0;
    app.pending_resize = Some((640, 360));

    // カーソル窓外でもポップオーバー開口中は overlay_visible = true
    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    app.last_cursor_logical = None;
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert!(app.overlay_visible);

    app.ensure_overlay_visual_keys(640, 360);
    app.last_drawn_overlay_visible = true;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();
    app.force_repaint = false;

    // 3 行未満の高さへ変化した状態でスナップショット更新 -> 自動閉鎖で overlay_visible = false でも再描画要求される
    app.pending_resize = Some((480, 180));
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_rev = 1;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.open_popover, None);
    assert!(!app.overlay_visible);
    assert_eq!(app.hovered_popover_item, None);
    assert!(
        app.force_repaint,
        "overlay_visible が true -> false へ遷移したときは残留防止のため再描画を要求すること"
    );

    // 非表示かつ状態バッジなしのスナップショット更新では再描画を要求しない
    app.force_repaint = false;
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.audio_devices_rev = 2;
    });
    app.sync_overlay_snapshot_revision(false);
    assert!(!app.force_repaint);
}

/// P3-WIN-01: Phase 3 歯車メニュー操作（OpenQuality 遷移・wheel_accum リセット、
/// CycleLoop 維持、QualityOption / CopyLink / AddBookmark の完了閉鎖）を検証する。
#[test]
fn p3_win_01_quality_submenu_and_settings_root_actions() {
    use crate::model::{OverlayLoopMode, OverlayQualityOption};
    use crate::overlay::{PopoverItemId, PopoverKind};
    use crate::window::link::WindowInputEvent;

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(120.0);
        snap.is_live = false;
        snap.quality_options = vec![
            OverlayQualityOption {
                format: "bv*[height<=1080]+ba".to_string(),
                label: "1080p".to_string(),
                selected: true,
            },
            OverlayQualityOption {
                format: "bv*+ba/b".to_string(),
                label: "Best".to_string(),
                selected: false,
            },
        ];
        snap.quality_options_rev = 7;
        snap.loop_mode = OverlayLoopMode::None;
        snap.can_bookmark = true;
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "p3-popover".to_string(), None);
    let size = (640.0, 400.0);
    app.last_scale_factor = 1.0;

    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));

    // OpenQuality: 遷移して閉じず、wheel_accum がリセットされる
    app.popover_scroll_offset = 2;
    app.popover_wheel_accum = 0.75;
    app.apply_popover_item_selection(PopoverItemId::OpenQuality, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Quality));
    assert_eq!(app.popover_scroll_offset, 0);
    assert_eq!(app.popover_wheel_accum, 0.0);

    // QualityOption: SelectQuality 送出 + 完了閉鎖
    app.apply_popover_item_selection(PopoverItemId::QualityOption { rev: 7, index: 1 }, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::SelectQuality { rev: 7, index: 1 }]
    );

    // CycleLoop: 閉じずに RequestCycleLoop を送出
    app.toggle_settings_popover(size);
    app.apply_popover_item_selection(PopoverItemId::CycleLoop, size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RequestCycleLoop]
    );

    // CopyLink: RequestCopyLink 送出 + 完了閉鎖
    app.apply_popover_item_selection(PopoverItemId::CopyLink, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RequestCopyLink]
    );

    // AddBookmark: RequestAddBookmark 送出 + 完了閉鎖
    app.toggle_settings_popover(size);
    app.apply_popover_item_selection(PopoverItemId::AddBookmark, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RequestAddBookmark]
    );

    // Quality 展開中に quality_options が空へ変化すると自動閉鎖し、再描画を要求する
    app.navigate_popover(PopoverKind::Quality, size);
    assert_eq!(app.open_popover, Some(PopoverKind::Quality));
    app.pending_resize = Some((640, 400));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    assert!(app.overlay_visible);
    app.ensure_overlay_visual_keys(640, 400);
    app.last_drawn_overlay_visible = true;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.force_repaint = false;
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.quality_options.clear();
        snap.quality_options_rev = snap.quality_options_rev.wrapping_add(1);
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.open_popover, None);
    assert!(!app.overlay_visible);
    assert!(app.force_repaint);

    // quality_options が空のまま直接 Quality を開こうとしても開かない
    app.navigate_popover(PopoverKind::Quality, size);
    assert_eq!(app.open_popover, None);

    // P4-WIN-01: オーバーレイ非表示時の sponsor_segments 更新で request_redraw が増えないこと（M5 = 0.0）
    app.overlay_visible = false;
    app.test_redraw_request_count = 0;
    app.last_drawn_overlay_visible = false;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.sponsor_segments = vec![crate::model::OverlaySponsorSegment {
            start: 10.0,
            end: 30.0,
            color_rgb: 0x00D400,
            label: "Sponsor (Skip)".to_string(),
        }];
        snap.can_chat_popout = true;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.test_redraw_request_count, 0);

    // P4-WIN-02: ChatPopout クリックで RequestChatPopout 送出 + 完了閉鎖
    app.toggle_settings_popover(size);
    app.apply_popover_item_selection(PopoverItemId::ChatPopout, size);
    assert_eq!(app.open_popover, None);
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RequestChatPopout]
    );

    // P4-WIN-03: SettingsRoot 開口中の can_chat_popout: true -> false 変化時の再検証
    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    app.pending_resize = Some((640, 400));
    app.refresh_hover_and_hide_deadline(size, 1.0, 640);
    app.ensure_overlay_visual_keys(640, 400);
    assert!(app
        .cached_overlay_keys
        .popover
        .as_ref()
        .is_some_and(|p| p.items.iter().any(|i| i.id == PopoverItemId::ChatPopout)));
    app.last_drawn_overlay_visible = true;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.force_repaint = false;
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();
    link.update_overlay_snapshot_state_changed(|snap| {
        snap.can_chat_popout = false;
    });
    app.sync_overlay_snapshot_revision(false);
    app.ensure_overlay_visual_keys(640, 400);
    assert!(app
        .cached_overlay_keys
        .popover
        .as_ref()
        .is_some_and(|p| p.items.iter().all(|i| i.id != PopoverItemId::ChatPopout)));
    assert!(app.force_repaint);
}

/// P4-WIN-04: 非整数 DPI（125%/150%）での視覚帯ホバー判定一致、秒境界 `10.9999 -> 10` の
/// ラベル非誤ヒット、および同一 `x_px` 内 `preview_ms` 変化時のラベル追従を検証する。
#[test]
fn p4_win_04_fractional_dpi_hover_band_and_second_boundary() {
    use crate::model::OverlaySponsorSegment;
    use crate::overlay::{
        compute_control_bar_layout, quantize_sponsor_bands_with_indices, ControlWidget,
    };

    // 1) 非整数 track_x_px (15.25 px @ scale=1.25) 上での左端・中間帯の丸めズレ回帰防止
    let track = crate::overlay::LogicalRect {
        x: 12.2,
        y: 0.0,
        width: 80.0,
        height: 16.0,
    };
    let scale = 1.25;
    let track_w_px = track.width * scale; // 100.0
    let segs = vec![
        OverlaySponsorSegment {
            start: 0.5,
            end: 0.501,
            color_rgb: 0x00D400,
            label: "Edge".to_string(),
        },
        OverlaySponsorSegment {
            start: 10.0,
            end: 10.001,
            color_rgb: 0x0080FF,
            label: "Mid".to_string(),
        },
    ];
    let bands = quantize_sponsor_bands_with_indices(&segs, Some(100.0), track_w_px, scale);
    assert_eq!(bands[0].0.start_px, 0);
    assert_eq!(bands[1].0.start_px, 10);

    // 物理座標 15.30 px（帯 [15.25, 18.25) 内）: round(15.30)=15 だが rel_x=0.05 -> rel_x_px=Some(0) でヒット
    let edge_preview = super::overlay_sync::HoverSeekPreview::from_track_pos(
        track,
        0.05,
        15.30 / scale,
        scale,
        200,
    );
    assert_eq!(edge_preview.x_px, 15);
    assert_eq!(edge_preview.rel_x_px, Some(0));
    assert_eq!(
        crate::overlay::resolve_hover_sponsor_label(
            &segs,
            &bands,
            edge_preview.preview_sec_f64(),
            edge_preview.rel_x_px,
        ),
        Some("Edge".to_string())
    );

    // 物理座標 25.30 px（帯 [25.25, 28.25) 内）: round(25.30)=25 だが rel_x=10.05 -> rel_x_px=Some(10) でヒット
    let mid_preview = super::overlay_sync::HoverSeekPreview::from_track_pos(
        track,
        10.05,
        25.30 / scale,
        scale,
        200,
    );
    assert_eq!(mid_preview.x_px, 25);
    assert_eq!(mid_preview.rel_x_px, Some(10));
    assert_eq!(
        crate::overlay::resolve_hover_sponsor_label(
            &segs,
            &bands,
            mid_preview.preview_sec_f64(),
            mid_preview.rel_x_px,
        ),
        Some("Mid".to_string())
    );

    // 帯外（track_x_px = 15.75, 帯 [25.75, 28.75), 物理 25.60 -> round=26 でも rel_x=-0.15/9.85 で非ヒット）
    let track_hi = crate::overlay::LogicalRect {
        x: 12.6,
        y: 0.0,
        width: 80.0,
        height: 16.0,
    };
    let miss_preview = super::overlay_sync::HoverSeekPreview::from_track_pos(
        track_hi,
        9.85,
        25.60 / scale,
        scale,
        200,
    );
    assert_eq!(miss_preview.x_px, 26);
    assert_eq!(miss_preview.rel_x_px, Some(9));
    assert_eq!(
        crate::overlay::resolve_hover_sponsor_label(
            &segs,
            &bands,
            miss_preview.preview_sec_f64(),
            miss_preview.rel_x_px,
        ),
        None
    );

    // 2) 秒境界 10.9999 -> preview_sec=10 / preview_sec_f64=10.999（区間 [11.0, 20.0] を誤ヒットしない）
    let sponsor_seg = OverlaySponsorSegment {
        start: 11.0,
        end: 20.0,
        color_rgb: 0x00D400,
        label: "Sponsor".to_string(),
    };
    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(100.0);
        snap.is_live = false;
        snap.sponsor_segments = vec![sponsor_seg.clone()];
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "p4-win-04".to_string(), None);
    app.last_scale_factor = 1.0;
    app.pending_resize = Some((640, 360));
    app.overlay_visible = true;
    let ctrl_track = compute_control_bar_layout((640.0, 360.0), false, false)
        .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
        .expect("track");
    let ctrl_bands = quantize_sponsor_bands_with_indices(
        std::slice::from_ref(&sponsor_seg),
        Some(100.0),
        ctrl_track.width,
        1.0,
    );
    let band_start = ctrl_bands[0].0.start_px;
    assert!(band_start > 0);
    // 視覚帯直前（rel_x_px = band_start - 1）に固定し、時刻判定のみで境界と同一 x_px 更新を検証する
    let outside_band_x = ctrl_track.x + f64::from(band_start - 1) + 0.2;
    let before_boundary = super::overlay_sync::HoverSeekPreview::from_track_pos(
        ctrl_track,
        10.9999,
        outside_band_x,
        1.0,
        640,
    );
    assert_eq!(before_boundary.preview_sec(), 10);
    assert_eq!(before_boundary.preview_sec_f64(), 10.999);
    assert_eq!(before_boundary.rel_x_px, Some(band_start - 1));
    app.hover_seek_preview = Some(before_boundary);
    app.ensure_overlay_visual_keys(640, 360);
    let bar_before = app.cached_overlay_keys.control_bar.as_ref().unwrap();
    assert_eq!(bar_before.hover_preview_sec, Some(10));
    assert_eq!(bar_before.hover_sponsor_label, None);

    // 同一 x_px・同一 rel_x_px のまま preview_ms のみ区間内（11.5s）へ進んだ場合もラベルが追従更新されること
    app.hover_seek_preview = Some(super::overlay_sync::HoverSeekPreview::from_track_pos(
        ctrl_track,
        11.5,
        outside_band_x,
        1.0,
        640,
    ));
    assert_eq!(app.hover_seek_preview.unwrap().x_px, before_boundary.x_px);
    assert_eq!(
        app.hover_seek_preview.unwrap().rel_x_px,
        before_boundary.rel_x_px
    );
    app.ensure_overlay_visual_keys(640, 360);
    let bar_after = app.cached_overlay_keys.control_bar.as_ref().unwrap();
    assert_eq!(bar_after.hover_preview_sec, Some(11));
    assert_eq!(bar_after.hover_sponsor_label.as_deref(), Some("Sponsor"));
}

/// P4-WIN-05: 狭高ウィンドウ (480x270) で SettingsRoot を末尾までスクロール中に
/// `can_chat_popout` が `true -> false` へ変化したとき、オフセットがクランプされ項目が整合すること。
#[test]
fn p4_win_05_settings_root_scroll_clamps_when_chat_popout_disappears() {
    use crate::model::OverlayQualityOption;
    use crate::overlay::{PopoverItemId, PopoverKind};

    let link = Arc::new(WindowPlaybackLink::new());
    link.update_overlay_snapshot(|snap| {
        snap.duration = Some(120.0);
        snap.is_live = false;
        snap.can_bookmark = true;
        snap.can_chat_popout = true;
        snap.quality_options = vec![OverlayQualityOption {
            format: "best".to_string(),
            label: "Best".to_string(),
            selected: true,
        }];
    });
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "p4-win-05".to_string(), None);
    let size = (480.0, 270.0);
    app.last_scale_factor = 1.0;
    app.pending_resize = Some((480, 270));
    app.toggle_settings_popover(size);
    assert_eq!(app.open_popover, Some(PopoverKind::SettingsRoot));
    // 9 項目中 5 行表示 → 末尾オフセットは 4
    app.popover_scroll_offset = 4;
    app.refresh_hover_and_hide_deadline(size, 1.0, 480);
    app.ensure_overlay_visual_keys(480, 270);
    let pop_before = app.cached_overlay_keys.popover.as_ref().unwrap();
    assert_eq!(pop_before.items.len(), 5);
    assert_eq!(
        pop_before.items.last().unwrap().id,
        PopoverItemId::ChatPopout
    );

    app.last_drawn_overlay_visible = true;
    app.last_drawn_overlay_keys_gen = Some(app.cached_overlay_keys_gen);
    app.force_repaint = false;
    app.last_seen_overlay_snapshot_revision = link.overlay_snapshot_revision();

    link.update_overlay_snapshot_state_changed(|snap| {
        snap.can_chat_popout = false;
    });
    app.sync_overlay_snapshot_revision(false);
    assert_eq!(app.popover_scroll_offset, 3);
    assert!(app.force_repaint);

    app.ensure_overlay_visual_keys(480, 270);
    let pop_after = app.cached_overlay_keys.popover.as_ref().unwrap();
    assert_eq!(pop_after.items.len(), 5);
    assert!(pop_after
        .items
        .iter()
        .all(|i| i.id != PopoverItemId::ChatPopout));
    assert_eq!(
        pop_after.items.last().unwrap().id,
        PopoverItemId::AddBookmark
    );
}
