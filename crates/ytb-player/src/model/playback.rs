use std::collections::VecDeque;

use super::frame::{TimedYuv420Frame, Yuv420Frame};

/// 字幕トラックの選択状態（mpv の `sid` プロパティ相当）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidSelection {
    Auto,
    No,
    Track(u64),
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
