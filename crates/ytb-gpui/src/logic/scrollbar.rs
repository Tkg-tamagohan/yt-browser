//! GPUI 非依存のスクロールバー幾何計算・チャット自動追従ガード・中ボタンオートスクロール純粋ロジック。
//!
//! GPUI の `ScrollHandle::offset().y` は下方向スクロールほど `0.0` から `-max_offset().y` へ向かう
//! 負値であるため、本モジュールの入口（`ScrollMetrics::from_gpui`）で非負の上端距離 `scroll_top` へ
//! 正規化して符号ミスを遮断する。すべての関数は非有限値（`NaN` / `±Infinity`）に対し安全に
//! `None` / `0.0` / `false` を返す。

/// 右端ヒットテスト帯幅（論理 px）。
pub const SCROLLBAR_TRACK_WIDTH_PX: f32 = 10.0;
/// 通常時の極細つまみ幅（論理 px）。
pub const THUMB_IDLE_WIDTH_PX: f32 = 4.0;
/// ホバー・ドラッグ時の拡張つまみ幅（論理 px）。
pub const THUMB_ACTIVE_WIDTH_PX: f32 = 8.0;
/// 右端マージン（論理 px）。
pub const SCROLLBAR_RIGHT_MARGIN_PX: f32 = 2.0;
/// トラック上下パディング（論理 px）。
pub const SCROLLBAR_TRACK_PADDING_Y_PX: f32 = 2.0;
/// つまみの最小高さ（論理 px）。
pub const MIN_THUMB_HEIGHT_PX: f32 = 24.0;
/// サブピクセル丸め誤差による不要表示を防ぐ最小スクロール可能量（論理 px）。
pub const MIN_SCROLLABLE_DELTA_PX: f32 = 0.5;
/// ライブチャット自動下端追従を維持する下端からの許容距離（論理 px）。
#[cfg(test)]
pub const CHAT_STICK_TO_BOTTOM_THRESHOLD_PX: f32 = 24.0;

/// 中ボタンオートスクロールの不感帯半径（論理 px）。
pub const AUTOSCROLL_DEADZONE_PX: f32 = 12.0;
/// 長押しホールド解放とみなす 2 次元ユークリッド移動距離閾値（論理 px）。
pub const AUTOSCROLL_HOLD_DRAG_THRESHOLD_PX: f32 = 8.0;
/// 長押しホールド解放とみなす押下時間閾値（ms）。
pub const AUTOSCROLL_HOLD_DURATION_MS: u64 = 220;
/// オートスクロール最大速度（論理 px / 秒）。
pub const AUTOSCROLL_MAX_SPEED_PX_PER_SEC: f32 = 2400.0;
/// フレーム遅延スパイク時のジャンプ量上限（秒、50 ms）。
pub const AUTOSCROLL_MAX_DT_SEC: f32 = 0.05;

/// 正規化済みの垂直スクロールメトリクス（すべて非負・有限値）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollMetrics {
    pub viewport_h: f32,
    pub max_scroll_y: f32,
    pub scroll_top: f32,
}

impl ScrollMetrics {
    /// GPUI の `viewport_h`、`offset().y`（負方向）、`max_offset().y`（非負）から正規化する。
    /// 非有限値・`viewport_h <= 0.0`・`max_offset_y <= MIN_SCROLLABLE_DELTA_PX` は `None`。
    pub fn from_gpui(viewport_h: f32, offset_y: f32, max_offset_y: f32) -> Option<Self> {
        if !viewport_h.is_finite() || !offset_y.is_finite() || !max_offset_y.is_finite() {
            return None;
        }
        if viewport_h <= 0.0 || max_offset_y <= MIN_SCROLLABLE_DELTA_PX {
            return None;
        }
        let scroll_top = (-offset_y).clamp(0.0, max_offset_y);
        Some(Self {
            viewport_h,
            max_scroll_y: max_offset_y,
            scroll_top,
        })
    }
}

/// トラック上端（パディング込みローカル Y 座標系）におけるつまみ幾何。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThumbGeometry {
    pub track_top: f32,
    pub track_height: f32,
    pub thumb_top: f32,
    pub thumb_height: f32,
}

impl ThumbGeometry {
    /// ローカル Y 座標がつまみ領域内にあるかを閉区間で判定する（非有限値は `false`）。
    pub fn contains_y(self, local_y: f32) -> bool {
        local_y.is_finite()
            && self.thumb_top.is_finite()
            && self.thumb_height.is_finite()
            && self.thumb_top <= local_y
            && local_y <= self.thumb_top + self.thumb_height
    }
}

/// `ScrollMetrics` からトラックおよびつまみ幾何を算出する。
/// `track_height <= MIN_THUMB_HEIGHT_PX`（`movable_h <= 0.0` となる極小領域）または非有限値は `None`。
pub fn compute_thumb_geometry(metrics: ScrollMetrics) -> Option<ThumbGeometry> {
    if !metrics.viewport_h.is_finite()
        || !metrics.max_scroll_y.is_finite()
        || !metrics.scroll_top.is_finite()
    {
        return None;
    }
    if metrics.viewport_h <= 0.0 || metrics.max_scroll_y <= MIN_SCROLLABLE_DELTA_PX {
        return None;
    }

    let track_top = SCROLLBAR_TRACK_PADDING_Y_PX;
    let track_height = metrics.viewport_h - SCROLLBAR_TRACK_PADDING_Y_PX * 2.0;
    if !track_height.is_finite() || track_height <= MIN_THUMB_HEIGHT_PX {
        return None;
    }

    let content_h = metrics.viewport_h + metrics.max_scroll_y;
    if !content_h.is_finite() || content_h <= 0.0 {
        return None;
    }

    let thumb_height = (track_height * (metrics.viewport_h / content_h))
        .max(MIN_THUMB_HEIGHT_PX)
        .min(track_height);
    let movable_h = track_height - thumb_height;
    if !movable_h.is_finite() || movable_h <= 0.0 {
        return None;
    }

    let ratio = (metrics.scroll_top / metrics.max_scroll_y).clamp(0.0, 1.0);
    let thumb_top = track_top + movable_h * ratio;
    if !thumb_top.is_finite() {
        return None;
    }

    Some(ThumbGeometry {
        track_top,
        track_height,
        thumb_top,
        thumb_height,
    })
}

/// ドラッグ中のローカル Y 座標と把持オフセットから新しい `scroll_top` を算出する。
pub fn scroll_top_from_drag(
    local_y: f32,
    grab_offset_y: f32,
    geom: ThumbGeometry,
    max_scroll_y: f32,
) -> Option<f32> {
    if !local_y.is_finite()
        || !grab_offset_y.is_finite()
        || !geom.track_top.is_finite()
        || !geom.track_height.is_finite()
        || !geom.thumb_height.is_finite()
        || !max_scroll_y.is_finite()
    {
        return None;
    }
    let movable_h = geom.track_height - geom.thumb_height;
    if !movable_h.is_finite() || movable_h <= 0.0 || max_scroll_y <= 0.0 {
        return None;
    }
    let ratio = ((local_y - grab_offset_y - geom.track_top) / movable_h).clamp(0.0, 1.0);
    Some(ratio * max_scroll_y)
}

/// トラック余白クリック時につまみ中央をクリック位置へ合わせるジャンプ先 `(new_scroll_top, grab_offset_y)` を返す。
pub fn scroll_top_from_track_click(
    local_y: f32,
    geom: ThumbGeometry,
    max_scroll_y: f32,
) -> Option<(f32, f32)> {
    if !geom.thumb_height.is_finite() {
        return None;
    }
    let grab_offset_y = geom.thumb_height * 0.5;
    scroll_top_from_drag(local_y, grab_offset_y, geom, max_scroll_y)
        .map(|new_scroll_top| (new_scroll_top, grab_offset_y))
}

/// ライブチャットの新規メッセージ到着時に自動下端追従を行うべきか判定する。
/// ユーザーがドラッグまたはオートスクロール中なら `false`、`metrics` が `None`（非スクロール）なら `true`、
/// `Some(m)` なら下端からの距離が `CHAT_STICK_TO_BOTTOM_THRESHOLD_PX` 以下なら `true`。
#[cfg(test)]
pub fn should_auto_scroll_chat_to_bottom(
    metrics: Option<ScrollMetrics>,
    is_user_scrolling: bool,
) -> bool {
    if is_user_scrolling {
        return false;
    }
    match metrics {
        None => true,
        Some(m) => {
            m.max_scroll_y.is_finite()
                && m.scroll_top.is_finite()
                && (m.max_scroll_y - m.scroll_top) <= CHAT_STICK_TO_BOTTOM_THRESHOLD_PX
        }
    }
}

/// アンカー Y 座標と現在カーソル Y 座標からオートスクロール速度（論理 px / 秒）を算出する。
/// 非有限値または不感帯（`|cursor_y - anchor_y| <= AUTOSCROLL_DEADZONE_PX`）内は `0.0`。
pub fn autoscroll_velocity_px_per_sec(anchor_y: f32, cursor_y: f32) -> f32 {
    if !anchor_y.is_finite() || !cursor_y.is_finite() {
        return 0.0;
    }
    let delta = cursor_y - anchor_y;
    if !delta.is_finite() || delta.abs() <= AUTOSCROLL_DEADZONE_PX {
        return 0.0;
    }
    let d = delta.abs() - AUTOSCROLL_DEADZONE_PX;
    let speed = (0.35 * d * d + 28.0 * d).min(AUTOSCROLL_MAX_SPEED_PX_PER_SEC);
    delta.signum() * speed
}

/// 1 フレーム分のオートスクロール進行先 `scroll_top` を返す。
/// 非有限値、`max_scroll_y <= 0.0`、不感帯内や上下端到達で移動量が `0.01 px` 未満なら `None` を返し、
/// 呼び出し側で次フレーム予約を停止させる。
pub fn advance_scroll_top(
    scroll_top: f32,
    max_scroll_y: f32,
    velocity_px_per_sec: f32,
    dt_sec: f32,
) -> Option<f32> {
    if !scroll_top.is_finite()
        || !max_scroll_y.is_finite()
        || !velocity_px_per_sec.is_finite()
        || !dt_sec.is_finite()
        || max_scroll_y <= 0.0
    {
        return None;
    }
    let dt = dt_sec.clamp(0.0, AUTOSCROLL_MAX_DT_SEC);
    let current = scroll_top.clamp(0.0, max_scroll_y);
    let next = (current + velocity_px_per_sec * dt).clamp(0.0, max_scroll_y);
    if !next.is_finite() || (next - current).abs() < 0.01 {
        return None;
    }
    Some(next)
}

/// 中ボタン解放時にホールド終了（`true`）か短押しトグル継続（`false`）かを判定する。
pub fn should_end_autoscroll_on_middle_release(elapsed_ms: u64, max_drag_distance_px: f32) -> bool {
    elapsed_ms >= AUTOSCROLL_HOLD_DURATION_MS
        || (max_drag_distance_px.is_finite()
            && max_drag_distance_px >= AUTOSCROLL_HOLD_DRAG_THRESHOLD_PX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sb_01_scroll_metrics_normalizes_gpui_negative_offset_and_guards_boundaries() {
        // 正常正規化: offset_y は負値 -> scroll_top は正値へ反転・クランプ
        let m = ScrollMetrics::from_gpui(400.0, -125.0, 1000.0).expect("valid metrics");
        assert_eq!(m.viewport_h, 400.0);
        assert_eq!(m.max_scroll_y, 1000.0);
        assert_eq!(m.scroll_top, 125.0);

        // クランプ（正値 offset や超過負値 offset）
        let top = ScrollMetrics::from_gpui(400.0, 50.0, 1000.0).expect("clamped top");
        assert_eq!(top.scroll_top, 0.0);
        let bottom = ScrollMetrics::from_gpui(400.0, -5000.0, 1000.0).expect("clamped bottom");
        assert_eq!(bottom.scroll_top, 1000.0);

        // max_offset_y <= MIN_SCROLLABLE_DELTA_PX (0.5) や viewport_h <= 0.0 は None
        assert_eq!(ScrollMetrics::from_gpui(400.0, 0.0, 0.5), None);
        assert_eq!(ScrollMetrics::from_gpui(400.0, 0.0, 0.0), None);
        assert_eq!(ScrollMetrics::from_gpui(400.0, 0.0, -10.0), None);
        assert_eq!(ScrollMetrics::from_gpui(0.0, 0.0, 100.0), None);
        assert_eq!(ScrollMetrics::from_gpui(-10.0, 0.0, 100.0), None);

        // 0.5 を超えれば有効
        assert!(ScrollMetrics::from_gpui(400.0, 0.0, 0.51).is_some());

        // 非有限値はすべて None
        assert_eq!(ScrollMetrics::from_gpui(f32::NAN, 0.0, 100.0), None);
        assert_eq!(ScrollMetrics::from_gpui(400.0, f32::INFINITY, 100.0), None);
        assert_eq!(
            ScrollMetrics::from_gpui(400.0, 0.0, f32::NEG_INFINITY),
            None
        );
    }

    #[test]
    fn sb_02_thumb_geometry_handles_thousands_of_rows_and_tiny_viewports() {
        // 極小領域: track_height = viewport_h - 4.0 <= 24.0 (viewport_h <= 28.0) -> None
        let tiny_exact = ScrollMetrics::from_gpui(28.0, 0.0, 500.0).expect("metrics");
        assert_eq!(compute_thumb_geometry(tiny_exact), None);
        let tiny_small = ScrollMetrics::from_gpui(20.0, 0.0, 500.0).expect("metrics");
        assert_eq!(compute_thumb_geometry(tiny_small), None);

        // 28.1 px なら track_height = 24.1 > 24.0、巨大リストで thumb_height = 24.0、movable_h = 0.1 > 0
        let barely_ok = ScrollMetrics::from_gpui(28.1, -250.0, 500.0).expect("metrics");
        let geom_ok = compute_thumb_geometry(barely_ok).expect("barely ok");
        assert!((geom_ok.thumb_height - MIN_THUMB_HEIGHT_PX).abs() < 1e-4);

        // 数千行リスト（max_scroll_y = 200_000 px）でも MIN_THUMB_HEIGHT_PX にクランプされる
        let huge = ScrollMetrics::from_gpui(600.0, -100_000.0, 200_000.0).expect("huge");
        let g = compute_thumb_geometry(huge).expect("huge geom");
        assert_eq!(g.track_top, SCROLLBAR_TRACK_PADDING_Y_PX);
        assert_eq!(g.track_height, 596.0);
        assert_eq!(g.thumb_height, MIN_THUMB_HEIGHT_PX);
        let expected_mid = 2.0 + (596.0 - 24.0) * 0.5;
        assert!((g.thumb_top - expected_mid).abs() < 1e-3);

        // 非有限フィールド防御
        assert_eq!(
            compute_thumb_geometry(ScrollMetrics {
                viewport_h: f32::NAN,
                max_scroll_y: 100.0,
                scroll_top: 0.0,
            }),
            None
        );
    }

    #[test]
    fn sb_03_thumb_contains_y_is_closed_interval_and_rejects_non_finite() {
        let g = ThumbGeometry {
            track_top: 2.0,
            track_height: 396.0,
            thumb_top: 50.0,
            thumb_height: 40.0,
        };
        assert!(!g.contains_y(49.999));
        assert!(g.contains_y(50.0));
        assert!(g.contains_y(70.0));
        assert!(g.contains_y(90.0));
        assert!(!g.contains_y(90.001));
        assert!(!g.contains_y(f32::NAN));
        assert!(!g.contains_y(f32::INFINITY));
        assert!(!g.contains_y(f32::NEG_INFINITY));
    }

    #[test]
    fn sb_04_drag_preserves_grab_offset_and_track_click_centers_thumb() {
        let m = ScrollMetrics::from_gpui(504.0, -250.0, 1000.0).expect("m");
        let g = compute_thumb_geometry(m).expect("g");
        // つまみ下端付近（grab_offset = thumb_height - 2.0）を把持したまま動かさなければ scroll_top 不変
        let grab = g.thumb_height - 2.0;
        let current_y = g.thumb_top + grab;
        let unchanged = scroll_top_from_drag(current_y, grab, g, m.max_scroll_y).expect("drag");
        assert!((unchanged - 250.0).abs() < 1e-3);

        // 上端外へドラッグしても 0.0、下端外へドラッグしても max_scroll_y にクランプ
        assert_eq!(
            scroll_top_from_drag(-500.0, grab, g, m.max_scroll_y),
            Some(0.0)
        );
        assert_eq!(
            scroll_top_from_drag(5000.0, grab, g, m.max_scroll_y),
            Some(1000.0)
        );

        // トラック中央クリックは中央（500.0）へジャンプし、grab_offset_y = thumb_height * 0.5 を返す
        let track_mid_y = g.track_top + g.track_height * 0.5;
        let (jump_top, jump_grab) =
            scroll_top_from_track_click(track_mid_y, g, m.max_scroll_y).expect("click");
        assert!((jump_top - 500.0).abs() < 1e-3);
        assert!((jump_grab - g.thumb_height * 0.5).abs() < 1e-5);

        // 非有限値・movable_h == 0 防御
        assert_eq!(
            scroll_top_from_drag(f32::NAN, grab, g, m.max_scroll_y),
            None
        );
        assert_eq!(
            scroll_top_from_drag(
                100.0,
                10.0,
                ThumbGeometry {
                    track_top: 2.0,
                    track_height: 24.0,
                    thumb_top: 2.0,
                    thumb_height: 24.0,
                },
                100.0
            ),
            None
        );
    }

    #[test]
    fn sb_05_chat_auto_scroll_guard_threshold_and_user_override() {
        // 非スクロール（None）: 操作中でなければ追従、操作中なら抑止
        assert!(should_auto_scroll_chat_to_bottom(None, false));
        assert!(!should_auto_scroll_chat_to_bottom(None, true));

        // 下端から 24.0 px ちょうど -> 追従、24.01 px -> 抑止
        let at_threshold = ScrollMetrics::from_gpui(320.0, -(500.0 - 24.0), 500.0);
        assert!(should_auto_scroll_chat_to_bottom(at_threshold, false));
        assert!(!should_auto_scroll_chat_to_bottom(at_threshold, true));

        let above_threshold = ScrollMetrics::from_gpui(320.0, -(500.0 - 24.01), 500.0);
        assert!(!should_auto_scroll_chat_to_bottom(above_threshold, false));

        // 下端ぴったり（distance = 0）でもドラッグ／オートスクロール中なら抑止
        let at_bottom = ScrollMetrics::from_gpui(320.0, -500.0, 500.0);
        assert!(should_auto_scroll_chat_to_bottom(at_bottom, false));
        assert!(!should_auto_scroll_chat_to_bottom(at_bottom, true));
    }

    #[test]
    fn as_01_autoscroll_velocity_deadzone_symmetry_and_clamp() {
        // 不感帯（<= 12 px）は 0.0
        assert_eq!(autoscroll_velocity_px_per_sec(300.0, 300.0), 0.0);
        assert_eq!(autoscroll_velocity_px_per_sec(300.0, 312.0), 0.0);
        assert_eq!(autoscroll_velocity_px_per_sec(300.0, 288.0), 0.0);

        // 不感帯を超えると上下対称に速度発生
        let down = autoscroll_velocity_px_per_sec(300.0, 332.0); // d = 20
        let up = autoscroll_velocity_px_per_sec(300.0, 268.0); // d = 20
        let expected = 0.35 * 20.0 * 20.0 + 28.0 * 20.0;
        assert!((down - expected).abs() < 1e-3);
        assert!((up + expected).abs() < 1e-3);

        // 最大速度クランプ
        assert_eq!(
            autoscroll_velocity_px_per_sec(300.0, 10_000.0),
            AUTOSCROLL_MAX_SPEED_PX_PER_SEC
        );
        assert_eq!(
            autoscroll_velocity_px_per_sec(300.0, -10_000.0),
            -AUTOSCROLL_MAX_SPEED_PX_PER_SEC
        );

        // 非有限値は 0.0
        assert_eq!(autoscroll_velocity_px_per_sec(f32::NAN, 350.0), 0.0);
        assert_eq!(autoscroll_velocity_px_per_sec(300.0, f32::INFINITY), 0.0);
    }

    #[test]
    fn as_02_advance_scroll_top_stops_at_edges_and_caps_dt_spike() {
        // 通常進行
        let next = advance_scroll_top(100.0, 1000.0, 600.0, 1.0 / 60.0).expect("advance");
        assert!((next - 110.0).abs() < 1e-3);

        // dt スパイク（10 秒）は AUTOSCROLL_MAX_DT_SEC (0.05 秒) でキャップ
        let capped = advance_scroll_top(100.0, 1000.0, 1000.0, 10.0).expect("capped");
        assert!((capped - 150.0).abs() < 1e-3);

        // 上端到達でさらに上方向 -> None（フレーム予約停止）
        assert_eq!(advance_scroll_top(0.0, 1000.0, -500.0, 0.016), None);
        // 下端到達でさらに下方向 -> None（フレーム予約停止）
        assert_eq!(advance_scroll_top(1000.0, 1000.0, 500.0, 0.016), None);
        // 速度 0 -> None
        assert_eq!(advance_scroll_top(500.0, 1000.0, 0.0, 0.016), None);
        // 非有限値 / max_scroll_y <= 0 -> None
        assert_eq!(advance_scroll_top(f32::NAN, 1000.0, 500.0, 0.016), None);
        assert_eq!(advance_scroll_top(0.0, 0.0, 500.0, 0.016), None);
    }

    #[test]
    fn as_03_middle_release_hold_vs_toggle_boundaries() {
        // 220 ms 未満かつ 8 px 未満 -> トグル継続 (false)
        assert!(!should_end_autoscroll_on_middle_release(0, 0.0));
        assert!(!should_end_autoscroll_on_middle_release(219, 7.99));

        // 220 ms 以上 -> ホールド終了 (true)
        assert!(should_end_autoscroll_on_middle_release(220, 0.0));
        assert!(should_end_autoscroll_on_middle_release(500, 1.0));

        // 8 px 以上 -> ホールド終了 (true)
        assert!(should_end_autoscroll_on_middle_release(10, 8.0));
        assert!(should_end_autoscroll_on_middle_release(50, 25.0));

        // 非有限距離は false 扱い（時間で判定）
        assert!(!should_end_autoscroll_on_middle_release(100, f32::NAN));
        assert!(should_end_autoscroll_on_middle_release(220, f32::NAN));
    }
}
