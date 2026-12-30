use super::*;
use crate::subtitle::shared_system_font;

#[test]
fn p11_hit_001_six_stage_hit_test_and_non_overlapping_boundaries() {
    let size = (480.0, 270.0);

    // 1. Resize: 上辺 6 px、左右下 8 px、四隅 14x14 px の L 字帯
    assert_eq!(
        hit_test_window((240.0, 0.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::North)
    );
    assert_eq!(
        hit_test_window((240.0, 5.9), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::North)
    );
    assert_eq!(
        hit_test_window((240.0, 262.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::South)
    );
    assert_eq!(
        hit_test_window((7.9, 135.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::West)
    );
    assert_eq!(
        hit_test_window((472.0, 135.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::East)
    );
    assert_eq!(
        hit_test_window((13.9, 2.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::NorthWest)
    );
    assert_eq!(
        hit_test_window((2.0, 13.9), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::NorthWest)
    );
    assert_eq!(
        hit_test_window((466.0, 2.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::NorthEast)
    );
    assert_eq!(
        hit_test_window((475.0, 13.9), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::NorthEast)
    );
    assert_eq!(
        hit_test_window((13.0, 265.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::SouthWest)
    );
    assert_eq!(
        hit_test_window((475.0, 256.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::SouthEast)
    );

    // 2. Popover: リサイズ帯の内側にあるポップオーバーは他 UI より優先される
    let popover = PopoverLayout {
        kind: PopoverKind::Speed,
        rect: LogicalRect {
            x: 200.0,
            y: 80.0,
            width: 120.0,
            height: 60.0,
        },
        items: vec![PopoverItemLayout {
            id: PopoverItemId::Speed(125),
            rect: LogicalRect {
                x: 200.0,
                y: 84.0,
                width: 120.0,
                height: 26.0,
            },
        }],
        total_items: 1,
        visible_items: 1,
        scroll_offset: 0,
        max_scroll_offset: 0,
    };
    let ctx = HitTestContext {
        window_size_logical: size,
        overlay_visible: true,
        fullscreen: false,
        maximized: false,
        is_live: false,
        has_hour: false,
        popover: Some(&popover),
    };
    assert_eq!(
        hit_test_window_with_context((250.0, 95.0), &ctx),
        HitZone::PopoverItem(PopoverItemId::Speed(125))
    );
    assert_eq!(
        hit_test_window_with_context((250.0, 130.0), &ctx),
        HitZone::PopoverBackground
    );

    // 3. TitleBarButton: Close ボタン (x = 444..472, y = 6..30) の全四隅付近は Zone 1 と非重複
    let title_layout = compute_title_bar_layout(size.0);
    assert_eq!(title_layout.buttons.len(), 3);
    let close = title_layout
        .buttons
        .iter()
        .find(|b| b.button == TitleBarButton::Close)
        .expect("Close button");
    assert!((close.rect.x - 444.0).abs() < 1e-6);
    assert!((close.rect.y - 6.0).abs() < 1e-6);
    assert_eq!(
        hit_test_window((471.5, 6.5), size, true, false, false, false, false),
        HitZone::TitleBarButton(TitleBarButton::Close)
    );
    assert_eq!(
        hit_test_window((472.0, 10.0), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::NorthEast)
    );
    assert_eq!(
        hit_test_window((460.0, 5.9), size, true, false, false, false, false),
        HitZone::Resize(ResizeEdge::North)
    );
    for item in &title_layout.buttons {
        let cx = item.rect.x + item.rect.width * 0.5;
        let cy = item.rect.y + item.rect.height * 0.5;
        assert_eq!(
            hit_test_window((cx, cy), size, true, false, false, false, false),
            HitZone::TitleBarButton(item.button)
        );
    }

    // 4. ControlBarWidget & ControlBarBackground: 下辺リサイズ帯 (y >= 262) と非重複
    let ctrl_layout = compute_control_bar_layout(size, false, false).expect("control bar layout");
    for item in &ctrl_layout.widgets {
        assert!(
            item.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL,
            "左リサイズ帯と非重複: {:?}",
            item
        );
        assert!(
            item.rect.right() <= size.0 - RESIZE_SIDE_BOTTOM_LOGICAL,
            "右リサイズ帯と非重複: {:?}",
            item
        );
        assert!(
            item.rect.bottom() <= size.1 - RESIZE_SIDE_BOTTOM_LOGICAL,
            "下リサイズ帯と非重複: {:?}",
            item
        );
        let cx = item.rect.x + item.rect.width * 0.5;
        let cy = item.rect.y + item.rect.height * 0.5;
        assert_eq!(
            hit_test_window((cx, cy), size, true, false, false, false, false),
            HitZone::ControlBarWidget(item.widget)
        );
    }
    // 下部バー内の空白部（下段中央）は ControlBarBackground に吸収され VideoCanvas に落ちない
    assert_eq!(
        hit_test_window(
            (300.0, size.1 - 20.0),
            size,
            true,
            false,
            false,
            false,
            false
        ),
        HitZone::ControlBarBackground
    );
    // ライブ時は SeekTrack ではなく JumpToLive にヒットする
    let live_layout = compute_control_bar_layout(size, true, false).expect("live layout");
    assert!(live_layout.widget_rect(ControlWidget::SeekTrack).is_none());
    let jump_rect = live_layout
        .widget_rect(ControlWidget::JumpToLive)
        .expect("JumpToLive widget");
    assert_eq!(
        hit_test_window(
            (jump_rect.x + 10.0, jump_rect.y + 10.0),
            size,
            true,
            false,
            false,
            true,
            false
        ),
        HitZone::ControlBarWidget(ControlWidget::JumpToLive)
    );

    // 5. TitleBarDrag: タイトルバー領域のボタン外 (y = 6..36)
    assert_eq!(
        hit_test_window((100.0, 18.0), size, true, false, false, false, false),
        HitZone::TitleBarDrag
    );
    assert_eq!(
        hit_test_window((460.0, 32.0), size, true, false, false, false, false),
        HitZone::TitleBarDrag
    );

    // 6. VideoCanvas: 中央映像領域
    assert_eq!(
        hit_test_window((100.0, 120.0), size, true, false, false, false, false),
        HitZone::VideoCanvas
    );

    // オーバーレイ非表示時は上端・下端とも VideoCanvas へ落ちる
    assert_eq!(
        hit_test_window((458.0, 18.0), size, false, false, false, false, false),
        HitZone::VideoCanvas
    );
    assert_eq!(
        hit_test_window(
            (24.0, size.1 - 20.0),
            size,
            false,
            false,
            false,
            false,
            false
        ),
        HitZone::VideoCanvas
    );

    // フルスクリーン・最大化時は Resize が無効化される
    assert_eq!(
        hit_test_window((240.0, 2.0), size, true, true, false, false, false),
        HitZone::TitleBarDrag
    );
    assert_eq!(
        hit_test_window((2.0, 135.0), size, true, true, false, false, false),
        HitZone::VideoCanvas
    );
    assert_eq!(
        hit_test_window((475.0, 265.0), size, false, false, true, false, false),
        HitZone::VideoCanvas
    );

    // クライアント領域外の座標はすべて VideoCanvas
    for out_pos in [
        (-1.0, -1.0),
        (-5.0, 18.0),
        (240.0, -2.0),
        (480.0, 18.0),
        (240.0, 270.0),
    ] {
        assert!(!is_pos_in_window(out_pos, size));
        assert_eq!(
            hit_test_window(out_pos, size, true, false, false, false, false),
            HitZone::VideoCanvas
        );
    }
}

#[test]
fn p11_ovl_001_width_fallback_ellipsis_and_cache_reuse() {
    // >= 200 px: タイトル + 3 ボタン（D3: フルスクリーンは下部バーへ移設）
    let wide = compute_title_bar_layout(240.0);
    assert!(wide.show_title);
    assert!(wide.title_rect.is_some());
    assert_eq!(
        wide.buttons.iter().map(|b| b.button).collect::<Vec<_>>(),
        vec![
            TitleBarButton::ToggleOntop,
            TitleBarButton::Minimize,
            TitleBarButton::Close,
        ]
    );

    // 106..200 px (例: 140 px): タイトル非表示 + 3 ボタン維持
    let medium = compute_title_bar_layout(140.0);
    assert!(!medium.show_title);
    assert!(medium.title_rect.is_none());
    assert_eq!(medium.buttons.len(), 3);

    // < 106 px: 生存優先順 Close > ToggleOntop > Minimize
    let narrow_2 = compute_title_bar_layout(90.0);
    assert_eq!(
        narrow_2
            .buttons
            .iter()
            .map(|b| b.button)
            .collect::<Vec<_>>(),
        vec![TitleBarButton::ToggleOntop, TitleBarButton::Close]
    );

    let narrow_1 = compute_title_bar_layout(50.0);
    assert_eq!(
        narrow_1
            .buttons
            .iter()
            .map(|b| b.button)
            .collect::<Vec<_>>(),
        vec![TitleBarButton::Close]
    );

    // タイトル省略（システムフォントが利用可能な環境で実測省略を確認）
    if let Ok(font) = shared_system_font() {
        let long_title = "Very Long Video Title For Truncation Verification 1234567890";
        let truncated = truncate_title_with_ellipsis(&font, long_title, 13.0, 60.0);
        assert!(
            truncated.ends_with('…'),
            "長いタイトルは末尾が … で省略されること: {truncated:?}"
        );
        assert!(truncated.len() < long_title.len());
        let exact = truncate_title_with_ellipsis(&font, "Hi", 13.0, 200.0);
        assert_eq!(exact, "Hi");
    }

    // TitleBarVisualKey 差分キャッシュ: 同一キーで再ラスタライズ 0 回
    let mut cache = TitleBarOverlayCache::new();
    let key = TitleBarVisualKey {
        surface_width: 480,
        bar_height_px: 36,
        scale_milli: 1000,
        title: "Sample Video Title".to_string(),
        ontop: true,
        hovered_button: None,
        pressed_button: None,
    };
    let first = cache.ensure_rendered(key.clone()).expect("first render");
    assert_eq!(first.width, 480);
    assert_eq!(first.height, 36);
    assert_eq!(first.rgba.len(), 480 * 36 * 4);
    let first_rev = first.revision;
    assert_eq!(cache.rasterize_count(), 1);

    let second = cache.ensure_rendered(key.clone()).expect("cached render");
    assert_eq!(second.revision, first_rev);
    assert_eq!(cache.rasterize_count(), 1);

    // Close ボタンホバー時は #D93025 で塗られる
    let mut hover_key = key;
    hover_key.hovered_button = Some(TitleBarButton::Close);
    let third = cache.ensure_rendered(hover_key).expect("hover render");
    assert!(third.revision > first_rev);
    let idx = (10 * 480 + 447) * 4;
    assert!(
        third.rgba[idx] > 180 && third.rgba[idx + 1] < 70 && third.rgba[idx + 2] < 60,
        "Close ホバー背景が赤系 (#D93025) になること: {:?}",
        &third.rgba[idx..idx + 4]
    );
    assert_eq!(cache.rasterize_count(), 2);
}

#[test]
fn control_bar_quantization_coordinates_and_cache_reuse() {
    assert_eq!(format_timestamp_seconds(0), "00:00");
    assert_eq!(format_timestamp_seconds(65), "01:05");
    assert_eq!(format_timestamp_seconds(3661), "1:01:01");
    assert_eq!(format_time_display(65, Some(300)), "01:05 / 05:00");
    assert_eq!(format_time_display(65, None), "01:05");

    assert_eq!(quantize_position_sec(12.9), 12);
    assert_eq!(quantize_position_sec(-1.0), 0);
    assert_eq!(quantize_volume_percent(99.6), 100);
    assert_eq!(quantize_volume_percent(150.0), 130);
    assert_eq!(quantize_speed_centi(1.25), 125);
    assert_eq!(quantize_seek_fill_px(50.0, Some(100.0), 200.0), 100);

    let track = LogicalRect {
        x: 12.0,
        y: 212.0,
        width: 200.0,
        height: 20.0,
    };
    assert!((seek_ratio_at_x(track, 12.0) - 0.0).abs() < 1e-6);
    assert!((seek_ratio_at_x(track, 112.0) - 0.5).abs() < 1e-6);
    assert!((seek_ratio_at_x(track, 260.0) - 1.0).abs() < 1e-6);

    let vol_track = LogicalRect {
        x: 76.0,
        y: 236.0,
        width: 72.0,
        height: 26.0,
    };
    assert_eq!(volume_percent_at_x(vol_track, 76.0), 0.0);
    assert_eq!(volume_percent_at_x(vol_track, 112.0), 65.0);
    assert_eq!(volume_percent_at_x(vol_track, 200.0), 130.0);

    let mut cache = ControlBarOverlayCache::new();
    let key = ControlBarVisualKey {
        surface_width: 640,
        surface_height: 360,
        bar_height_px: 64,
        scale_milli: 1000,
        paused: false,
        is_live: false,
        position_sec: 30,
        duration_sec: Some(120),
        seek_fill_px: 120,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 80,
        muted: false,
        lang: crate::model::OverlayLang::Ja,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: crate::model::PlaybackStatusBadge::None,
    };
    let first = cache
        .ensure_rendered(key.clone())
        .expect("first control bar");
    assert_eq!(first.width, 640);
    assert_eq!(first.height, 64);
    assert_eq!(first.rgba.len(), 640 * 64 * 4);
    let rev1 = first.revision;
    assert_eq!(cache.rasterize_count(), 1);

    // 同一キー再呼び出しでは再ラスタライズ 0 回
    let second = cache
        .ensure_rendered(key.clone())
        .expect("cached control bar");
    assert_eq!(second.revision, rev1);
    assert_eq!(cache.rasterize_count(), 1);

    // ミュート切替で再ラスタライズ 1 回増加
    let mut muted_key = key;
    muted_key.muted = true;
    let third = cache.ensure_rendered(muted_key).expect("muted control bar");
    assert!(third.revision > rev1);
    assert_eq!(cache.rasterize_count(), 2);
}

#[test]
fn control_bar_five_tier_responsive_degradation_and_non_overlap() {
    let has_widget = |layout: &ControlBarLayout, w: ControlWidget| layout.widget_rect(w).is_some();

    // 1) >= 480 px (通常): 全コントロール + 経過/総尺
    let normal = compute_control_bar_layout((480.0, 270.0), false, true).expect("normal");
    assert!(normal.time_rect.is_some());
    assert!(normal.show_duration);
    assert!(normal.volume_label_rect.is_some());
    for w in [
        ControlWidget::SeekTrack,
        ControlWidget::PlayPause,
        ControlWidget::SkipBack,
        ControlWidget::SkipForward,
        ControlWidget::Mute,
        ControlWidget::VolumeTrack,
        ControlWidget::Screenshot,
        ControlWidget::SettingsButton,
        ControlWidget::Fullscreen,
    ] {
        assert!(has_widget(&normal, w), "normal tier should have {w:?}");
    }

    // ライブ通常幅では SkipBack / SkipForward は省略される
    let normal_live = compute_control_bar_layout((480.0, 270.0), true, false).expect("normal live");
    assert!(!has_widget(&normal_live, ControlWidget::SkipBack));
    assert!(!has_widget(&normal_live, ControlWidget::SkipForward));
    assert!(has_widget(&normal_live, ControlWidget::JumpToLive));
    assert!(has_widget(&normal_live, ControlWidget::Screenshot));
    assert!(has_widget(&normal_live, ControlWidget::SettingsButton));

    // 2) 360..480 px (中幅): 前後スキップ省略、それ以外は維持
    let medium = compute_control_bar_layout((360.0, 270.0), false, true).expect("medium");
    assert!(medium.time_rect.is_some());
    assert!(medium.show_duration);
    assert!(medium.volume_label_rect.is_some());
    assert!(!has_widget(&medium, ControlWidget::SkipBack));
    assert!(!has_widget(&medium, ControlWidget::SkipForward));
    assert!(has_widget(&medium, ControlWidget::VolumeTrack));
    assert!(has_widget(&medium, ControlWidget::Screenshot));
    assert!(has_widget(&medium, ControlWidget::SettingsButton));
    assert!(has_widget(&medium, ControlWidget::Fullscreen));

    // 3) 280..360 px (狭幅): 経過時刻のみ（総尺省略）、音量トラック省略、数値・右側 3 ボタン維持
    let narrow = compute_control_bar_layout((280.0, 270.0), false, false).expect("narrow");
    assert!(narrow.time_rect.is_some());
    assert!(!narrow.show_duration);
    assert!(!has_widget(&narrow, ControlWidget::VolumeTrack));
    assert!(narrow.volume_label_rect.is_some());
    assert!(has_widget(&narrow, ControlWidget::Mute));
    assert!(has_widget(&narrow, ControlWidget::Screenshot));
    assert!(has_widget(&narrow, ControlWidget::SettingsButton));
    assert!(has_widget(&narrow, ControlWidget::Fullscreen));

    // 4) 200..280 px (小窓): シークのみ・再生/ミュート + 右側 3 ボタン（92px）
    let small = compute_control_bar_layout((240.0, 200.0), false, false).expect("small");
    assert!(small.time_rect.is_none());
    assert!(small.volume_label_rect.is_none());
    assert!(has_widget(&small, ControlWidget::SeekTrack));
    assert!(has_widget(&small, ControlWidget::PlayPause));
    assert!(has_widget(&small, ControlWidget::Mute));
    assert!(has_widget(&small, ControlWidget::Screenshot));
    assert!(has_widget(&small, ControlWidget::SettingsButton));
    assert!(has_widget(&small, ControlWidget::Fullscreen));

    let small_live = compute_control_bar_layout((240.0, 200.0), true, false).expect("small live");
    assert!(small_live.live_badge_rect.is_none());
    assert!(small_live.jump_to_live_shows_dot);
    assert!(has_widget(&small_live, ControlWidget::JumpToLive));

    let tiny_live_60 =
        compute_control_bar_layout((60.0, 200.0), true, false).expect("tiny live 60");
    assert!(tiny_live_60.live_badge_rect.is_none());
    assert!(!tiny_live_60.jump_to_live_shows_dot);
    assert!(!has_widget(&tiny_live_60, ControlWidget::JumpToLive));

    let normal_vod = compute_control_bar_layout((240.0, 200.0), false, false).expect("small vod");
    assert!(!normal_vod.jump_to_live_shows_dot);

    // 5) < 200 px (極小): シークのみ + 再生/一時停止最優先、余裕があればフルスクリーン
    let tiny_180 = compute_control_bar_layout((180.0, 180.0), false, false).expect("tiny 180");
    assert!(has_widget(&tiny_180, ControlWidget::PlayPause));
    assert!(!has_widget(&tiny_180, ControlWidget::Mute));
    assert!(has_widget(&tiny_180, ControlWidget::Fullscreen));

    let tiny_70 = compute_control_bar_layout((70.0, 180.0), false, false).expect("tiny 70");
    assert!(has_widget(&tiny_70, ControlWidget::PlayPause));
    assert!(!has_widget(&tiny_70, ControlWidget::Fullscreen));

    // 全 5 段階でウィジェット同士が重複せず、Zone 1 リサイズ帯 (8 px) の内側に収まること
    for (w, h, is_live) in [
        (640.0, 360.0, false),
        (480.0, 270.0, false),
        (480.0, 270.0, true),
        (360.0, 270.0, false),
        (280.0, 270.0, false),
        (280.0, 270.0, true),
        (200.0, 200.0, false),
        (180.0, 180.0, false),
        (180.0, 180.0, true),
    ] {
        let layout = compute_control_bar_layout((w, h), is_live, true).expect("layout");
        for (i, a) in layout.widgets.iter().enumerate() {
            assert!(
                a.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL
                    && a.rect.right() <= w - RESIZE_SIDE_BOTTOM_LOGICAL
                    && a.rect.bottom() <= h - RESIZE_SIDE_BOTTOM_LOGICAL,
                "Zone 1 非重複違反 w={w} h={h} live={is_live}: {a:?}"
            );
            for b in &layout.widgets[i + 1..] {
                let overlap_x = a.rect.x < b.rect.right() && b.rect.x < a.rect.right();
                let overlap_y = a.rect.y < b.rect.bottom() && b.rect.y < a.rect.bottom();
                assert!(
                    !(overlap_x && overlap_y),
                    "ウィジェット重複 w={w} live={is_live}: {a:?} vs {b:?}"
                );
            }
        }
    }
}

#[test]
fn popover_narrow_height_128_subtitles_scroll_ellipsis_and_cache_reuse() {
    use crate::model::{OverlaySubTrack, SidSelection};

    assert_eq!(format_speed_label(50), "0.5x");
    assert_eq!(format_speed_label(75), "0.75x");
    assert_eq!(format_speed_label(100), "1x");
    assert_eq!(format_speed_label(125), "1.25x");
    assert_eq!(format_speed_label(150), "1.5x");
    assert_eq!(format_speed_label(175), "1.75x");
    assert_eq!(format_speed_label(200), "2x");
    assert_eq!(
        selected_popover_item(PopoverKind::Speed, 125, SidSelection::No),
        Some(PopoverItemId::Speed(125))
    );
    assert_eq!(
        selected_popover_item(PopoverKind::Speed, 124, SidSelection::No),
        Some(PopoverItemId::Speed(125))
    );

    // 128 件の字幕トラック（長尺日本語ラベル含む）
    let tracks: Vec<OverlaySubTrack> = (1..=128)
        .map(|id| OverlaySubTrack {
            id,
            language: if id == 1 {
                "日本語（非常に長い字幕トラック名の末尾省略確認用テストラベル）".to_string()
            } else {
                format!("言語トラック {id:03}")
            },
            automatic: id % 2 == 0,
        })
        .collect();
    fn make_data<'a>(sid: SidSelection, sub_tracks: &'a [OverlaySubTrack]) -> PopoverData<'a> {
        PopoverData {
            lang: crate::model::OverlayLang::Ja,
            is_live: false,
            speed_centi: 100,
            sid,
            sub_tracks,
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
        }
    }
    let sub_ids =
        build_popover_item_ids(PopoverKind::Subtitle, &make_data(SidSelection::No, &tracks));
    assert_eq!(sub_ids.len(), 131); // 戻る + なし + 自動 + 128 件
    assert_eq!(sub_ids[0], PopoverItemId::BackToSettings);
    assert_eq!(sub_ids[1], PopoverItemId::SubtitleNo);
    assert_eq!(sub_ids[2], PopoverItemId::SubtitleAuto);
    assert_eq!(sub_ids[3], PopoverItemId::SubtitleTrack(1));

    // 1) 通常高 (640x400): 最大可視 8 件、max_scroll_offset = 123、Zone 1 / タイトルバー非重複
    let ctrl_wide = compute_control_bar_layout((640.0, 400.0), false, false).expect("ctrl");
    let pop_top = compute_popover_layout(
        PopoverKind::Subtitle,
        (640.0, 400.0),
        &ctrl_wide,
        &sub_ids,
        0,
    )
    .expect("popover top");
    assert_eq!(pop_top.visible_items, 8);
    assert_eq!(pop_top.total_items, 131);
    assert_eq!(pop_top.scroll_offset, 0);
    assert_eq!(pop_top.max_scroll_offset, 123);
    assert_eq!(pop_top.items.len(), 8);
    assert_eq!(pop_top.items[0].id, PopoverItemId::BackToSettings);
    assert!(pop_top.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL);
    assert!(pop_top.rect.right() <= 640.0 - RESIZE_SIDE_BOTTOM_LOGICAL);
    assert!(pop_top.rect.y >= TITLE_BAR_HEIGHT_LOGICAL + POPOVER_GAP_BELOW_TITLE_LOGICAL);
    assert!(
        (pop_top.rect.bottom() - (ctrl_wide.bar_rect.y - POPOVER_GAP_ABOVE_BAR_LOGICAL)).abs()
            < 1e-6
    );

    // 2) 128 件スクロール末尾境界クランプ（offset = 9999 -> 123）
    let pop_end = compute_popover_layout(
        PopoverKind::Subtitle,
        (640.0, 400.0),
        &ctrl_wide,
        &sub_ids,
        9999,
    )
    .expect("popover end");
    assert_eq!(pop_end.scroll_offset, 123);
    assert_eq!(
        pop_end.items.last().map(|i| i.id),
        Some(PopoverItemId::SubtitleTrack(128))
    );

    // 3) 狭高窓: 270 px 高では 5 行へ動的縮小、196 px 高では下限 3 行、180 px 高では None（自動閉鎖）
    let ctrl_270 = compute_control_bar_layout((480.0, 270.0), false, false).expect("ctrl 270");
    let pop_270 = compute_popover_layout(
        PopoverKind::Subtitle,
        (480.0, 270.0),
        &ctrl_270,
        &sub_ids,
        0,
    )
    .expect("pop 270");
    assert_eq!(pop_270.visible_items, 5);
    assert!(pop_270.rect.y >= TITLE_BAR_HEIGHT_LOGICAL + POPOVER_GAP_BELOW_TITLE_LOGICAL);

    let ctrl_196 = compute_control_bar_layout((480.0, 196.0), false, false).expect("ctrl 196");
    let pop_196 = compute_popover_layout(
        PopoverKind::Subtitle,
        (480.0, 196.0),
        &ctrl_196,
        &sub_ids,
        0,
    )
    .expect("pop 196");
    assert_eq!(pop_196.visible_items, 3);
    assert!(pop_196.rect.y >= TITLE_BAR_HEIGHT_LOGICAL + POPOVER_GAP_BELOW_TITLE_LOGICAL);

    let ctrl_180 = compute_control_bar_layout((480.0, 180.0), false, false).expect("ctrl 180");
    assert!(
        compute_popover_layout(
            PopoverKind::Subtitle,
            (480.0, 180.0),
            &ctrl_180,
            &sub_ids,
            0
        )
        .is_none(),
        "3 件すら収まらない極小高 (180 px) ではポップオーバー非表示・自動閉鎖になること"
    );

    // 4) 極狭幅 (< 116 px) で歯車アンカーボタン非表示時は None（自動閉鎖）
    let ctrl_tiny = compute_control_bar_layout((110.0, 360.0), false, false).expect("ctrl tiny");
    let empty_data = make_data(SidSelection::No, &[]);
    assert!(compute_popover_layout(
        PopoverKind::Speed,
        (110.0, 360.0),
        &ctrl_tiny,
        &build_popover_item_ids(PopoverKind::Speed, &empty_data),
        0
    )
    .is_none());

    // 5) 狭幅 280 px でも左右 Zone 1 リサイズ帯 (8 px) の内側にクランプされること
    let ctrl_280 = compute_control_bar_layout((280.0, 400.0), false, false).expect("ctrl 280");
    let pop_280 = compute_popover_layout(
        PopoverKind::Subtitle,
        (280.0, 400.0),
        &ctrl_280,
        &sub_ids,
        0,
    )
    .expect("pop 280");
    assert!(pop_280.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL);
    assert!(pop_280.rect.right() <= 280.0 - RESIZE_SIDE_BOTTOM_LOGICAL);

    // 6) 日本語長尺ラベルの末尾 … 省略
    if let Ok(font) = shared_system_font() {
        let truncated = truncate_title_with_ellipsis(&font, &tracks[0].language, 12.0, 140.0);
        assert!(
            truncated.ends_with('…'),
            "長尺日本語字幕ラベルは末尾 … で省略されること: {truncated:?}"
        );
    }

    // 7) PopoverOverlayCache 差分再利用とスクロール・ホバー変更時の再ラスタライズ
    let key1 = build_popover_visual_key(
        &pop_top,
        640,
        400,
        1.0,
        &make_data(SidSelection::Track(1), &tracks),
        None,
        None,
    )
    .expect("popover key1");
    assert_eq!(key1.items.len(), 8);
    assert!(key1.items[0].leading_back);
    assert!(key1.items[3].selected);
    assert_eq!(key1.items[4].label, "言語トラック 002 (自動)");

    let mut cache = PopoverOverlayCache::new();
    let r1 = cache.ensure_rendered(key1.clone()).expect("first popover");
    let rev1 = r1.revision;
    assert!(r1.rgba.iter().any(|&b| b != 0));
    assert_eq!(cache.rasterize_count(), 1);

    let r2 = cache.ensure_rendered(key1.clone()).expect("cached popover");
    assert_eq!(r2.revision, rev1);
    assert_eq!(cache.rasterize_count(), 1);

    let key2 = build_popover_visual_key(
        &pop_end,
        640,
        400,
        1.0,
        &make_data(SidSelection::Track(128), &tracks),
        Some(PopoverItemId::SubtitleTrack(128)),
        None,
    )
    .expect("popover key2");
    let r3 = cache.ensure_rendered(key2).expect("scrolled popover");
    assert!(r3.revision > rev1);
    assert_eq!(cache.rasterize_count(), 2);
}

#[test]
fn p2_ovl_003_fractional_dpi_scale_out_of_preset_speed_and_subtitle_icon_separation() {
    use crate::model::SidSelection;

    // 1) 非整数 DPI（5/3 = 167%、7/6 = 117%）で量子化実効スケールが描画とヒットテストで完全一致すること
    for (raw_scale, phys_w, phys_h) in [(5.0 / 3.0, 800_u32, 450_u32), (7.0 / 6.0, 560, 315)] {
        let scale_milli = quantize_scale_milli(raw_scale);
        let eff_scale = effective_overlay_scale(raw_scale);
        assert_eq!(eff_scale, f64::from(scale_milli) / 1000.0);

        let input_logical = (f64::from(phys_w) / eff_scale, f64::from(phys_h) / eff_scale);
        let raster_logical = (
            f64::from(phys_w) / (f64::from(scale_milli) / 1000.0),
            f64::from(phys_h) / (f64::from(scale_milli) / 1000.0),
        );
        let input_layout =
            compute_control_bar_layout(input_logical, false, false).expect("input layout");
        let raster_layout =
            compute_control_bar_layout(raster_logical, false, false).expect("raster layout");
        assert_eq!(input_layout, raster_layout);
        assert_eq!(
            input_layout.widget_rect(ControlWidget::Mute),
            raster_layout.widget_rect(ControlWidget::Mute)
        );
    }

    // 2) プリセット外速度はチェック選択なし（None）、0.01x 丸め誤差のみ許容
    assert_eq!(
        selected_popover_item(PopoverKind::Speed, 124, SidSelection::No),
        Some(PopoverItemId::Speed(125))
    );
    assert_eq!(
        selected_popover_item(PopoverKind::Speed, 126, SidSelection::No),
        Some(PopoverItemId::Speed(125))
    );
    for out_of_preset in [25_u16, 110, 133, 250, 300, 400] {
        assert_eq!(
            selected_popover_item(PopoverKind::Speed, out_of_preset, SidSelection::No),
            None,
            "プリセット外速度 ({out_of_preset}) で最近傍プリセットを誤選択しないこと"
        );
    }

    // 3) 歯車アイコンの中空リング・8 歯・歯間空隙が分離描画され白塊化しないこと
    let mut cache = ControlBarOverlayCache::new();
    let key = ControlBarVisualKey {
        surface_width: 640,
        surface_height: 360,
        bar_height_px: 64,
        scale_milli: 1000,
        lang: crate::model::OverlayLang::Ja,
        paused: false,
        is_live: false,
        position_sec: 30,
        duration_sec: Some(120),
        seek_fill_px: 120,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 100,
        muted: false,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: crate::model::PlaybackStatusBadge::None,
    };
    let layout = compute_control_bar_layout((640.0, 360.0), false, false).expect("layout");
    let gear_rect = layout
        .widget_rect(ControlWidget::SettingsButton)
        .expect("settings button");
    let rendered = cache.ensure_rendered(key).expect("rendered");
    let cx = (gear_rect.x + gear_rect.width * 0.5) as f32;
    let cy = (gear_rect.y - layout.bar_rect.y + gear_rect.height * 0.5) as f32;
    let pixel_r = |px: f32, py: f32| -> u8 {
        let x = px.floor().max(0.0) as usize;
        let y = py.floor().max(0.0) as usize;
        rendered.rgba[(y * 640 + x) * 4]
    };
    // 中空中心は暗い背景が残ること
    assert!(
        pixel_r(cx, cy) < 80,
        "歯車アイコン中心が空洞であること: r={}",
        pixel_r(cx, cy)
    );
    // 右向き歯（0 度, 半径 6.0）と上向き歯（-90 度, 半径 6.0）は明るく描画されること
    assert!(
        pixel_r(cx + 6.0, cy) > 150,
        "歯車アイコン右歯が描画されていること: r={}",
        pixel_r(cx + 6.0, cy)
    );
    assert!(
        pixel_r(cx, cy - 6.0) > 150,
        "歯車アイコン上歯が描画されていること: r={}",
        pixel_r(cx, cy - 6.0)
    );
    // 歯間（22.5 度, 半径 6.5）は暗い背景が残ること
    let gap_a = std::f32::consts::PI / 8.0;
    let gap_r = pixel_r(cx + 6.5 * gap_a.cos(), cy + 6.5 * gap_a.sin());
    assert!(
        gap_r < 90,
        "歯車アイコンの歯間空隙が潰れていないこと: r={gap_r}"
    );
}

#[test]
fn popover_scrollbar_strip_hit_test_separates_items_and_background() {
    // POP-HIT-01: total_items > visible_items のとき右端スクロールバー帯は PopoverBackground、左側は PopoverItem
    let win = (640.0, 400.0);
    let ctrl = compute_control_bar_layout(win, false, false).expect("ctrl");
    let tracks: Vec<crate::model::OverlaySubTrack> = (1..=20)
        .map(|id| crate::model::OverlaySubTrack {
            id,
            language: format!("ja-{id}"),
            automatic: false,
        })
        .collect();
    let data = PopoverData {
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
    };
    let sub_ids = build_popover_item_ids(PopoverKind::Subtitle, &data);
    let pop_scroll =
        compute_popover_layout(PopoverKind::Subtitle, win, &ctrl, &sub_ids, 0).expect("pop");
    assert!(pop_scroll.total_items > pop_scroll.visible_items);

    let expected_item_w =
        (pop_scroll.rect.width - POPOVER_SCROLLBAR_RESERVED_WIDTH_LOGICAL).max(0.0);
    assert!(
        (pop_scroll.items[0].rect.width - expected_item_w).abs() < 1e-9,
        "スクロールバー表示時の項目ヒット幅は予約幅を差し引くこと"
    );

    let ctx_scroll = HitTestContext {
        window_size_logical: win,
        overlay_visible: true,
        fullscreen: false,
        maximized: false,
        is_live: false,
        has_hour: false,
        popover: Some(&pop_scroll),
    };
    let row0_mid_y = pop_scroll.items[0].rect.y + pop_scroll.items[0].rect.height * 0.5;
    let boundary_x = pop_scroll.items[0].rect.right();

    // 項目領域内（左端寄り・境界直前）は PopoverItem
    assert_eq!(
        hit_test_window_with_context((pop_scroll.rect.x + 8.0, row0_mid_y), &ctx_scroll),
        HitZone::PopoverItem(PopoverItemId::BackToSettings)
    );
    assert_eq!(
        hit_test_window_with_context((boundary_x - 0.1, row0_mid_y), &ctx_scroll),
        HitZone::PopoverItem(PopoverItemId::BackToSettings)
    );
    // 境界ちょうど・スクロールバー帯中央・右端直前は PopoverBackground
    assert_eq!(
        hit_test_window_with_context((boundary_x, row0_mid_y), &ctx_scroll),
        HitZone::PopoverBackground
    );
    assert_eq!(
        hit_test_window_with_context((pop_scroll.rect.right() - 5.0, row0_mid_y), &ctx_scroll),
        HitZone::PopoverBackground
    );
    assert_eq!(
        hit_test_window_with_context((pop_scroll.rect.right() - 0.5, row0_mid_y), &ctx_scroll),
        HitZone::PopoverBackground
    );

    // POP-HIT-02: total_items <= visible_items（スクロールバー非表示）では popover_w 全幅が PopoverItem
    let speed_ids = build_popover_item_ids(PopoverKind::Speed, &data);
    let pop_no_scroll =
        compute_popover_layout(PopoverKind::Speed, win, &ctrl, &speed_ids, 0).expect("speed");
    assert_eq!(pop_no_scroll.total_items, pop_no_scroll.visible_items);
    assert!(
        (pop_no_scroll.items[0].rect.width - pop_no_scroll.rect.width).abs() < 1e-9,
        "スクロールバー非表示時は全幅が項目ヒット領域になること"
    );
    let ctx_no_scroll = HitTestContext {
        window_size_logical: win,
        overlay_visible: true,
        fullscreen: false,
        maximized: false,
        is_live: false,
        has_hour: false,
        popover: Some(&pop_no_scroll),
    };
    let speed_row0_y = pop_no_scroll.items[0].rect.y + pop_no_scroll.items[0].rect.height * 0.5;
    assert_eq!(
        hit_test_window_with_context(
            (pop_no_scroll.rect.right() - 0.5, speed_row0_y),
            &ctx_no_scroll
        ),
        HitZone::PopoverItem(pop_no_scroll.items[0].id)
    );
}

fn ref_blend_pixel_straight(buf: &mut [u8], width: usize, x: usize, y: usize, src: [f32; 4]) {
    let sa = src[3].clamp(0.0, 1.0);
    if sa <= 0.0001 {
        return;
    }
    let idx = (y * width + x) * 4;
    let dr = buf[idx] as f32 / 255.0;
    let dg = buf[idx + 1] as f32 / 255.0;
    let db = buf[idx + 2] as f32 / 255.0;
    let da = buf[idx + 3] as f32 / 255.0;
    let inv_sa = 1.0 - sa;
    let out_a = sa + da * inv_sa;
    if out_a <= 0.0001 {
        buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let out_r = (src[0] * sa + dr * da * inv_sa) / out_a;
    let out_g = (src[1] * sa + dg * da * inv_sa) / out_a;
    let out_b = (src[2] * sa + db * da * inv_sa) / out_a;
    buf[idx] = (out_r.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 1] = (out_g.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 2] = (out_b.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
}

#[allow(clippy::too_many_arguments)]
fn ref_draw_rounded_rect_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: f32,
    y0: f32,
    rw: f32,
    rh: f32,
    radius: f32,
    color: [f32; 4],
) {
    if rw <= 0.0 || rh <= 0.0 {
        return;
    }
    let radius = radius.min(rw * 0.5).min(rh * 0.5).max(0.0);
    let cx = x0 + rw * 0.5;
    let cy = y0 + rh * 0.5;
    let hx = (rw * 0.5 - radius).max(0.0);
    let hy = (rh * 0.5 - radius).max(0.0);
    let min_x = (x0.floor() as isize - 1).max(0) as usize;
    let max_x = ((x0 + rw).ceil() as usize + 1).min(w);
    let min_y = (y0.floor() as isize - 1).max(0) as usize;
    let max_y = ((y0 + rh).ceil() as usize + 1).min(h);
    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - hy;
        for px in min_x..max_x {
            let dx = (px as f32 + 0.5 - cx).abs() - hx;
            let dist = (dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)) - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                ref_blend_pixel_straight(
                    buf,
                    w,
                    px,
                    py,
                    [color[0], color[1], color[2], color[3] * cov],
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ref_draw_circle_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    radius: f32,
    color: [f32; 4],
) {
    if radius <= 0.0 {
        return;
    }
    let min_x = ((cx - radius - 1.5).floor() as isize).max(0) as usize;
    let max_x = ((cx + radius + 1.5).ceil() as usize).min(w);
    let min_y = ((cy - radius - 1.5).floor() as isize).max(0) as usize;
    let max_y = ((cy + radius + 1.5).ceil() as usize).min(h);
    for py in min_y..max_y {
        let dy = py as f32 + 0.5 - cy;
        for px in min_x..max_x {
            let dx = px as f32 + 0.5 - cx;
            let dist = dx.hypot(dy) - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                ref_blend_pixel_straight(
                    buf,
                    w,
                    px,
                    py,
                    [color[0], color[1], color[2], color[3] * cov],
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ref_draw_text_in_box(
    buf: &mut [u8],
    w: usize,
    h: usize,
    font: &fontdue::Font,
    text: &str,
    font_size: f32,
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
    align: raster::TextAlign,
    color: [f32; 4],
) {
    if text.is_empty() || box_w <= 0.0 || box_h <= 0.0 {
        return;
    }
    let line_metrics = font.horizontal_line_metrics(font_size);
    let (ascent, descent) = line_metrics
        .map(|m| (m.ascent, m.descent))
        .unwrap_or((font_size * 0.8, -font_size * 0.2));
    let text_height = (ascent - descent).max(font_size);
    let baseline = (box_y + (box_h - text_height) * 0.5 + ascent).round();
    let text_w = measure_text_width(font, text, font_size);
    let start_x = match align {
        raster::TextAlign::Left => box_x,
        raster::TextAlign::Center => box_x + ((box_w - text_w) * 0.5).max(0.0),
        raster::TextAlign::Right => box_x + (box_w - text_w).max(0.0),
    };
    let clip_right_x = box_x + box_w;
    let mut pen_x = start_x;
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, font_size);
        let glyph_x = (pen_x + metrics.xmin as f32).round() as isize;
        let glyph_y = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as isize;
        for gy in 0..metrics.height {
            let py = glyph_y + gy as isize;
            if py < 0 || py >= h as isize {
                continue;
            }
            for gx in 0..metrics.width {
                let px = glyph_x + gx as isize;
                if px < 0 || px >= w as isize || (px as f32) < box_x || px as f32 >= clip_right_x {
                    continue;
                }
                let cov = bitmap[gy * metrics.width + gx] as f32 / 255.0;
                if cov > 0.0 {
                    ref_blend_pixel_straight(
                        buf,
                        w,
                        px as usize,
                        py as usize,
                        [color[0], color[1], color[2], color[3] * cov],
                    );
                }
            }
        }
        pen_x += metrics.advance_width;
        if pen_x >= clip_right_x {
            break;
        }
    }
}

fn max_rgba_abs_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

fn make_4k_control_key() -> ControlBarVisualKey {
    ControlBarVisualKey {
        surface_width: 3840,
        surface_height: 2160,
        bar_height_px: control_bar_height_px(2.0, 2160),
        scale_milli: 2000,
        paused: false,
        is_live: false,
        position_sec: 125,
        duration_sec: Some(600),
        seek_fill_px: 720,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 80,
        muted: false,
        lang: crate::model::OverlayLang::Ja,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: crate::model::PlaybackStatusBadge::None,
    }
}

#[test]
fn w2a7_4k_overlay_rgba_diff_within_one_per_255() {
    // 1) プリミティブ（角丸矩形・円・テキスト・3 背景アルファ帯）の 4K 幅参照差分 <= 1/255
    let w = 3840usize;
    let h = 128usize;
    let mut opt_buf = vec![0u8; w * h * 4];
    let mut ref_buf = vec![0u8; w * h * 4];

    // 上段: 透明 (a=0)、中段: 縦グラデーション半透明、下段: 不透明 (a=255)
    for y in 0..h {
        let px = if y < 24 {
            [0, 0, 0, 0]
        } else if y < 100 {
            let alpha = ((0.10 + 0.74 * (y as f32 / h as f32)) * 255.0).round() as u8;
            [12, 12, 14, alpha]
        } else {
            [24, 26, 30, 255]
        };
        for dst in opt_buf[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0 {
            *dst = px;
        }
        for dst in ref_buf[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0 {
            *dst = px;
        }
    }

    let rects = [
        (
            24.0_f32,
            16.0_f32,
            3550.0_f32,
            10.0_f32,
            5.0_f32,
            [1.0, 1.0, 1.0, 0.28],
        ),
        (
            24.0,
            16.0,
            1420.5,
            10.0,
            5.0,
            [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.96],
        ),
        (
            1720.25,
            2.0,
            148.0,
            26.0,
            6.0,
            [18.0 / 255.0, 18.0 / 255.0, 22.0 / 255.0, 0.92],
        ),
        (40.0, 62.0, 56.0, 52.0, 8.0, [1.0, 1.0, 1.0, 1.0]),
        (180.0, 102.0, 120.3, 18.7, 0.3, [0.2, 0.6, 0.9, 0.65]),
    ];
    for (x0, y0, rw, rh, r, color) in rects {
        raster::draw_rounded_rect_sdf(&mut opt_buf, w, h, x0, y0, rw, rh, r, color);
        ref_draw_rounded_rect_sdf(&mut ref_buf, w, h, x0, y0, rw, rh, r, color);
    }

    let circles = [
        (1444.5_f32, 21.0_f32, 11.0_f32, [1.0, 1.0, 1.0, 0.98]),
        (
            420.25,
            80.5,
            8.0,
            [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.85],
        ),
        (920.0, 110.0, 10.0, [1.0, 1.0, 1.0, 1.0]),
        (50.0, 12.0, 5.0, [0.9, 0.9, 0.95, 0.5]),
    ];
    for (cx, cy, r, color) in circles {
        raster::draw_circle_sdf(&mut opt_buf, w, h, cx, cy, r, color);
        ref_draw_circle_sdf(&mut ref_buf, w, h, cx, cy, r, color);
    }

    if let Ok(font) = shared_system_font() {
        let texts = [
            (
                "1:00:00 / 2:34:56",
                23.0_f32,
                3580.0_f32,
                12.0_f32,
                228.0_f32,
                40.0_f32,
                raster::TextAlign::Right,
                [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0, 0.94],
            ),
            (
                "02:30",
                21.0,
                1720.25,
                2.0,
                148.0,
                26.0,
                raster::TextAlign::Center,
                [245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0, 0.98],
            ),
            (
                "ライブ先頭へ",
                22.0,
                1200.0,
                60.0,
                192.0,
                40.0,
                raster::TextAlign::Center,
                [1.0, 1.0, 1.0, 0.98],
            ),
        ];
        for (text, size, bx, by, bw, bh, align, color) in texts {
            raster::draw_text_in_box(
                &mut opt_buf,
                w,
                h,
                &font,
                text,
                size,
                bx,
                by,
                bw,
                bh,
                align,
                color,
            );
            ref_draw_text_in_box(
                &mut ref_buf,
                w,
                h,
                &font,
                text,
                size,
                bx,
                by,
                bw,
                bh,
                align,
                color,
            );
        }
    }

    let diff = max_rgba_abs_diff(&opt_buf, &ref_buf);
    assert!(
        diff <= 1,
        "4K オーバーレイ RGBA 最大差分は 1/255 以内であること: actual={diff}/255"
    );

    // 2) 4K コントロールバーの静的/動的レイヤ再利用がコールド全描画と完全一致（差分 0）すること
    let mut incremental = ControlBarOverlayCache::new();
    let base_key = make_4k_control_key();
    let _ = incremental.ensure_rendered(base_key.clone()).expect("base");
    let mut hover_key = base_key;
    hover_key.position_sec = 240;
    hover_key.seek_fill_px = 1440;
    hover_key.seeking = true;
    hover_key.hovered_widget = Some(ControlWidget::SeekTrack);
    hover_key.hover_preview_sec = Some(305);
    hover_key.hover_x_px = Some(1920);
    let inc_rgba = incremental
        .ensure_rendered(hover_key.clone())
        .expect("inc hover")
        .rgba
        .to_vec();
    assert_eq!(incremental.static_rasterize_count(), 1);

    let mut cold = ControlBarOverlayCache::new();
    let cold_rgba = cold
        .ensure_rendered(hover_key)
        .expect("cold hover")
        .rgba
        .to_vec();
    assert_eq!(
        max_rgba_abs_diff(&inc_rgba, &cold_rgba),
        0,
        "4K 動的再描画結果はコールド全描画と完全一致すること"
    );
}

#[test]
fn w2a7_control_bar_59_59_to_1_00_00_transition_rebuilds_static_and_matches_cold() {
    for (w, h, scale_milli) in [(3840_u32, 2160_u32, 2000_u32), (320, 200, 1000)] {
        let scale = f64::from(scale_milli) / 1000.0;
        let bar_h = control_bar_height_px(scale, h);
        let mut key = ControlBarVisualKey {
            surface_width: w,
            surface_height: h,
            bar_height_px: bar_h,
            scale_milli,
            paused: false,
            is_live: false,
            position_sec: 3599, // 59:59 (has_hour = false)
            duration_sec: None,
            seek_fill_px: 0,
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
            status_badge: crate::model::PlaybackStatusBadge::None,
        };

        let mut cache = ControlBarOverlayCache::new();
        let _ = cache.ensure_rendered(key.clone()).expect("59:59 render");
        assert_eq!(cache.static_rasterize_count(), 1);

        // 59:59 -> 1:00:00 (has_hour: false -> true) で静的ベース再構築が必ず走ること
        key.position_sec = 3600;
        let after_hour = cache
            .ensure_rendered(key.clone())
            .expect("1:00:00 render")
            .rgba
            .to_vec();
        assert_eq!(
            cache.static_rasterize_count(),
            2,
            "59:59 -> 1:00:00 遷移で静的ベースキーの has_hour 変化が検知されること"
        );

        let mut cold_hour = ControlBarOverlayCache::new();
        let cold_hour_rgba = cold_hour
            .ensure_rendered(key.clone())
            .expect("cold 1:00:00")
            .rgba
            .to_vec();
        assert_eq!(
            after_hour, cold_hour_rgba,
            "59:59 -> 1:00:00 遷移後の描画がコールド全描画と完全一致すること ({w}x{h})"
        );

        // 逆遷移 1:00:00 -> 59:59 (has_hour: true -> false) もレイアウト崩れなく一致すること
        key.position_sec = 3599;
        let back_to_min = cache
            .ensure_rendered(key.clone())
            .expect("back to 59:59")
            .rgba
            .to_vec();
        assert_eq!(cache.static_rasterize_count(), 3);
        let mut cold_min = ControlBarOverlayCache::new();
        let cold_min_rgba = cold_min
            .ensure_rendered(key)
            .expect("cold 59:59")
            .rgba
            .to_vec();
        assert_eq!(back_to_min, cold_min_rgba);
    }
}

#[test]
fn w2a7_hover_time_pill_clear_leaves_zero_afterimage() {
    for (w, h, scale_milli) in [
        (3840_u32, 2160_u32, 2000_u32),
        (640, 360, 1000),
        (480, 270, 500),
    ] {
        let scale = f64::from(scale_milli) / 1000.0;
        let bar_h = control_bar_height_px(scale, h);
        let base_key = ControlBarVisualKey {
            surface_width: w,
            surface_height: h,
            bar_height_px: bar_h,
            scale_milli,
            paused: false,
            is_live: false,
            position_sec: 90,
            duration_sec: Some(600),
            seek_fill_px: w / 5,
            hover_preview_sec: None,
            hover_x_px: None,
            sponsor_bands: Vec::new(),
            hover_sponsor_label: None,
            volume_percent: 75,
            muted: false,
            lang: crate::model::OverlayLang::Ja,
            open_popover: None,
            fullscreen: false,
            hovered_widget: None,
            pressed_widget: None,
            seeking: false,
            status_badge: crate::model::PlaybackStatusBadge::None,
        };

        let mut cache = ControlBarOverlayCache::new();
        let baseline = cache
            .ensure_rendered(base_key.clone())
            .expect("baseline")
            .rgba
            .to_vec();
        assert_eq!(cache.static_rasterize_count(), 1);

        // 左・中央・右へホバー時刻ピルを移動しても静的ベースは再構築されず描画が変化する
        for (sec, x_px) in [(15_u64, w / 8), (300, w / 2), (585, (w * 3) / 4)] {
            let mut hover_key = base_key.clone();
            hover_key.hovered_widget = Some(ControlWidget::SeekTrack);
            hover_key.hover_preview_sec = Some(sec);
            hover_key.hover_x_px = Some(x_px);
            let hovered = cache
                .ensure_rendered(hover_key.clone())
                .expect("hovered")
                .rgba
                .to_vec();
            assert_eq!(
                cache.static_rasterize_count(),
                1,
                "ホバー時刻ピル移動時は静的ベースを再利用すること"
            );
            assert_ne!(
                hovered, baseline,
                "ホバー時刻ピルが実際に描画されていること ({w}x{h}, x={x_px})"
            );

            // ピル移動時も直前位置のピル残像が残らないことをコールド描画と照合
            let mut cold = ControlBarOverlayCache::new();
            let cold_hover = cold
                .ensure_rendered(hover_key)
                .expect("cold hover")
                .rgba
                .to_vec();
            assert_eq!(
                hovered, cold_hover,
                "ホバー時刻ピル移動後に旧位置の残像が 0 であること ({w}x{h}, x={x_px})"
            );
        }

        // ホバー解除後はベースラインと 1 バイトの残像も残らず完全一致すること
        let cleared = cache
            .ensure_rendered(base_key)
            .expect("cleared")
            .rgba
            .to_vec();
        assert_eq!(
            cache.static_rasterize_count(),
            1,
            "ホバー解除時も静的ベースを再利用すること"
        );
        assert_eq!(
            cleared, baseline,
            "ホバー時刻ピル消去後に残像が 0 バイトであること ({w}x{h})"
        );
    }
}

#[test]
fn pill_geom_01_headroom_and_dpi_clearance() {
    assert_eq!(CONTROL_BAR_HEIGHT_LOGICAL, 64.0);
    assert_eq!(SEEK_PILL_HEADROOM_LOGICAL, 16.0);
    for (scale_milli, surface_h) in [
        (500_u32, 270_u32),
        (1000, 360),
        (1250, 450),
        (1500, 540),
        (1667, 600),
        (2000, 720),
    ] {
        let scale = f64::from(scale_milli) / 1000.0;
        let bar_h = control_bar_height_px(scale, surface_h);
        let logical_h = f64::from(surface_h) / scale;
        let layout = compute_control_bar_layout((640.0, logical_h), false, false)
            .expect("control bar layout");
        let track = layout.seek_track_rect.expect("seek track");
        let ty_in_bar = ((track.y - layout.bar_rect.y) * scale) as f32;
        let th = (track.height * scale) as f32;
        let geom = compute_seek_hover_pill_geometry(scale_milli, surface_h, bar_h, ty_in_bar, th);
        let expected_headroom = (SEEK_PILL_HEADROOM_LOGICAL * scale).round().max(1.0) as u32;
        assert_eq!(
            geom.headroom_px, expected_headroom,
            "headroom_px mismatch at scale_milli={scale_milli}"
        );
        let pill_bottom = geom.pill_y + geom.pill_h;
        let min_clearance = 2.0 * scale as f32 - 1e-4;
        assert!(
            geom.thumb_top_normal - pill_bottom >= min_clearance,
            "非ドラッグ時のクリアランス不足 (scale={scale}, gap={})",
            geom.thumb_top_normal - pill_bottom
        );
        assert!(
            geom.thumb_top_active - pill_bottom >= min_clearance,
            "ドラッグ時のクリアランス不足 (scale={scale}, gap={})",
            geom.thumb_top_active - pill_bottom
        );
        assert!(geom.pill_y >= 0.0, "ピル上端が描画領域外へはみ出さないこと");
    }
}

#[test]
fn pill_geom_02_static_rgba_unchanged_transparent_headroom_zero_afterimage() {
    use crate::model::PlaybackStatusBadge;

    for (w, h, scale_milli) in [
        (640_u32, 360_u32, 1000_u32),
        (800, 450, 1250),
        (960, 540, 1500),
        (1067, 600, 1667),
        (1280, 720, 2000),
    ] {
        let scale = f64::from(scale_milli) / 1000.0;
        let bar_h = control_bar_height_px(scale, h);
        let expected_headroom = control_bar_headroom_px(scale, h, bar_h);
        let base_key = ControlBarVisualKey {
            surface_width: w,
            surface_height: h,
            bar_height_px: bar_h,
            scale_milli,
            paused: false,
            is_live: false,
            position_sec: 90,
            duration_sec: Some(600),
            seek_fill_px: w / 3,
            hover_preview_sec: None,
            hover_x_px: None,
            sponsor_bands: Vec::new(),
            hover_sponsor_label: None,
            volume_percent: 80,
            muted: false,
            lang: crate::model::OverlayLang::Ja,
            open_popover: None,
            fullscreen: false,
            hovered_widget: None,
            pressed_widget: None,
            seeking: false,
            status_badge: PlaybackStatusBadge::None,
        };

        let mut cache = ControlBarOverlayCache::new();
        let baseline_rendered = cache.ensure_rendered(base_key.clone()).expect("baseline");
        assert_eq!(baseline_rendered.height, bar_h);
        let baseline = baseline_rendered.rgba.to_vec();
        assert_eq!(cache.static_rasterize_count(), 1);

        let mut hover_key = base_key.clone();
        hover_key.hovered_widget = Some(ControlWidget::SeekTrack);
        hover_key.hover_preview_sec = Some(300);
        hover_key.hover_x_px = Some(w / 2);
        let hovered_rendered = cache.ensure_rendered(hover_key.clone()).expect("hovered");
        assert_eq!(
            hovered_rendered.height,
            bar_h + expected_headroom,
            "ホバー時のみ透明ヘッドルームが付与されること"
        );
        let hovered_rgba = hovered_rendered.rgba.to_vec();
        assert_eq!(
            cache.static_rasterize_count(),
            1,
            "ホバー開始で static_rgba が再ラスタライズされないこと"
        );
        // 左端（ピル外）のヘッドルーム領域は完全透明（alpha == 0）であること。
        for y in 0..expected_headroom as usize {
            let idx = (y * w as usize) * 4;
            assert_eq!(
                hovered_rgba[idx + 3],
                0,
                "ヘッドルーム外縁ピクセルが透明であること (scale_milli={scale_milli}, y={y})"
            );
        }

        // ドラッグ中（seeking=true）でも static_rgba 再ラスタライズ増分は 0、コールド描画と完全一致。
        hover_key.seeking = true;
        hover_key.hover_x_px = Some(w / 4);
        let drag_rgba = cache
            .ensure_rendered(hover_key.clone())
            .expect("drag")
            .rgba
            .to_vec();
        assert_eq!(cache.static_rasterize_count(), 1);
        let mut cold = ControlBarOverlayCache::new();
        let cold_drag = cold
            .ensure_rendered(hover_key)
            .expect("cold drag")
            .rgba
            .to_vec();
        assert_eq!(drag_rgba, cold_drag);

        // ホバー解除後は高さ・RGBA ともにベースラインと 1 バイトの残像もなく一致すること。
        let cleared_rendered = cache.ensure_rendered(base_key).expect("cleared");
        assert_eq!(cleared_rendered.height, bar_h);
        assert_eq!(cleared_rendered.rgba, baseline.as_slice());
        assert_eq!(cache.static_rasterize_count(), 1);
    }
}

#[test]
fn pill_geom_03_popover_heights_270_196_180_regression() {
    let tracks: Vec<_> = (1..=10)
        .map(|id| crate::model::OverlaySubTrack {
            id,
            language: format!("Lang {id}"),
            automatic: false,
        })
        .collect();
    let sub_ids = build_popover_item_ids(
        PopoverKind::Subtitle,
        &PopoverData {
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
    let ctrl_270 = compute_control_bar_layout((480.0, 270.0), false, false).expect("270");
    assert_eq!(ctrl_270.bar_rect.height, 64.0);
    let pop_270 = compute_popover_layout(
        PopoverKind::Subtitle,
        (480.0, 270.0),
        &ctrl_270,
        &sub_ids,
        0,
    )
    .expect("pop 270");
    assert_eq!(pop_270.visible_items, 5);

    let ctrl_196 = compute_control_bar_layout((480.0, 196.0), false, false).expect("196");
    let pop_196 = compute_popover_layout(
        PopoverKind::Subtitle,
        (480.0, 196.0),
        &ctrl_196,
        &sub_ids,
        0,
    )
    .expect("pop 196");
    assert_eq!(pop_196.visible_items, 3);

    let ctrl_180 = compute_control_bar_layout((480.0, 180.0), false, false).expect("180");
    assert!(compute_popover_layout(
        PopoverKind::Subtitle,
        (480.0, 180.0),
        &ctrl_180,
        &sub_ids,
        0
    )
    .is_none());
}

#[test]
fn ovl_contrast_01_white_background_wcag_aa_and_badge_colors() {
    use crate::model::PlaybackStatusBadge;

    fn srgb_to_linear(c: f64) -> f64 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    fn relative_luminance(rgb: [f64; 3]) -> f64 {
        0.2126 * srgb_to_linear(rgb[0])
            + 0.7152 * srgb_to_linear(rgb[1])
            + 0.0722 * srgb_to_linear(rgb[2])
    }
    fn composite(fg: [f64; 3], alpha: f64, bg: [f64; 3]) -> [f64; 3] {
        [
            fg[0] * alpha + bg[0] * (1.0 - alpha),
            fg[1] * alpha + bg[1] * (1.0 - alpha),
            fg[2] * alpha + bg[2] * (1.0 - alpha),
        ]
    }
    fn contrast_ratio(c1: [f64; 3], c2: [f64; 3]) -> f64 {
        let l1 = relative_luminance(c1);
        let l2 = relative_luminance(c2);
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    let white = [1.0, 1.0, 1.0];
    let bar_rgb = [12.0 / 255.0, 12.0 / 255.0, 14.0 / 255.0];

    // タイトルバー実ラスタライズ上下端アルファ値確認（0.88 -> 0.68）
    let mut title_cache = TitleBarOverlayCache::new();
    let title_rendered = title_cache
        .ensure_rendered(TitleBarVisualKey {
            surface_width: 480,
            bar_height_px: 36,
            scale_milli: 1000,
            title: String::new(),
            ontop: false,
            hovered_button: None,
            pressed_button: None,
        })
        .expect("title bar");
    assert_eq!(
        title_rendered.rgba[3],
        (TITLE_BAR_BG_ALPHA_TOP * 255.0).round() as u8
    );
    let title_last_row = (35 * 480) * 4;
    assert_eq!(
        title_rendered.rgba[title_last_row + 3],
        (TITLE_BAR_BG_ALPHA_BOTTOM * 255.0).round() as u8
    );

    let title_bot_bg = composite(bar_rgb, f64::from(TITLE_BAR_BG_ALPHA_BOTTOM), white);
    let title_fg = composite(
        [242.0 / 255.0, 242.0 / 255.0, 246.0 / 255.0],
        0.96,
        title_bot_bg,
    );
    let title_icon = composite(
        [236.0 / 255.0, 236.0 / 255.0, 240.0 / 255.0],
        0.90,
        title_bot_bg,
    );
    assert!(contrast_ratio(title_fg, title_bot_bg) >= 4.5);
    assert!(contrast_ratio(title_icon, title_bot_bg) >= 4.5);

    // コントロールバー実ラスタライズ上下端アルファ値確認（0.68 -> 0.90）
    let mut bar_cache = ControlBarOverlayCache::new();
    let bar_rendered = bar_cache
        .ensure_rendered(ControlBarVisualKey {
            surface_width: 480,
            surface_height: 270,
            bar_height_px: 64,
            scale_milli: 1000,
            paused: false,
            is_live: true,
            position_sec: 0,
            duration_sec: None,
            seek_fill_px: 0,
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
        })
        .expect("control bar");
    assert_eq!(
        bar_rendered.rgba[3],
        (CONTROL_BAR_BG_ALPHA_TOP * 255.0).round() as u8
    );
    let bar_last_row = (63 * 480) * 4;
    assert_eq!(
        bar_rendered.rgba[bar_last_row + 3],
        (CONTROL_BAR_BG_ALPHA_BOTTOM * 255.0).round() as u8
    );

    let bar_top_bg = composite(bar_rgb, f64::from(CONTROL_BAR_BG_ALPHA_TOP), white);
    let jump_bg = composite(white, 0.16, bar_top_bg);
    let jump_fg = composite(white, 0.98, jump_bg);
    let jump_ratio = contrast_ratio(jump_fg, jump_bg);
    assert!(
        jump_ratio >= 4.54,
        "JumpToLive コントラスト比が不足: {jump_ratio:.2}:1"
    );
    let live_fg = composite(
        [245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0],
        0.96,
        bar_top_bg,
    );
    let time_fg = composite(
        [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0],
        0.94,
        bar_top_bg,
    );
    let skip_fg = composite(
        [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0],
        0.90,
        bar_top_bg,
    );
    let vol_fg = composite(
        [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0],
        0.92,
        bar_top_bg,
    );
    for (name, fg) in [
        ("LIVE", live_fg),
        ("time", time_fg),
        ("skip", skip_fg),
        ("vol", vol_fg),
    ] {
        let r = contrast_ratio(fg, bar_top_bg);
        assert!(r >= 4.5, "{name} コントラスト比が不足: {r:.2}:1");
    }

    // 静的状態バッジ背景 rgba(18,18,22,0.92) の白背景合成時コントラスト比確認
    let badge_bg = composite(
        [
            f64::from(STATUS_BADGE_BG_RGBA[0]),
            f64::from(STATUS_BADGE_BG_RGBA[1]),
            f64::from(STATUS_BADGE_BG_RGBA[2]),
        ],
        f64::from(STATUS_BADGE_BG_RGBA[3]),
        white,
    );
    let recon_fg = composite(
        [
            f64::from(STATUS_BADGE_RECONNECTING_TEXT_RGBA[0]),
            f64::from(STATUS_BADGE_RECONNECTING_TEXT_RGBA[1]),
            f64::from(STATUS_BADGE_RECONNECTING_TEXT_RGBA[2]),
        ],
        f64::from(STATUS_BADGE_RECONNECTING_TEXT_RGBA[3]),
        badge_bg,
    );
    let err_fg = composite(
        [
            f64::from(STATUS_BADGE_ERROR_TEXT_RGBA[0]),
            f64::from(STATUS_BADGE_ERROR_TEXT_RGBA[1]),
            f64::from(STATUS_BADGE_ERROR_TEXT_RGBA[2]),
        ],
        f64::from(STATUS_BADGE_ERROR_TEXT_RGBA[3]),
        badge_bg,
    );
    let buf_fg = composite(
        [
            f64::from(STATUS_BADGE_BUFFERING_TEXT_RGBA[0]),
            f64::from(STATUS_BADGE_BUFFERING_TEXT_RGBA[1]),
            f64::from(STATUS_BADGE_BUFFERING_TEXT_RGBA[2]),
        ],
        f64::from(STATUS_BADGE_BUFFERING_TEXT_RGBA[3]),
        badge_bg,
    );
    let recon_ratio = contrast_ratio(recon_fg, badge_bg);
    let err_ratio = contrast_ratio(err_fg, badge_bg);
    let buf_ratio = contrast_ratio(buf_fg, badge_bg);
    assert!(
        (recon_ratio - 9.15).abs() < 0.05 && recon_ratio >= 4.5,
        "Reconnecting ratio={recon_ratio:.2}"
    );
    assert!(
        (err_ratio - 5.52).abs() < 0.05 && err_ratio >= 4.5,
        "Error ratio={err_ratio:.2}"
    );
    assert!(buf_ratio >= 4.5, "Buffering ratio={buf_ratio:.2}");
}

#[test]
fn status_badge_font_fallback_selects_english_when_cjk_missing() {
    use super::control_bar::{resolve_status_badge_label, resolve_status_badge_label_with};
    use crate::model::PlaybackStatusBadge;

    // 決定論的テスト: 全文字あり → 日本語、ASCII のみ → 英語、欠落 → None
    for badge in [
        PlaybackStatusBadge::Buffering,
        PlaybackStatusBadge::Reconnecting,
        PlaybackStatusBadge::Error,
    ] {
        assert_eq!(
            resolve_status_badge_label_with(badge, crate::model::OverlayLang::Ja, |_| true),
            badge.label()
        );
        assert_eq!(
            resolve_status_badge_label_with(badge, crate::model::OverlayLang::Ja, |ch| ch
                .is_ascii()),
            badge.fallback_label()
        );
        assert_eq!(
            resolve_status_badge_label_with(badge, crate::model::OverlayLang::En, |_| true),
            badge.fallback_label()
        );
        assert_eq!(
            resolve_status_badge_label_with(badge, crate::model::OverlayLang::Ja, |_| false),
            None
        );
    }
    assert_eq!(
        resolve_status_badge_label_with(
            PlaybackStatusBadge::None,
            crate::model::OverlayLang::Ja,
            |_| true
        ),
        None
    );

    // 実機フォント検証（Linux DejaVu Sans / Windows Arial が存在する場合にフォールバックと幅を確認）
    let mut candidate_fonts: Vec<std::path::PathBuf> = Vec::new();
    if let Some(windir) = std::env::var_os("WINDIR") {
        candidate_fonts.push(
            std::path::PathBuf::from(windir)
                .join("Fonts")
                .join("arial.ttf"),
        );
    }
    candidate_fonts.push(std::path::PathBuf::from(
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ));
    candidate_fonts.push(std::path::PathBuf::from(
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ));
    for path in candidate_fonts {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
            .expect("latin font parse");
        for badge in [
            PlaybackStatusBadge::Buffering,
            PlaybackStatusBadge::Reconnecting,
            PlaybackStatusBadge::Error,
        ] {
            let resolved = resolve_status_badge_label(badge, crate::model::OverlayLang::Ja, &font);
            assert_eq!(
                resolved,
                badge.fallback_label(),
                "日本語非収録フォント ({}) では英語ラベルへフォールバックすること",
                path.display()
            );
            let text = resolved.expect("fallback text");
            let text_w = measure_text_width(&font, text, 10.5);
            assert!(
                text_w <= STATUS_BADGE_WIDTH_LOGICAL as f32 - 20.0,
                "英語フォールバック文字列がバッジ幅内に収まること ({text}: {text_w:.1}px)"
            );
        }
        break;
    }
}

#[test]
fn status_badge_narrow_live_170px_avoids_jump_to_live_overlap() {
    use crate::model::PlaybackStatusBadge;

    let layout =
        compute_control_bar_layout((170.0, 300.0), true, false).expect("170px live layout");
    let jump_rect = layout
        .widget_rect(ControlWidget::JumpToLive)
        .expect("JumpToLive rect");
    let placement = compute_status_badge_placement(&layout).expect("badge placement");
    assert_eq!(placement.slot, StatusBadgeSlot::AboveBar);
    assert!(
        placement.rect.bottom() <= layout.bar_rect.y,
        "170px ライブ窓ではバッジを操作バー上端の外側に配置すること"
    );
    let overlaps_jump = placement.rect.x < jump_rect.right()
        && placement.rect.right() > jump_rect.x
        && placement.rect.y < jump_rect.bottom()
        && placement.rect.bottom() > jump_rect.y;
    assert!(
        !overlaps_jump,
        "バッジ ({:?}) が JumpToLive ({:?}) と重なってはならない",
        placement.rect, jump_rect
    );

    // 実ラスタライズでも「ライブ先頭へ」領域（ベースバー内）はバッジなし時と完全一致する。
    let mut base_key = ControlBarVisualKey {
        surface_width: 170,
        surface_height: 300,
        bar_height_px: 64,
        scale_milli: 1000,
        paused: false,
        is_live: true,
        position_sec: 0,
        duration_sec: None,
        seek_fill_px: 0,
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
    let mut cache = ControlBarOverlayCache::new();
    let plain = cache.ensure_rendered(base_key.clone()).expect("plain");
    assert_eq!(plain.height, 64);
    let plain_rgba = plain.rgba.to_vec();

    base_key.status_badge = PlaybackStatusBadge::Buffering;
    let with_badge = cache.ensure_rendered(base_key.clone()).expect("badge");
    let expected_headroom = control_bar_badge_headroom_px(1.0, 300, 64);
    assert_eq!(with_badge.height, 64 + expected_headroom);
    let headroom_bytes = 170 * expected_headroom as usize * 4;
    assert_eq!(
        &with_badge.rgba[headroom_bytes..],
        plain_rgba.as_slice(),
        "上端外配置のため JumpToLive を含むベースバー画素が 1 バイトも覆われないこと"
    );
    // ヘッドルーム左端（バッジ外）は完全透明であること。
    for y in 0..expected_headroom as usize {
        assert_eq!(with_badge.rgba[y * 170 * 4 + 3], 0);
    }

    // バッジ解除後は元の高さ・画素へ完全復帰すること。
    base_key.status_badge = PlaybackStatusBadge::None;
    let cleared = cache.ensure_rendered(base_key).expect("cleared");
    assert_eq!(cleared.height, 64);
    assert_eq!(cleared.rgba, plain_rgba.as_slice());

    // 狭幅 VOD でホバー時刻ピルと状態バッジが同時表示されても縦に重ならないこと。
    let vod_key = ControlBarVisualKey {
        surface_width: 360,
        surface_height: 360,
        bar_height_px: 64,
        scale_milli: 1000,
        paused: false,
        is_live: false,
        position_sec: 30,
        duration_sec: Some(120),
        seek_fill_px: 60,
        hover_preview_sec: Some(60),
        hover_x_px: Some(180),
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 100,
        muted: false,
        lang: crate::model::OverlayLang::Ja,
        open_popover: None,
        fullscreen: false,
        hovered_widget: Some(ControlWidget::SeekTrack),
        pressed_widget: None,
        seeking: false,
        status_badge: PlaybackStatusBadge::Reconnecting,
    };
    let both = cache.ensure_rendered(vod_key).expect("vod badge+hover");
    assert_eq!(
        both.height,
        64 + control_bar_badge_headroom_px(1.0, 360, 64) + control_bar_headroom_px(1.0, 360, 64)
    );
}

/// P1-OVL-01: ControlWidget::Screenshot の各幅レイアウト（180/200/280/360/480, VOD/Live）、
/// 状態バッジ右側分類、および draw_camera_icon の画素ラスタライズ検証。
#[test]
fn p1_ovl_01_screenshot_layout_badge_classification_and_camera_icon() {
    use super::raster::draw_camera_icon;

    // 180px / 199px (< 200): Screenshot 非表示
    for w in [180.0, 199.0] {
        let tiny = compute_control_bar_layout((w, 270.0), false, false).expect("tiny");
        assert!(
            tiny.widget_rect(ControlWidget::Screenshot).is_none(),
            "w={w}: Screenshot must be hidden below 200px"
        );
        assert!(tiny.widget_rect(ControlWidget::Fullscreen).is_some());
    }

    // 200px / 279px / 280px / 360px / 480px (UI-B): 右側 [Screenshot, SettingsButton, Fullscreen] = 92px
    for (w, is_live) in [
        (200.0, false),
        (200.0, true),
        (279.0, false),
        (279.0, true),
        (280.0, false),
        (280.0, true),
        (360.0, false),
        (360.0, true),
        (480.0, false),
        (480.0, true),
    ] {
        let layout = compute_control_bar_layout((w, 270.0), is_live, true).expect("layout");
        let shot = layout
            .widget_rect(ControlWidget::Screenshot)
            .expect("screenshot present");
        let gear = layout
            .widget_rect(ControlWidget::SettingsButton)
            .expect("settings present");
        let fs = layout
            .widget_rect(ControlWidget::Fullscreen)
            .expect("fullscreen present");
        assert!(shot.right() < gear.x && gear.right() < fs.x);
        assert_eq!((fs.right() - shot.x).round() as i32, 92);
        if w >= 280.0 {
            assert!(
                layout.volume_label_rect.is_some(),
                "w={w} is_live={is_live}: volume label must remain"
            );
        }
        if w >= 360.0 {
            assert!(layout.widget_rect(ControlWidget::VolumeTrack).is_some());
        }
        if w >= 480.0 && !is_live {
            assert!(layout.widget_rect(ControlWidget::SkipBack).is_some());
            assert!(layout.widget_rect(ControlWidget::SkipForward).is_some());
        }
        // 全ウィジェット非重複・リサイズ帯内側
        for (i, a) in layout.widgets.iter().enumerate() {
            assert!(a.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL);
            assert!(a.rect.right() <= w - RESIZE_SIDE_BOTTOM_LOGICAL);
            for b in &layout.widgets[i + 1..] {
                let overlap_x = a.rect.x < b.rect.right() && b.rect.x < a.rect.right();
                let overlap_y = a.rect.y < b.rect.bottom() && b.rect.y < a.rect.bottom();
                assert!(
                    !(overlap_x && overlap_y),
                    "w={w} is_live={is_live}: overlap between {:?} and {:?}",
                    a.widget,
                    b.widget
                );
            }
        }
    }

    // 状態バッジ右側分類 (UI-B 92px): W=480 は空き 114px (>= 94px) のため StaticRow2 復帰、W=640 も StaticRow2。
    let l480 = compute_control_bar_layout((480.0, 270.0), false, true).expect("480");
    let b480 = compute_status_badge_placement(&l480).expect("badge 480");
    assert_eq!(b480.slot, StatusBadgeSlot::StaticRow2);
    let shot480 = l480
        .widget_rect(ControlWidget::Screenshot)
        .expect("shot 480");
    assert!(
        b480.rect.right() <= shot480.x,
        "StaticRow2 badge must not overlap Screenshot at 480px"
    );
    let l640 = compute_control_bar_layout((640.0, 270.0), false, true).expect("640");
    let b640 = compute_status_badge_placement(&l640).expect("badge 640");
    assert_eq!(b640.slot, StatusBadgeSlot::StaticRow2);
    let shot640 = l640
        .widget_rect(ControlWidget::Screenshot)
        .expect("shot 640");
    assert!(
        b640.rect.right() <= shot640.x,
        "StaticRow2 badge must not overlap Screenshot"
    );

    // draw_camera_icon: 1x / 1.5x でボタン矩形内に左右対称の非ゼロ画素が描かれ、範囲外に漏れないこと。
    for (bw, bh, s) in [(28usize, 26usize, 1.0f32), (42usize, 39usize, 1.5f32)] {
        let mut buf = vec![0u8; bw * bh * 4];
        draw_camera_icon(
            &mut buf,
            bw,
            bh,
            bw as f32 * 0.5,
            bh as f32 * 0.5,
            s,
            [1.0, 1.0, 1.0, 1.0],
        );
        let mut min_x = bw;
        let mut max_x = 0usize;
        let mut min_y = bh;
        let mut max_y = 0usize;
        let mut painted = 0usize;
        for y in 0..bh {
            for x in 0..bw {
                let a = buf[(y * bw + x) * 4 + 3];
                if a > 0 {
                    painted += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(painted > 20, "scale={s}: camera icon should paint pixels");
        assert!(
            min_x >= 1 && max_x < bw - 1 && min_y >= 1 && max_y < bh - 1,
            "scale={s}: icon should stay inside button bounds: x={min_x}..={max_x}, y={min_y}..={max_y}"
        );
        // 左右対称性チェック（中央列を基準）
        let mut asym = 0usize;
        for y in 0..bh {
            for x in 0..bw {
                let mx = bw - 1 - x;
                let a0 = buf[(y * bw + x) * 4 + 3] as i32;
                let a1 = buf[(y * bw + mx) * 4 + 3] as i32;
                if (a0 - a1).abs() > 8 {
                    asym += 1;
                }
            }
        }
        assert_eq!(asym, 0, "scale={s}: camera icon should be symmetric");
    }
}

/// OVM-UI-01: 歯車階層メニュー項目構成（VOD/Live）、JA/EN ラベル、幅定数ガード、および遷移矢印描画を検証する。
#[test]
fn ovm_ui_01_settings_hierarchy_ja_en_labels_width_guards_and_chevrons() {
    use super::raster::draw_chevron_icon;
    use crate::model::{OverlayAudioDevice, OverlayLang, OverlaySubTrack, SidSelection};

    assert_eq!(POPOVER_SETTINGS_WIDTH_LOGICAL, 220.0);
    const {
        assert!(
            POPOVER_SPEED_WIDTH_LOGICAL <= 148.0,
            "狭幅 AboveBar 非交差契約のため POPOVER_SPEED_WIDTH_LOGICAL <= 148.0 必須"
        );
    }

    let tracks = vec![OverlaySubTrack {
        id: 3,
        language: String::new(),
        automatic: true,
    }];
    let devices = vec![OverlayAudioDevice {
        name: "wasapi/dev1".to_string(),
        description: "Speakers (Test)".to_string(),
    }];
    let qualities = vec![
        crate::model::OverlayQualityOption {
            format: "bv*[height<=1080]+ba".to_string(),
            label: "1080p".to_string(),
            selected: true,
        },
        crate::model::OverlayQualityOption {
            format: "bv*+ba/b".to_string(),
            label: "Best".to_string(),
            selected: false,
        },
    ];
    let make_data =
        |lang: OverlayLang, is_live: bool, loading: bool, a: Option<f64>, b: Option<f64>| {
            PopoverData {
                lang,
                is_live,
                speed_centi: 125,
                sid: SidSelection::Track(3),
                sub_tracks: &tracks,
                audio_device: "wasapi/dev1",
                audio_devices: &devices,
                audio_devices_rev: 9,
                audio_devices_loading: loading,
                quality_options: &qualities,
                quality_options_rev: 4,
                loop_mode: crate::model::OverlayLoopMode::All,
                can_bookmark: !is_live,
                can_chat_popout: true,
                ab_loop_a: a,
                ab_loop_b: b,
            }
        };

    let ctrl = compute_control_bar_layout((640.0, 400.0), false, false).expect("ctrl");

    // VOD SettingsRoot（can_chat_popout=true）: 9 項目（画質・速度・字幕・音声・ループ・A-B・リンクコピー・ブックマーク・チャットをポップアウト）
    let vod_data = make_data(OverlayLang::Ja, false, false, Some(12.0), None);
    let vod_ids = build_popover_item_ids(PopoverKind::SettingsRoot, &vod_data);
    assert_eq!(
        vod_ids,
        vec![
            PopoverItemId::OpenQuality,
            PopoverItemId::OpenSpeed,
            PopoverItemId::OpenSubtitle,
            PopoverItemId::OpenAudioDevice,
            PopoverItemId::CycleLoop,
            PopoverItemId::CycleAbLoop,
            PopoverItemId::CopyLink,
            PopoverItemId::AddBookmark,
            PopoverItemId::ChatPopout,
        ]
    );
    // can_chat_popout=false のときは VOD 8 項目
    let vod_no_chat = PopoverData {
        can_chat_popout: false,
        ..vod_data
    };
    assert_eq!(
        build_popover_item_ids(PopoverKind::SettingsRoot, &vod_no_chat).len(),
        8
    );
    assert!(
        !build_popover_item_ids(PopoverKind::SettingsRoot, &vod_no_chat)
            .contains(&PopoverItemId::ChatPopout)
    );
    // Live（can_bookmark=false, can_chat_popout=true）: 7 項目
    let live_data = make_data(OverlayLang::En, true, false, None, None);
    let live_ids = build_popover_item_ids(PopoverKind::SettingsRoot, &live_data);
    assert_eq!(
        live_ids,
        vec![
            PopoverItemId::OpenQuality,
            PopoverItemId::OpenSpeed,
            PopoverItemId::OpenSubtitle,
            PopoverItemId::OpenAudioDevice,
            PopoverItemId::CycleLoop,
            PopoverItemId::CopyLink,
            PopoverItemId::ChatPopout,
        ]
    );
    // Live（can_bookmark=false, can_chat_popout=false）: 6 項目
    let live_no_chat = PopoverData {
        can_chat_popout: false,
        ..live_data
    };
    assert_eq!(
        build_popover_item_ids(PopoverKind::SettingsRoot, &live_no_chat).len(),
        6
    );
    // quality_options が空のときは OpenQuality を非表示にし、Quality サブメニュー自体も空で返す
    let empty_q_data = PopoverData {
        quality_options: &[],
        ..live_data
    };
    assert!(
        !build_popover_item_ids(PopoverKind::SettingsRoot, &empty_q_data)
            .contains(&PopoverItemId::OpenQuality)
    );
    assert!(build_popover_item_ids(PopoverKind::Quality, &empty_q_data).is_empty());

    // 640x360 標準ウィンドウでは VOD 9 項目がスクロールなしで全表示されること
    let ctrl_360 = compute_control_bar_layout((640.0, 360.0), false, false).expect("ctrl 360");
    let vod_layout_360 = compute_popover_layout(
        PopoverKind::SettingsRoot,
        (640.0, 360.0),
        &ctrl_360,
        &vod_ids,
        0,
    )
    .expect("vod layout 360");
    assert_eq!(vod_layout_360.total_items, 9);
    assert_eq!(vod_layout_360.visible_items, 9);
    assert_eq!(vod_layout_360.max_scroll_offset, 0);

    let vod_layout = compute_popover_layout(
        PopoverKind::SettingsRoot,
        (640.0, 400.0),
        &ctrl,
        &vod_ids,
        0,
    )
    .expect("vod layout");
    let ja_root =
        build_popover_visual_key(&vod_layout, 640, 400, 1.0, &vod_data, None, None).expect("ja");
    assert!(ja_root.items[0].trailing_chevron);
    assert_eq!(ja_root.items[0].label, "画質 (1080p)");
    assert!(ja_root.items[1].trailing_chevron);
    assert_eq!(ja_root.items[1].label, "再生速度 (1.25x)");
    assert_eq!(ja_root.items[2].label, "字幕 (トラック 3 (自動))");
    assert_eq!(ja_root.items[3].label, "音声出力先");
    assert_eq!(ja_root.items[4].label, "ループ: 全体");
    assert!(ja_root.items[4].selected);
    assert_eq!(ja_root.items[5].label, "A-B リピート: B 点を設定 (00:12)");
    assert!(ja_root.items[5].selected);
    assert_eq!(ja_root.items[6].label, "リンクコピー");
    assert_eq!(ja_root.items[7].label, "ブックマーク追加");
    assert_eq!(ja_root.items[8].label, "チャットをポップアウト");

    let en_data = make_data(OverlayLang::En, false, false, Some(10.0), Some(25.0));
    let en_root =
        build_popover_visual_key(&vod_layout, 640, 400, 1.0, &en_data, None, None).expect("en");
    assert_eq!(en_root.items[0].label, "Quality (1080p)");
    assert_eq!(en_root.items[1].label, "Speed (1.25x)");
    assert_eq!(en_root.items[2].label, "Subtitles (Track 3 (Auto))");
    assert_eq!(en_root.items[3].label, "Audio output");
    assert_eq!(en_root.items[4].label, "Loop: all");
    assert_eq!(en_root.items[5].label, "A-B Loop: Clear (00:10-00:25)");
    assert_eq!(en_root.items[6].label, "Copy link");
    assert_eq!(en_root.items[7].label, "Add bookmark");
    assert_eq!(en_root.items[8].label, "Pop out chat");

    // Quality サブメニュー: Back + rev 付き候補一覧
    let q_ids = build_popover_item_ids(PopoverKind::Quality, &en_data);
    assert_eq!(
        q_ids,
        vec![
            PopoverItemId::BackToSettings,
            PopoverItemId::QualityOption { rev: 4, index: 0 },
            PopoverItemId::QualityOption { rev: 4, index: 1 },
        ]
    );
    let q_layout = compute_popover_layout(PopoverKind::Quality, (640.0, 400.0), &ctrl, &q_ids, 0)
        .expect("q layout");
    let q_key =
        build_popover_visual_key(&q_layout, 640, 400, 1.0, &en_data, None, None).expect("q key");
    assert!(q_key.items[0].leading_back);
    assert_eq!(q_key.items[1].label, "1080p");
    assert!(q_key.items[1].selected);
    assert_eq!(q_key.items[2].label, "Best");
    assert!(!q_key.items[2].selected);
    // 狭高ウィンドウ (480x270) では 9 件の SettingsRoot が 5 可視行 + スクロール可能になること
    let ctrl_270 = compute_control_bar_layout((480.0, 270.0), false, false).expect("ctrl 270");
    let vod_narrow = compute_popover_layout(
        PopoverKind::SettingsRoot,
        (480.0, 270.0),
        &ctrl_270,
        &vod_ids,
        0,
    )
    .expect("vod narrow");
    assert_eq!(vod_narrow.total_items, 9);
    assert_eq!(vod_narrow.visible_items, 5);
    assert_eq!(vod_narrow.max_scroll_offset, 4);

    // AudioDevice 階層: Back + Reload/Loading + Auto + 実デバイス
    let ad_loading = make_data(OverlayLang::En, false, true, None, None);
    let ad_ids = build_popover_item_ids(PopoverKind::AudioDevice, &ad_loading);
    assert_eq!(
        ad_ids,
        vec![
            PopoverItemId::BackToSettings,
            PopoverItemId::AudioDeviceRefresh,
            PopoverItemId::AudioDeviceAuto,
            PopoverItemId::AudioDevice { rev: 9, index: 0 },
        ]
    );
    let ad_layout =
        compute_popover_layout(PopoverKind::AudioDevice, (640.0, 400.0), &ctrl, &ad_ids, 0)
            .expect("ad layout");
    let ad_key =
        build_popover_visual_key(&ad_layout, 640, 400, 1.0, &ad_loading, None, None).expect("ad");
    assert!(ad_key.items[0].leading_back);
    assert_eq!(ad_key.items[0].label, "Back");
    assert_eq!(ad_key.items[1].label, "Loading...");
    assert_eq!(ad_key.items[2].label, "Auto (default)");
    assert!(!ad_key.items[2].selected);
    assert_eq!(ad_key.items[3].label, "Speakers (Test)");
    assert!(ad_key.items[3].selected);

    // 遷移矢印（< / >）が非ゼロかつ左右反転対称に描画されること
    let mut left_buf = vec![0u8; 16 * 16 * 4];
    let mut right_buf = vec![0u8; 16 * 16 * 4];
    draw_chevron_icon(&mut left_buf, 16, 16, 8.0, 8.0, 1.0, true, [1.0; 4]);
    draw_chevron_icon(&mut right_buf, 16, 16, 8.0, 8.0, 1.0, false, [1.0; 4]);
    assert!(left_buf.iter().any(|&b| b > 0));
    for y in 0..16 {
        for x in 0..16 {
            let a_l = left_buf[(y * 16 + x) * 4 + 3] as i32;
            let a_r = right_buf[(y * 16 + (15 - x)) * 4 + 3] as i32;
            assert!(
                (a_l - a_r).abs() <= 1,
                "chevron mirror mismatch at ({x},{y})"
            );
        }
    }
}

/// OVM-UI-02: ControlBarStaticKey が lang 切替で無効化される一方、
/// サブメニュー遷移（Some(SettingsRoot) -> Some(Speed)）では静的層を再ラスタライズしないことを検証する。
#[test]
fn ovm_ui_02_control_bar_static_cache_lang_invalidation_and_popover_nav_reuse() {
    let mut cache = ControlBarOverlayCache::new();
    let base_key = ControlBarVisualKey {
        surface_width: 640,
        surface_height: 360,
        bar_height_px: 64,
        scale_milli: 1000,
        lang: crate::model::OverlayLang::Ja,
        paused: false,
        is_live: true,
        position_sec: 0,
        duration_sec: None,
        seek_fill_px: 0,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 100,
        muted: false,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: crate::model::PlaybackStatusBadge::None,
    };

    cache.ensure_rendered(base_key.clone()).expect("ja live");
    assert_eq!(cache.static_rasterize_count(), 1);

    // lang 切替（ライブボタン「ライブ先頭へ」->「Jump to Live」）で静的キャッシュが無効化される
    let en_key = ControlBarVisualKey {
        lang: crate::model::OverlayLang::En,
        ..base_key.clone()
    };
    cache.ensure_rendered(en_key.clone()).expect("en live");
    assert_eq!(cache.static_rasterize_count(), 2);

    // None -> Some(SettingsRoot) は歯車アクティブ化のため再ラスタライズする
    let root_key = ControlBarVisualKey {
        open_popover: Some(PopoverKind::SettingsRoot),
        ..en_key.clone()
    };
    cache.ensure_rendered(root_key).expect("settings root");
    assert_eq!(cache.static_rasterize_count(), 3);

    // Some(SettingsRoot) -> Some(Speed) は見た目同一のため静的キャッシュを再利用する
    let speed_key = ControlBarVisualKey {
        open_popover: Some(PopoverKind::Speed),
        ..en_key
    };
    cache.ensure_rendered(speed_key).expect("speed submenu");
    assert_eq!(cache.static_rasterize_count(), 3);
}

/// P4-OV-01: SponsorBlock 区間帯量子化（最小幅・DPI 100%〜200%・右端非はみ出し）・
/// ホバーラベル優先順位（時刻一致優先→視覚帯フォールバック）・Z順ピクセル検証・
/// 200px 狭幅ツールチップ省略・静的層再ラスタライズ 0 回を検証する。
#[test]
fn p4_ov_01_sponsor_bands_quantize_z_order_tooltip_and_static_cache_reuse() {
    use crate::model::{OverlayLang, OverlaySponsorSegment, PlaybackStatusBadge};

    let segs = vec![
        OverlaySponsorSegment {
            start: 0.0,
            end: 0.1,
            color_rgb: 0x00D400,
            label: "スポンサー (スキップ)".to_string(),
        },
        OverlaySponsorSegment {
            start: 99.9,
            end: 100.0,
            color_rgb: 0x0080FF,
            label: "アウトロ (手動)".to_string(),
        },
        OverlaySponsorSegment {
            start: 20.0,
            end: 60.0,
            color_rgb: 0xFF00_FF00, // 上位 8bit マスク確認
            label: "Sponsor (Skip)".to_string(),
        },
    ];
    for scale in [1.0_f64, 1.25, 1.5, 2.0] {
        let track_w = 180.7 * scale;
        let track_w_floor = track_w.floor() as u32;
        let indexed = quantize_sponsor_bands_with_indices(&segs, Some(100.0), track_w, scale);
        assert_eq!(indexed.len(), 3);
        let min_w = (2.0 * scale).round().max(2.0) as u32;
        for (band, _) in &indexed {
            assert!(band.width_px >= min_w);
            assert!(band.start_px + band.width_px <= track_w_floor);
            assert!(band.color_rgb <= 0x00FF_FFFF);
        }
        assert_eq!(indexed[2].0.color_rgb, 0x0000FF00);
    }

    // ホバーラベル優先順位: 正確な時刻一致が視覚帯フォールバックより優先される
    let indexed = quantize_sponsor_bands_with_indices(&segs, Some(100.0), 100.0, 1.0);
    assert_eq!(
        resolve_hover_sponsor_label(&segs, &indexed, 0.05, Some(50)),
        Some("スポンサー (スキップ)".to_string())
    );
    // 最小幅拡大された先頭帯（[0, 2) px）内、時刻は区間外 (1.5s) のときは視覚帯ヒットへフォールバック
    assert_eq!(
        resolve_hover_sponsor_label(&segs, &indexed, 1.5, Some(1)),
        Some("スポンサー (スキップ)".to_string())
    );
    // 帯からも時刻からも外れたら None
    assert_eq!(
        resolve_hover_sponsor_label(&segs, &indexed, 10.0, Some(8)),
        None
    );
    assert_eq!(
        resolve_hover_sponsor_label(&segs, &indexed, 10.0, None),
        None
    );

    // Z順ピクセル検証: 赤進捗バー上・白つまみ下、かつ帯変更で静的層再ラスタライズ 0 回
    let mut cache = ControlBarOverlayCache::new();
    let w = 640u32;
    let h = 360u32;
    let bar_h = control_bar_height_px(1.0, h);
    let ctrl = compute_control_bar_layout((640.0, 360.0), false, false).expect("ctrl");
    let track = ctrl.seek_track_rect.expect("track");
    let base_key = ControlBarVisualKey {
        surface_width: w,
        surface_height: h,
        bar_height_px: bar_h,
        scale_milli: 1000,
        lang: OverlayLang::Ja,
        paused: false,
        is_live: false,
        position_sec: 50,
        duration_sec: Some(100),
        seek_fill_px: (track.width * 0.5).round() as u32,
        hover_preview_sec: None,
        hover_x_px: None,
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 100,
        muted: false,
        open_popover: None,
        fullscreen: false,
        hovered_widget: None,
        pressed_widget: None,
        seeking: false,
        status_badge: PlaybackStatusBadge::None,
    };
    let plain_rgba = cache
        .ensure_rendered(base_key.clone())
        .expect("plain")
        .rgba
        .to_vec();
    assert_eq!(cache.static_rasterize_count(), 1);

    // 中央 (つまみ上) を覆う緑帯 (#00FF00) と、左側の赤進捗上を覆う青帯 (#0080FF)
    let blue_band = ControlBarSponsorBand {
        start_px: 10,
        width_px: 40,
        color_rgb: 0x0000FF,
    };
    let green_band = ControlBarSponsorBand {
        start_px: base_key.seek_fill_px.saturating_sub(10),
        width_px: 20,
        color_rgb: 0x00FF00,
    };
    let band_key = ControlBarVisualKey {
        sponsor_bands: vec![blue_band, green_band],
        ..base_key.clone()
    };
    let with_bands = cache.ensure_rendered(band_key).expect("with bands");
    let rail_center_y = (track.y - ctrl.bar_rect.y + track.height * 0.5).round() as usize;
    let blue_x = track.x.round() as usize + 25;
    let blue_px = &with_bands.rgba[(rail_center_y * w as usize + blue_x) * 4..][..3];
    assert!(
        blue_px[2] > blue_px[0],
        "青帯が赤進捗バーの上に描画されること: {blue_px:?}"
    );
    let thumb_x = track.x.round() as usize + base_key.seek_fill_px as usize;
    let thumb_px = &with_bands.rgba[(rail_center_y * w as usize + thumb_x) * 4..][..3];
    assert!(
        thumb_px[0] > 200 && thumb_px[1] > 200 && thumb_px[2] > 200,
        "白つまみが緑帯の上に描画されること: {thumb_px:?}"
    );
    assert_eq!(
        cache.static_rasterize_count(),
        1,
        "SponsorBlock 帯の追加で静的ベース層を再ラスタライズしないこと"
    );

    // 帯解除で静的層再構築なしに元画素へ完全復帰すること
    let restored = cache.ensure_rendered(base_key).expect("restored");
    assert_eq!(restored.rgba, plain_rgba.as_slice());
    assert_eq!(cache.static_rasterize_count(), 1);

    // 200px 狭幅（100%/150%/200% DPI）で長いツールチップラベルが左右端へはみ出さず、
    // AboveBar バッジ領域へも侵入しないこと
    for (w, h, scale_milli) in [
        (200u32, 200u32, 1000u32),
        (300, 300, 1500),
        (400, 400, 2000),
        (200, 200, 1500),
        (200, 200, 2000),
    ] {
        let scale = f64::from(scale_milli) / 1000.0;
        let narrow_bar_h = control_bar_height_px(scale, h);
        let badge_h = control_bar_badge_headroom_px(scale, h, narrow_bar_h);
        let seek_h = control_bar_headroom_px(scale, h.saturating_sub(badge_h), narrow_bar_h);
        let head_h = badge_h + seek_h;
        let base_narrow_key = ControlBarVisualKey {
            surface_width: w,
            surface_height: h,
            bar_height_px: narrow_bar_h,
            scale_milli,
            lang: OverlayLang::Ja,
            paused: false,
            is_live: false,
            position_sec: 30,
            duration_sec: Some(120),
            seek_fill_px: 30,
            hover_preview_sec: None,
            hover_x_px: None,
            sponsor_bands: vec![ControlBarSponsorBand {
                start_px: 10,
                width_px: 30,
                color_rgb: 0x00D400,
            }],
            hover_sponsor_label: None,
            volume_percent: 100,
            muted: false,
            open_popover: None,
            fullscreen: false,
            hovered_widget: None,
            pressed_widget: None,
            seeking: false,
            status_badge: PlaybackStatusBadge::Buffering,
        };
        let badge_only_rgba = cache
            .ensure_rendered(base_narrow_key.clone())
            .expect("badge only")
            .rgba[..badge_h as usize * w as usize * 4]
            .to_vec();
        let narrow_key = ControlBarVisualKey {
            hover_preview_sec: Some(83),
            hover_x_px: Some(w.saturating_sub(10)),
            hover_sponsor_label: Some(
                "非常に長い SponsorBlock カテゴリ説明と動作ラベル文字列 (自動スキップ)".to_string(),
            ),
            hovered_widget: Some(ControlWidget::SeekTrack),
            ..base_narrow_key
        };
        let narrow_rendered = cache.ensure_rendered(narrow_key).expect("narrow tooltip");
        assert_eq!(
            &narrow_rendered.rgba[..badge_h as usize * w as usize * 4],
            badge_only_rgba.as_slice(),
            "ホバーピルが AboveBar バッジ領域へ侵入しないこと (w={w}, scale={scale})"
        );
        // ヘッドルーム領域の左右端ピクセルにはツールチップが食い込まないこと
        for y in 0..head_h as usize {
            let row = y * w as usize * 4;
            assert_eq!(
                narrow_rendered.rgba[row + 3],
                0,
                "左端 x=0 非はみ出し (w={w}, scale={scale})"
            );
            assert_eq!(
                narrow_rendered.rgba[row + (w as usize - 1) * 4 + 3],
                0,
                "右端 x=w-1 非はみ出し (w={w}, scale={scale})"
            );
        }
    }
}
