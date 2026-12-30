use std::collections::VecDeque;

use super::frame::{TimedYuv420Frame, Yuv420Frame};

/// 字幕トラックの選択状態（mpv の `sid` プロパティ相当）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidSelection {
    Auto,
    No,
    Track(u64),
}

/// 窓オーバーレイ UI の表示言語。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OverlayLang {
    #[default]
    Ja,
    En,
}

impl OverlayLang {
    /// IPC で受け取る言語コードを厳格に解釈する（未知値・不正値は `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ja" => Some(Self::Ja),
            "en" => Some(Self::En),
            _ => None,
        }
    }
}

/// 窓オーバーレイ描画用の軽量音声出力デバイス情報。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OverlayAudioDevice {
    pub name: String,
    pub description: String,
}

/// 窓オーバーレイ描画用の解決済み画質プリセット情報。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OverlayQualityOption {
    pub format: String,
    pub label: String,
    pub selected: bool,
}

/// 窓オーバーレイ描画用の解決済み SponsorBlock 区間情報（Issue #747）。
#[derive(Debug, Clone)]
pub struct OverlaySponsorSegment {
    pub start: f64,
    pub end: f64,
    pub color_rgb: u32,
    pub label: String,
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

impl PartialEq for OverlaySponsorSegment {
    fn eq(&self, other: &Self) -> bool {
        canonical_f64_bits(self.start) == canonical_f64_bits(other.start)
            && canonical_f64_bits(self.end) == canonical_f64_bits(other.end)
            && self.color_rgb == other.color_rgb
            && self.label == other.label
    }
}

impl Eq for OverlaySponsorSegment {}

impl std::hash::Hash for OverlaySponsorSegment {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        canonical_f64_bits(self.start).hash(state);
        canonical_f64_bits(self.end).hash(state);
        self.color_rgb.hash(state);
        self.label.hash(state);
    }
}

/// 窓オーバーレイ表示用のループモード。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OverlayLoopMode {
    #[default]
    None,
    All,
    One,
}

impl OverlayLoopMode {
    /// IPC で受け取るループモード識別子を厳格に解釈する（未知値・不正値は `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "all" => Some(Self::All),
            "one" => Some(Self::One),
            _ => None,
        }
    }
}

/// 窓オーバーレイ描画用の軽量字幕トラック情報。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OverlaySubTrack {
    pub id: u64,
    pub language: String,
    pub automatic: bool,
}

impl SidSelection {
    /// CLI 引数 `--sid=` の値を解釈する（`"no"` / `"auto"` / 正整数トラック ID）。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "no" => Some(Self::No),
            "auto" => Some(Self::Auto),
            _ => value
                .parse::<u64>()
                .ok()
                .filter(|&id| id > 0)
                .map(Self::Track),
        }
    }
}

/// 音声スレッドと IPC 制御が共有する再生制御状態。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackControl {
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    pub stop: bool,
    pub speed: f64,
    /// 出力デバイス切替でストリームだけを再構築するための世代。
    /// 再生停止を意味しないため、音声 decode と AudioClock は継続する。
    pub output_epoch: u64,
}

impl PlaybackControl {
    pub fn new(paused: bool, volume: f64) -> Self {
        Self {
            paused,
            volume,
            muted: false,
            stop: false,
            speed: 1.0,
            output_epoch: 0,
        }
    }
}

/// 逆コマ送り用の復号済み映像フレームキャッシュ。
/// 枚数ではなく総バイト数で上限を管理し、超過時は最も古いフレームから捨てる。
pub struct FrameCache {
    frames: VecDeque<TimedYuv420Frame>,
    total_bytes: usize,
    capacity_bytes: usize,
}

impl FrameCache {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            total_bytes: 0,
            capacity_bytes,
        }
    }

    fn frame_bytes(frame: &Yuv420Frame) -> usize {
        frame.plane_bytes()
    }

    /// フレームを追加する。容量超過分は古い順に eviction する。
    /// 単体で容量を超えるフレームや GPU ゼロコピーフレーム（リング／デコーダ面を占有する）はキャッシュしない。
    pub fn push(&mut self, frame: TimedYuv420Frame) {
        if frame.frame.is_gpu_zero_copy() {
            return;
        }
        let bytes = Self::frame_bytes(&frame.frame);
        if bytes > self.capacity_bytes {
            return;
        }
        // GOP 遡及の再デコードで同じ pts のフレームが重複投入されると
        // 容量を無駄に消費して直近フレームの eviction を早めるため除外する。
        if self
            .frames
            .iter()
            .any(|existing| (existing.pts_seconds - frame.pts_seconds).abs() < 1e-6)
        {
            return;
        }
        while self.total_bytes + bytes > self.capacity_bytes {
            let Some(oldest) = self.frames.pop_front() else {
                break;
            };
            self.total_bytes -= Self::frame_bytes(&oldest.frame);
        }
        self.total_bytes += bytes;
        self.frames.push_back(frame);
    }

    /// 目標時刻以前で最も近いフレームを返す。
    /// `target + tolerance` までを許容し、pts が最大のものを選ぶ。
    pub fn lookup(&self, target: f64, tolerance: f64) -> Option<&TimedYuv420Frame> {
        let limit = target + tolerance;
        self.frames
            .iter()
            .filter(|frame| frame.pts_seconds <= limit)
            .max_by(|a, b| {
                a.pts_seconds
                    .partial_cmp(&b.pts_seconds)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    pub fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.frames.shrink_to(0);
        self.total_bytes = 0;
    }
}

/// 音声マスタークロックに追いつくために選ばれた映像フレーム。
#[derive(Debug, Clone, PartialEq)]
pub struct DueFrameSelection {
    pub frame: TimedYuv420Frame,
    pub dropped_before_present: usize,
}

/// フレーム表示期限判定の許容幅（フレーム間隔の半分、下限 1ms）。
/// `select_due_frame` と `window_wake_schedule` で同一式を共有し、
/// 60fps 再生時に起床境界と消費境界がずれてフレームが落ちるのを防ぐ。
pub fn due_frame_tolerance(frame_interval: f64) -> f64 {
    (frame_interval * 0.5).max(0.001)
}

/// 表示期限を過ぎたフレームだけを取り出し、表示しない古いフレームを落とす。
/// まだ表示時刻に達していないフレームはキューへ残す。
/// 先頭フレームは `master_seconds + tolerance` で早出し受理する一方、
/// 古い先頭フレームを破棄して後続へ進めるのは後続フレームの PTS が実際に
/// `master_seconds` へ到達済みの場合に限定し、微小遅延で未来フレームを前倒し選択して
/// 不要なフレームドロップが発生するのを防ぐ。
pub fn select_due_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    select_due_frame_with_drop_limit(queue, master_seconds, frame_interval, master_seconds)
}

/// 前進コマ送り向けに、`target_seconds ± tolerance` の範囲に目標フレームが
/// 到着済みの場合のみ最新候補まで進める。
/// まだ目標フレームがデコード済みキューへ届いていない場合はキューを消費せず `None` を返し、
/// 呼び出し側のシーク再整列へ委ねる。
pub fn select_forward_step_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    target_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    let tolerance = due_frame_tolerance(frame_interval);
    let has_target_candidate = queue.iter().any(|frame| {
        frame.pts_seconds >= target_seconds - tolerance
            && frame.pts_seconds <= target_seconds + tolerance
    });
    if !has_target_candidate {
        return None;
    }
    select_due_frame_with_drop_limit(
        queue,
        target_seconds,
        frame_interval,
        target_seconds + tolerance,
    )
}

fn select_due_frame_with_drop_limit(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
    drop_limit_seconds: f64,
) -> Option<DueFrameSelection> {
    let tolerance = due_frame_tolerance(frame_interval);
    if queue
        .front()
        .is_none_or(|frame| frame.pts_seconds > master_seconds + tolerance)
    {
        return None;
    }
    let mut selected = queue.pop_front()?;
    let mut dropped = 0_usize;
    while let Some(next) = queue.front() {
        if next.pts_seconds > drop_limit_seconds {
            break;
        }
        let Some(frame) = queue.pop_front() else {
            break;
        };
        selected = frame;
        dropped += 1;
    }
    Some(DueFrameSelection {
        frame: selected,
        dropped_before_present: dropped,
    })
}

/// A/V 同期診断ログの最短出力間隔。
pub const AV_SYNC_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// 映像遅延診断ログの開始・回復閾値（秒）。
pub const VIDEO_LAG_LOG_THRESHOLD_SECONDS: f64 = 0.25;

/// 最短間隔 `interval` でイベントログを抑制し、抑止件数を返すレート制限器。
#[derive(Debug, Clone)]
pub struct AvSyncLogRateLimiter {
    interval: std::time::Duration,
    last_logged: Option<std::time::Instant>,
    suppressed: u64,
}

impl Default for AvSyncLogRateLimiter {
    fn default() -> Self {
        Self::new(AV_SYNC_LOG_INTERVAL)
    }
}

impl AvSyncLogRateLimiter {
    pub fn new(interval: std::time::Duration) -> Self {
        Self {
            interval,
            last_logged: None,
            suppressed: 0,
        }
    }

    /// 出力可能なら前回の出力以降に抑止した件数を `Some(suppressed)` として返しリセットする。
    /// 抑制中は内部カウンタを加算して `None` を返す。
    pub fn check(&mut self, now: std::time::Instant) -> Option<u64> {
        let elapsed_ok = self
            .last_logged
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval);
        if elapsed_ok {
            self.last_logged = Some(now);
            let suppressed = self.suppressed;
            self.suppressed = 0;
            Some(suppressed)
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }

    pub fn reset(&mut self) {
        self.last_logged = None;
        self.suppressed = 0;
    }
}

/// 提示フレームの映像遅延（`master - frame.pts > 0.25 s`）と回復をレート制限付きで判定する。
#[derive(Debug, Clone, Default)]
pub struct VideoLagLogTracker {
    in_lag: bool,
    lag_limiter: AvSyncLogRateLimiter,
    recovery_limiter: AvSyncLogRateLimiter,
}

/// 映像遅延診断ログの出力イベント。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VideoLagLogEvent {
    Lag { lag_seconds: f64, suppressed: u64 },
    Recovered { lag_seconds: f64, suppressed: u64 },
}

impl VideoLagLogTracker {
    pub fn reset(&mut self) {
        self.in_lag = false;
        self.lag_limiter.reset();
        self.recovery_limiter.reset();
    }

    pub fn observe(
        &mut self,
        now: std::time::Instant,
        master_seconds: f64,
        frame_pts_seconds: f64,
    ) -> Option<VideoLagLogEvent> {
        if !master_seconds.is_finite() || !frame_pts_seconds.is_finite() {
            return None;
        }
        let lag_seconds = master_seconds - frame_pts_seconds;
        if lag_seconds > VIDEO_LAG_LOG_THRESHOLD_SECONDS {
            self.in_lag = true;
            self.lag_limiter
                .check(now)
                .map(|suppressed| VideoLagLogEvent::Lag {
                    lag_seconds,
                    suppressed,
                })
        } else if self.in_lag {
            self.in_lag = false;
            self.recovery_limiter
                .check(now)
                .map(|suppressed| VideoLagLogEvent::Recovered {
                    lag_seconds,
                    suppressed,
                })
        } else {
            None
        }
    }
}
