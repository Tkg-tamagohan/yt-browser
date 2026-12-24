use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

use crate::model::AudioSpec;

/// 音声コールバック間隔の内挿上限（秒）。
/// WASAPI 既定周期（10ms〜20ms）の階段更新を滑らかに補間しつつ、
/// アンダーランや出力停止時に映像クロックが独走するのを防ぐ。
pub(crate) const MAX_CLOCK_INTERPOLATION_SECONDS: f64 = 0.025;

/// 実際に音声フレームを消費した量を基準にするマスタークロック。
#[derive(Debug)]
pub struct AudioClock {
    spec: AudioSpec,
    base_seconds: f64,
    consumed_frames: AtomicU64,
    discontinuity_offset_ns: AtomicI64,
    origin: Instant,
    /// 最後に `advance` が呼ばれた時刻の `origin` からの経過ナノ秒（0 は未設定・補間無効）。
    last_advance_ns: AtomicU64,
}

impl AudioClock {
    pub fn new(spec: AudioSpec, base_seconds: f64) -> Self {
        Self {
            spec,
            base_seconds,
            consumed_frames: AtomicU64::new(0),
            discontinuity_offset_ns: AtomicI64::new(0),
            origin: Instant::now(),
            last_advance_ns: AtomicU64::new(0),
        }
    }

    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::SeqCst)
    }

    pub fn discontinuity_offset_ns(&self) -> i64 {
        self.discontinuity_offset_ns.load(Ordering::SeqCst)
    }

    pub fn advance(&self, frames: u64) -> u64 {
        self.advance_with_offset(frames, 0)
    }

    /// 消費フレーム数と消費境界で到達した不連続補正ナノ秒を同一更新区間で反映する。
    pub fn advance_with_offset(&self, frames: u64, offset_ns: i64) -> u64 {
        if frames == 0 && offset_ns == 0 {
            return self.consumed_frames();
        }
        // 読取側が「更新後の consumed_frames / offset_ns + 更新前の last_advance_ns」を
        // 同時観測して +1 コールバック分跳ねるのを防ぐため、更新区間だけ 0 へ倒す。
        self.last_advance_ns.store(0, Ordering::Release);
        if offset_ns != 0 {
            self.discontinuity_offset_ns
                .fetch_add(offset_ns, Ordering::SeqCst);
        }
        let updated = if frames > 0 {
            self.consumed_frames.fetch_add(frames, Ordering::SeqCst) + frames
        } else {
            self.consumed_frames.load(Ordering::SeqCst)
        };
        let now_ns = self.elapsed_origin_ns().max(1);
        self.last_advance_ns.store(now_ns, Ordering::Release);
        updated
    }

    pub fn advance_up_to(&self, frames: u64, total_frames: u64) -> u64 {
        let current = self.consumed_frames();
        let remaining = total_frames.saturating_sub(current);
        let advance_by = remaining.min(frames);
        if advance_by == 0 {
            current
        } else {
            self.advance(advance_by)
        }
    }

    /// 一時停止・再開・シーク・倍速切替時にコールバック間補間アンカーをリセットする。
    pub fn reset_interpolation(&self) {
        self.last_advance_ns.store(0, Ordering::Release);
    }

    /// 絶対位置へシークする。PCM 配列の index と同じ絶対サンプル位置として保持する。
    pub fn seek_to(&self, seconds: f64, total_frames: u64) -> u64 {
        let frame = if seconds.is_finite() && seconds > 0.0 {
            (seconds * f64::from(self.spec.sample_rate)) as u64
        } else {
            0
        };
        let frame = frame.min(total_frames);
        self.discontinuity_offset_ns.store(0, Ordering::SeqCst);
        self.consumed_frames.store(frame, Ordering::SeqCst);
        self.reset_interpolation();
        frame
    }

    pub fn position_seconds(&self, duration: f64) -> f64 {
        let offset_ns = self.discontinuity_offset_ns();
        let position = self.base_seconds
            + self.consumed_frames() as f64 / f64::from(self.spec.sample_rate)
            + offset_ns as f64 * 1e-9;
        if duration > 0.0 {
            position.min(duration)
        } else {
            position
        }
    }

    /// 映像フレームペーシング向けに、直近の音声コールバックからの経過時間を
    /// 上限付き（最大 25ms）で内挿した再生位置を返す。
    /// 一時停止中・シーク中・EOF・非正速時は確定済みサンプル位置をそのまま返す。
    pub fn interpolated_position_seconds(
        &self,
        duration: f64,
        paused: bool,
        seeking: bool,
        eof: bool,
        speed: f64,
    ) -> f64 {
        self.interpolated_position_at_ns(
            self.elapsed_origin_ns(),
            duration,
            paused,
            seeking,
            eof,
            speed,
        )
    }

    fn interpolated_position_at_ns(
        &self,
        now_ns: u64,
        duration: f64,
        paused: bool,
        seeking: bool,
        eof: bool,
        speed: f64,
    ) -> f64 {
        if paused || seeking || eof || !speed.is_finite() || speed <= 0.0 {
            return self.position_seconds(duration);
        }
        let last_ns_before = self.last_advance_ns.load(Ordering::Acquire);
        let offset_ns = self.discontinuity_offset_ns.load(Ordering::SeqCst);
        let frames = self.consumed_frames.load(Ordering::SeqCst);
        let last_ns_after = self.last_advance_ns.load(Ordering::Acquire);
        let base_position = self.base_seconds
            + frames as f64 / f64::from(self.spec.sample_rate)
            + offset_ns as f64 * 1e-9;
        let clamped_base = if duration > 0.0 {
            base_position.min(duration)
        } else {
            base_position
        };
        if last_ns_before == 0 || last_ns_before != last_ns_after {
            return clamped_base;
        }
        let delta_seconds = now_ns.saturating_sub(last_ns_before) as f64 * 1e-9;
        let extrapolated = delta_seconds.min(MAX_CLOCK_INTERPOLATION_SECONDS) * speed;
        let position = base_position + extrapolated;
        if duration > 0.0 {
            position.min(duration)
        } else {
            position
        }
    }

    fn elapsed_origin_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_advances_by_consumed_frames() {
        let clock = AudioClock::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            2.0,
        );
        assert_eq!(clock.advance(48_000), 48_000);
        assert_eq!(clock.advance_up_to(100, 48_000), 48_000);
        assert_eq!(clock.position_seconds(4.0), 3.0);
    }

    #[test]
    fn v42_pace_002_interpolated_position_is_bounded_and_resets_on_pause_seek() {
        let clock = AudioClock::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            1.0,
        );
        // advance 前は補間無効で確定位置を返す
        assert_eq!(
            clock.interpolated_position_at_ns(10_000_000, 10.0, false, false, false, 1.0),
            1.0
        );

        clock.advance(48_000);
        let anchor_ns = clock.last_advance_ns.load(Ordering::Acquire);
        assert!(anchor_ns >= 1);

        // 5ms 経過時は +0.005s 滑らかに内挿される
        let p5 = clock.interpolated_position_at_ns(
            anchor_ns + 5_000_000,
            10.0,
            false,
            false,
            false,
            1.0,
        );
        assert!((p5 - 2.005).abs() < 1e-6);

        // 100ms 経過（アンダーラン想定）でも 25ms * speed でクランプされる
        let p100 = clock.interpolated_position_at_ns(
            anchor_ns + 100_000_000,
            10.0,
            false,
            false,
            false,
            2.0,
        );
        assert!((p100 - 2.050).abs() < 1e-6);

        // 一時停止・シーク・EOF では補間しない
        assert_eq!(
            clock.interpolated_position_at_ns(anchor_ns + 5_000_000, 10.0, true, false, false, 1.0),
            2.0
        );
        assert_eq!(
            clock.interpolated_position_at_ns(anchor_ns + 5_000_000, 10.0, false, true, false, 1.0),
            2.0
        );
        assert_eq!(
            clock.interpolated_position_at_ns(anchor_ns + 5_000_000, 10.0, false, false, true, 1.0),
            2.0
        );

        // reset_interpolation / seek_to で補間アンカーが解除される
        clock.reset_interpolation();
        assert_eq!(
            clock.interpolated_position_at_ns(
                anchor_ns + 10_000_000,
                10.0,
                false,
                false,
                false,
                1.0
            ),
            2.0
        );
        clock.advance(480);
        clock.seek_to(5.0, 480_000);
        assert_eq!(
            clock.interpolated_position_at_ns(u64::MAX, 10.0, false, false, false, 1.0),
            6.0
        );
    }

    #[test]
    fn audclk_01_advance_with_offset_adjusts_position_and_resets_on_seek() {
        let clock = AudioClock::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            1.0,
        );
        clock.advance_with_offset(48_000, 2_500_000_000);
        assert_eq!(clock.consumed_frames(), 48_000);
        assert_eq!(clock.discontinuity_offset_ns(), 2_500_000_000);
        assert!((clock.position_seconds(0.0) - 4.5).abs() < 1e-6);

        let anchor_ns = clock.last_advance_ns.load(Ordering::Acquire);
        let interp = clock.interpolated_position_at_ns(
            anchor_ns + 10_000_000,
            0.0,
            false,
            false,
            false,
            1.0,
        );
        assert!((interp - 4.510).abs() < 1e-6);

        clock.seek_to(3.0, 480_000);
        assert_eq!(clock.discontinuity_offset_ns(), 0);
        assert!((clock.position_seconds(0.0) - 4.0).abs() < 1e-6);
    }
}
