//! 自前シークバーの位置換算・キーボード操作・SponsorBlock 区間帯計算の純粋ロジック（FR-36、仕様決定 BI）。

use serde::Deserialize;

/// キーボード左右 1 ノッチの移動量（秒）。
pub const ARROW_STEP_SEC: f64 = 5.0;

/// `sponsor://segments` イベントから受け取る 1 区間分（所有型）。
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorSegment {
    pub category: String,
    pub start: f64,
    pub end: f64,
    pub action: String,
}

/// シークバー上の区間帯（左端 % と幅 %）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentBand {
    pub left_pct: f64,
    pub width_pct: f64,
}

/// 0.0〜1.0 へクランプする（NaN / 無限大は 0.0）。
pub fn clamp_ratio(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    v.clamp(0.0, 1.0)
}

/// 再生位置からバー上の割合（0.0〜1.0）を返す。
pub fn ratio_for_position(position: f64, duration: f64) -> f64 {
    if duration <= 0.0 || !duration.is_finite() {
        return 0.0;
    }
    clamp_ratio(position / duration)
}

/// ポインタ X 座標からトラック上の割合（0.0〜1.0）を返す。
pub fn ratio_from_pointer_x(client_x: f64, track_left: f64, track_width: f64) -> f64 {
    if track_width <= 0.0 || !track_width.is_finite() {
        return 0.0;
    }
    clamp_ratio((client_x - track_left) / track_width)
}

/// 割合から再生位置（秒）を返す。
pub fn position_for_ratio(ratio: f64, duration: f64) -> f64 {
    if duration <= 0.0 || !duration.is_finite() {
        return 0.0;
    }
    clamp_ratio(ratio) * duration
}

/// キー操作に対応するシーク先（秒）を返す。非対応キーや duration 不明時は `None`。
pub fn seek_target_for_key(key: &str, position: f64, duration: f64) -> Option<f64> {
    if duration <= 0.0 || !duration.is_finite() || !position.is_finite() {
        return None;
    }
    let pos = position.clamp(0.0, duration);
    match key {
        "left" | "ArrowLeft" => Some((pos - ARROW_STEP_SEC).max(0.0)),
        "right" | "ArrowRight" => Some((pos + ARROW_STEP_SEC).min(duration)),
        "home" | "Home" => Some(0.0),
        "end" | "End" => Some(duration),
        _ => None,
    }
}

/// 区間のバー上の帯（左端 % と幅 %）を返す。
pub fn segment_band(start: f64, end: f64, duration: f64) -> Option<SegmentBand> {
    if duration <= 0.0
        || !duration.is_finite()
        || !start.is_finite()
        || !end.is_finite()
        || end <= start
    {
        return None;
    }
    let s = start.clamp(0.0, duration);
    let e = end.clamp(0.0, duration);
    if e <= s {
        return None;
    }
    Some(SegmentBand {
        left_pct: (s / duration) * 100.0,
        width_pct: ((e - s) / duration) * 100.0,
    })
}

/// 表示対象の区間だけを残す（`action == "off"` は除外）。
pub fn visible_segments(segments: &[SponsorSegment]) -> Vec<&SponsorSegment> {
    segments.iter().filter(|s| s.action != "off").collect()
}

/// 指定再生秒数に重なる最初の表示対象 SponsorBlock 区間を返す（ツールチップ用）。
pub fn segment_at_position(segments: &[SponsorSegment], pos_sec: f64) -> Option<&SponsorSegment> {
    segments
        .iter()
        .find(|s| s.action != "off" && pos_sec >= s.start && pos_sec <= s.end)
}

/// SponsorBlock カテゴリ別の表示色（RGB hex）。
pub fn sponsor_category_color(category: &str) -> u32 {
    match category {
        "sponsor" => 0x00d400,
        "selfpromo" => 0xffff00,
        "interaction" => 0xcc00ff,
        "intro" => 0x00ffff,
        "outro" => 0x0202ed,
        "preview" => 0x008fd6,
        "music_offtopic" => 0xff9900,
        "filler" => 0x7300ff,
        _ => 0x22c55e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SB-01: ポインタ換算・クランプ・割合⇔秒変換の境界値。
    #[test]
    fn sb_01_pointer_and_position_math() {
        assert_eq!(clamp_ratio(f64::NAN), 0.0);
        assert_eq!(clamp_ratio(-0.5), 0.0);
        assert_eq!(clamp_ratio(1.5), 1.0);
        assert_eq!(ratio_from_pointer_x(50.0, 100.0, 200.0), 0.0);
        assert_eq!(ratio_from_pointer_x(200.0, 100.0, 200.0), 0.5);
        assert_eq!(ratio_from_pointer_x(400.0, 100.0, 200.0), 1.0);
        assert_eq!(position_for_ratio(0.25, 120.0), 30.0);
        assert_eq!(ratio_for_position(30.0, 0.0), 0.0);
    }

    /// SB-02: キーボード左右 5s・Home・End シーク。
    #[test]
    fn sb_02_keyboard_seek() {
        assert_eq!(seek_target_for_key("left", 3.0, 100.0), Some(0.0));
        assert_eq!(seek_target_for_key("ArrowLeft", 12.0, 100.0), Some(7.0));
        assert_eq!(seek_target_for_key("right", 97.0, 100.0), Some(100.0));
        assert_eq!(seek_target_for_key("Home", 50.0, 100.0), Some(0.0));
        assert_eq!(seek_target_for_key("End", 50.0, 100.0), Some(100.0));
        assert_eq!(seek_target_for_key("a", 50.0, 100.0), None);
        assert_eq!(seek_target_for_key("right", 10.0, 0.0), None);
        // 非有限 position は拒否し、範囲外 position は [0.0, duration] へクランプしてから加算減算する
        assert_eq!(seek_target_for_key("left", f64::NAN, 100.0), None);
        assert_eq!(seek_target_for_key("right", f64::INFINITY, 100.0), None);
        assert_eq!(seek_target_for_key("home", f64::NEG_INFINITY, 100.0), None);
        assert_eq!(seek_target_for_key("right", -50.0, 100.0), Some(5.0));
        assert_eq!(seek_target_for_key("left", 150.0, 100.0), Some(95.0));
    }

    /// SB-03: SponsorBlock 区間帯クランプと off 除外・ホバー判定。
    #[test]
    fn sb_03_sponsor_bands_and_visibility() {
        let band = segment_band(-5.0, 25.0, 100.0).unwrap();
        assert_eq!(band.left_pct, 0.0);
        assert_eq!(band.width_pct, 25.0);
        assert!(segment_band(20.0, 10.0, 100.0).is_none());
        assert!(segment_band(f64::NAN, 20.0, 100.0).is_none());
        assert!(segment_band(10.0, f64::NAN, 100.0).is_none());
        assert!(segment_band(10.0, f64::INFINITY, 100.0).is_none());

        let segs = vec![
            SponsorSegment {
                category: "sponsor".into(),
                start: 10.0,
                end: 20.0,
                action: "skip".into(),
            },
            SponsorSegment {
                category: "intro".into(),
                start: 0.0,
                end: 5.0,
                action: "off".into(),
            },
        ];
        let vis = visible_segments(&segs);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].category, "sponsor");
        assert!(segment_at_position(&segs, 2.0).is_none());
        assert_eq!(
            segment_at_position(&segs, 15.0).unwrap().category,
            "sponsor"
        );
    }
}
