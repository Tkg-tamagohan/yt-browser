//! 常時最前面ボーダーレス再生窓の上端タイトルバー・下端コントロールバーレイアウト、
//! 6 段階ヒットテスト、および RGBA8 ラスタライズキャッシュを担う純粋ドメインモジュール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::model` と `crate::subtitle::shared_system_font` のみを参照し、
//! `window`、`render`、`session` への逆参照を持たない。

mod control_bar;
mod layout;
mod popover;
mod raster;
mod title_bar;

pub use control_bar::{
    format_speed_label, format_time_display, format_timestamp_seconds, quantize_duration_sec,
    quantize_position_sec, quantize_seek_fill_px, quantize_speed_centi, quantize_volume_percent,
    ControlBarOverlayCache, ControlBarVisualKey,
};
pub use layout::{
    compute_control_bar_layout, compute_popover_layout, compute_title_bar_layout,
    control_bar_height_px, effective_overlay_scale, hit_test_window, hit_test_window_with_context,
    is_pos_in_window, quantize_scale_milli, seek_ratio_at_x, title_bar_height_px,
    volume_percent_at_x, ButtonLayout, ControlBarLayout, ControlWidget, ControlWidgetLayout,
    HitTestContext, HitZone, LogicalRect, PopoverItemId, PopoverItemLayout, PopoverKind,
    PopoverLayout, ResizeEdge, TitleBarButton, TitleBarLayout,
    ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL, BUTTON_GAP_LOGICAL, BUTTON_HEIGHT_LOGICAL,
    BUTTON_RIGHT_MARGIN_LOGICAL, BUTTON_TOP_MARGIN_LOGICAL, BUTTON_WIDTH_LOGICAL,
    CONTROL_BAR_BOTTOM_MARGIN_LOGICAL, CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL,
    CONTROL_BAR_HEIGHT_LOGICAL, CONTROL_BAR_MEDIUM_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_NARROW_MIN_WIDTH_LOGICAL, CONTROL_BAR_NORMAL_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_PADDING_X_LOGICAL, CONTROL_BAR_ROW_GAP_LOGICAL,
    CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL, CONTROL_BAR_SMALL_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_TOP_PADDING_LOGICAL, CONTROL_BUTTON_GAP_LOGICAL, CONTROL_BUTTON_WIDTH_LOGICAL,
    JUMP_TO_LIVE_WIDTH_LOGICAL, LIVE_BADGE_WIDTH_LOGICAL, MAX_VOLUME_PERCENT,
    POPOVER_GAP_ABOVE_BAR_LOGICAL, POPOVER_GAP_BELOW_TITLE_LOGICAL, POPOVER_MAX_VISIBLE_ITEMS,
    POPOVER_MIN_VISIBLE_ITEMS, POPOVER_PADDING_Y_LOGICAL, POPOVER_ROW_HEIGHT_LOGICAL,
    POPOVER_SCROLLBAR_MARGIN_LOGICAL, POPOVER_SCROLLBAR_RESERVED_WIDTH_LOGICAL,
    POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL, POPOVER_SCROLLBAR_WIDTH_LOGICAL,
    POPOVER_SPEED_WIDTH_LOGICAL, POPOVER_SUBTITLE_MAX_WIDTH_LOGICAL, RESIZE_CORNER_LOGICAL,
    RESIZE_SIDE_BOTTOM_LOGICAL, RESIZE_TOP_LOGICAL, RIGHT_CLICK_SLOP_LOGICAL, SEEK_SKIP_SECONDS,
    SKIP_BUTTON_WIDTH_LOGICAL, SPEED_BUTTON_WIDTH_LOGICAL, SUBTITLE_BUTTON_WIDTH_LOGICAL,
    TITLE_BAR_HEIGHT_LOGICAL, TITLE_BUTTON_GAP_LOGICAL, TITLE_LEFT_MARGIN_LOGICAL,
    TITLE_MIN_WINDOW_WIDTH_LOGICAL, VOLUME_LABEL_WIDTH_LOGICAL, VOLUME_TRACK_WIDTH_LOGICAL,
};
pub use popover::{
    build_popover_item_ids, build_popover_visual_key, format_subtitle_track_label,
    selected_popover_item, PopoverOverlayCache, PopoverVisibleItem, PopoverVisualKey,
    SPEED_PRESETS,
};
pub use raster::{measure_text_width, truncate_title_with_ellipsis};
pub use title_bar::{TitleBarOverlayCache, TitleBarVisualKey};

/// ラスタライズ済みオーバーレイ画像への借用ビュー。
#[derive(Debug, Clone, Copy)]
pub struct RenderedOverlay<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub revision: u64,
}

/// 1 フレーム分のオーバーレイ視覚キー組（上端・下端・ポップオーバー）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlayFrameVisualKeys {
    pub title_bar: Option<TitleBarVisualKey>,
    pub control_bar: Option<ControlBarVisualKey>,
    pub popover: Option<PopoverVisualKey>,
}

#[cfg(test)]
mod tests {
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
        let ctrl_layout =
            compute_control_bar_layout(size, false, false).expect("control bar layout");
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
            volume_percent: 80,
            muted: false,
            speed_centi: 100,
            subtitle_active: false,
            open_popover: None,
            fullscreen: false,
            hovered_widget: None,
            pressed_widget: None,
            seeking: false,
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
        let has_widget =
            |layout: &ControlBarLayout, w: ControlWidget| layout.widget_rect(w).is_some();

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
            ControlWidget::SpeedButton,
            ControlWidget::SubtitleButton,
            ControlWidget::Fullscreen,
        ] {
            assert!(has_widget(&normal, w), "normal tier should have {w:?}");
        }

        // ライブ通常幅では SkipBack / SkipForward は省略される
        let normal_live =
            compute_control_bar_layout((480.0, 270.0), true, false).expect("normal live");
        assert!(!has_widget(&normal_live, ControlWidget::SkipBack));
        assert!(!has_widget(&normal_live, ControlWidget::SkipForward));
        assert!(has_widget(&normal_live, ControlWidget::JumpToLive));
        assert!(has_widget(&normal_live, ControlWidget::SpeedButton));
        assert!(has_widget(&normal_live, ControlWidget::SubtitleButton));

        // 2) 360..480 px (中幅): 前後スキップ省略、それ以外は維持
        let medium = compute_control_bar_layout((360.0, 270.0), false, true).expect("medium");
        assert!(medium.time_rect.is_some());
        assert!(medium.show_duration);
        assert!(medium.volume_label_rect.is_some());
        assert!(!has_widget(&medium, ControlWidget::SkipBack));
        assert!(!has_widget(&medium, ControlWidget::SkipForward));
        assert!(has_widget(&medium, ControlWidget::VolumeTrack));
        assert!(has_widget(&medium, ControlWidget::SpeedButton));
        assert!(has_widget(&medium, ControlWidget::SubtitleButton));
        assert!(has_widget(&medium, ControlWidget::Fullscreen));

        // 3) 280..360 px (狭幅): 経過時刻のみ（総尺省略）、音量トラック省略、数値・速度・字幕維持
        let narrow = compute_control_bar_layout((280.0, 270.0), false, false).expect("narrow");
        assert!(narrow.time_rect.is_some());
        assert!(!narrow.show_duration);
        assert!(!has_widget(&narrow, ControlWidget::VolumeTrack));
        assert!(narrow.volume_label_rect.is_some());
        assert!(has_widget(&narrow, ControlWidget::Mute));
        assert!(has_widget(&narrow, ControlWidget::SpeedButton));
        assert!(has_widget(&narrow, ControlWidget::SubtitleButton));
        assert!(has_widget(&narrow, ControlWidget::Fullscreen));

        // 4) 200..280 px (小窓): シークのみ・再生/ミュート/フルスクリーン（速度・字幕省略）
        let small = compute_control_bar_layout((240.0, 200.0), false, false).expect("small");
        assert!(small.time_rect.is_none());
        assert!(small.volume_label_rect.is_none());
        assert!(has_widget(&small, ControlWidget::SeekTrack));
        assert!(has_widget(&small, ControlWidget::PlayPause));
        assert!(has_widget(&small, ControlWidget::Mute));
        assert!(has_widget(&small, ControlWidget::Fullscreen));
        assert!(!has_widget(&small, ControlWidget::SpeedButton));
        assert!(!has_widget(&small, ControlWidget::SubtitleButton));

        let small_live =
            compute_control_bar_layout((240.0, 200.0), true, false).expect("small live");
        assert!(small_live.live_badge_rect.is_none());
        assert!(has_widget(&small_live, ControlWidget::JumpToLive));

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
        let sub_ids = build_popover_item_ids(PopoverKind::Subtitle, &tracks);
        assert_eq!(sub_ids.len(), 130); // なし + 自動 + 128 件
        assert_eq!(sub_ids[0], PopoverItemId::SubtitleNo);
        assert_eq!(sub_ids[1], PopoverItemId::SubtitleAuto);
        assert_eq!(sub_ids[2], PopoverItemId::SubtitleTrack(1));

        // 1) 通常高 (640x400): 最大可視 8 件、max_scroll_offset = 122、Zone 1 / タイトルバー非重複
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
        assert_eq!(pop_top.total_items, 130);
        assert_eq!(pop_top.scroll_offset, 0);
        assert_eq!(pop_top.max_scroll_offset, 122);
        assert_eq!(pop_top.items.len(), 8);
        assert_eq!(pop_top.items[0].id, PopoverItemId::SubtitleNo);
        assert!(pop_top.rect.x >= RESIZE_SIDE_BOTTOM_LOGICAL);
        assert!(pop_top.rect.right() <= 640.0 - RESIZE_SIDE_BOTTOM_LOGICAL);
        assert!(pop_top.rect.y >= TITLE_BAR_HEIGHT_LOGICAL + POPOVER_GAP_BELOW_TITLE_LOGICAL);
        assert!(
            (pop_top.rect.bottom() - (ctrl_wide.bar_rect.y - POPOVER_GAP_ABOVE_BAR_LOGICAL)).abs()
                < 1e-6
        );

        // 2) 128 件スクロール末尾境界クランプ（offset = 9999 -> 122）
        let pop_end = compute_popover_layout(
            PopoverKind::Subtitle,
            (640.0, 400.0),
            &ctrl_wide,
            &sub_ids,
            9999,
        )
        .expect("popover end");
        assert_eq!(pop_end.scroll_offset, 122);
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

        // 4) 狭幅 (< 280 px) でアンカーボタン非表示時は None（自動閉鎖）
        let ctrl_small =
            compute_control_bar_layout((240.0, 360.0), false, false).expect("ctrl small");
        assert!(compute_popover_layout(
            PopoverKind::Speed,
            (240.0, 360.0),
            &ctrl_small,
            &build_popover_item_ids(PopoverKind::Speed, &[]),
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
            100,
            SidSelection::Track(1),
            &tracks,
            None,
            None,
        )
        .expect("popover key1");
        assert_eq!(key1.items.len(), 8);
        assert!(key1.items[2].selected);
        assert_eq!(key1.items[3].label, "言語トラック 002 (自動)");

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
            100,
            SidSelection::Track(128),
            &tracks,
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

        // 3) 字幕アイコンの枠線・内部キャプション線が半幅ストロークで分離され白塊化しないこと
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
            volume_percent: 100,
            muted: false,
            speed_centi: 100,
            subtitle_active: false,
            open_popover: None,
            fullscreen: false,
            hovered_widget: None,
            pressed_widget: None,
            seeking: false,
        };
        let layout = compute_control_bar_layout((640.0, 360.0), false, false).expect("layout");
        let sub_rect = layout
            .widget_rect(ControlWidget::SubtitleButton)
            .expect("subtitle button");
        let rendered = cache.ensure_rendered(key).expect("rendered");
        let cx = (sub_rect.x + sub_rect.width * 0.5) as f32;
        let cy = (sub_rect.y - layout.bar_rect.y + sub_rect.height * 0.5) as f32;
        let x0 = cx - 7.5;
        let y0 = cy - 5.5;
        // draw_segment_sdf の画素中心は (x + 0.5, y + 0.5) のため floor で該当画素を選ぶ
        let pixel_r = |px: f32, py: f32| -> u8 {
            let x = px.floor().max(0.0) as usize;
            let y = py.floor().max(0.0) as usize;
            rendered.rgba[(y * 640 + x) * 4]
        };
        // 上枠線は明るく描画されていること
        assert!(
            pixel_r(cx, y0) > 150,
            "字幕アイコン枠線が描画されていること: r={}",
            pixel_r(cx, y0)
        );
        // 枠内上余白（枠線と上段線の間）および下段 2 分割線の間隙は暗い背景が残ること
        let row2_y = y0 + 11.0 * 0.68;
        let split_gap_r = pixel_r(cx + 0.1, row2_y);
        assert!(
            split_gap_r < 80,
            "字幕アイコン下段 2 分割線の間隙が潰れていないこと: r={split_gap_r}"
        );
        let row1_y = y0 + 11.0 * 0.36;
        let left_inner_gap_r = pixel_r(x0 + 1.3, row1_y);
        assert!(
            left_inner_gap_r < 80,
            "字幕アイコン左枠と上段線の間隙が潰れていないこと: r={left_inner_gap_r}"
        );
        let top_inner_gap_r = pixel_r(cx, y0 + 2.0);
        assert!(
            top_inner_gap_r < 80,
            "字幕アイコン上枠と上段線の間隙が潰れていないこと: r={top_inner_gap_r}"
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
        let sub_ids = build_popover_item_ids(PopoverKind::Subtitle, &tracks);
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
            HitZone::PopoverItem(PopoverItemId::SubtitleNo)
        );
        assert_eq!(
            hit_test_window_with_context((boundary_x - 0.1, row0_mid_y), &ctx_scroll),
            HitZone::PopoverItem(PopoverItemId::SubtitleNo)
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
        let speed_ids = build_popover_item_ids(PopoverKind::Speed, &[]);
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
}
