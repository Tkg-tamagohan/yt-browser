//! 常時最前面ボーダーレス再生窓の上端タイトルバー・下端コントロールバーレイアウト、
//! 6 段階ヒットテスト、および RGBA8 ラスタライズキャッシュを担う純粋ドメインモジュール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::subtitle::shared_system_font` のみを参照し、
//! `window`、`render`、`session` への逆参照を持たない。

mod control_bar;
mod layout;
mod raster;
mod title_bar;

pub use control_bar::{
    format_time_display, format_timestamp_seconds, quantize_duration_sec, quantize_position_sec,
    quantize_seek_fill_px, quantize_speed_centi, quantize_volume_percent, ControlBarOverlayCache,
    ControlBarVisualKey,
};
pub use layout::{
    compute_control_bar_layout, compute_title_bar_layout, control_bar_height_px, hit_test_window,
    hit_test_window_with_context, is_pos_in_window, seek_ratio_at_x, title_bar_height_px,
    volume_percent_at_x, ButtonLayout, ControlBarLayout, ControlWidget, ControlWidgetLayout,
    HitTestContext, HitZone, LogicalRect, PopoverItemId, PopoverItemLayout, PopoverKind,
    PopoverLayout, ResizeEdge, TitleBarButton, TitleBarLayout,
    ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL, BUTTON_GAP_LOGICAL, BUTTON_HEIGHT_LOGICAL,
    BUTTON_RIGHT_MARGIN_LOGICAL, BUTTON_TOP_MARGIN_LOGICAL, BUTTON_WIDTH_LOGICAL,
    CONTROL_BAR_BOTTOM_MARGIN_LOGICAL, CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL,
    CONTROL_BAR_HEIGHT_LOGICAL, CONTROL_BAR_PADDING_X_LOGICAL, CONTROL_BAR_ROW_GAP_LOGICAL,
    CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL, CONTROL_BAR_TOP_PADDING_LOGICAL,
    CONTROL_BUTTON_GAP_LOGICAL, CONTROL_BUTTON_WIDTH_LOGICAL, JUMP_TO_LIVE_WIDTH_LOGICAL,
    LIVE_BADGE_WIDTH_LOGICAL, MAX_VOLUME_PERCENT, RESIZE_CORNER_LOGICAL,
    RESIZE_SIDE_BOTTOM_LOGICAL, RESIZE_TOP_LOGICAL, RIGHT_CLICK_SLOP_LOGICAL,
    TITLE_BAR_HEIGHT_LOGICAL, TITLE_BUTTON_GAP_LOGICAL, TITLE_LEFT_MARGIN_LOGICAL,
    TITLE_MIN_WINDOW_WIDTH_LOGICAL, VOLUME_LABEL_WIDTH_LOGICAL, VOLUME_TRACK_WIDTH_LOGICAL,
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

/// 1 フレーム分のオーバーレイ視覚キー組（上端・下端）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlayFrameVisualKeys {
    pub title_bar: Option<TitleBarVisualKey>,
    pub control_bar: Option<ControlBarVisualKey>,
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
}
