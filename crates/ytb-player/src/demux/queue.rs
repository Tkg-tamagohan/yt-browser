use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(test)]
use std::time::Duration;

use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::model::DemuxReconnectSignal;

pub(super) const PACKET_ACCOUNTING_OVERHEAD: usize = 256;

/// ライブ配信で音声・映像・デマクサが共有する遅延確定 PTS アンカー。
/// プローブ時の `stream.start_time` ではなく、最初に到達した有効パケットの raw PTS と
/// 基準マスター位置（初回 0.0 秒、再接続・再同期時は現在の master_seconds）を原子的に紐付ける。
/// リーフロックとして扱い、内部ロック保持中に他のロックを取得しない。
pub struct LivePtsAnchor {
    state: Mutex<LivePtsAnchorState>,
}

type LiveMasterClockReader = Arc<dyn Fn() -> f64 + Send + Sync>;

struct LivePtsAnchorState {
    epoch: u64,
    last_jump_id: u64,
    base_master_seconds: f64,
    anchor_raw_pts: Option<f64>,
    last_master_seconds: f64,
    pending_audio_jump_ns: Option<Arc<AtomicI64>>,
    live_master_reader: Option<LiveMasterClockReader>,
}

impl LivePtsAnchor {
    pub fn new(initial_master_seconds: f64) -> Self {
        let base = if initial_master_seconds.is_finite() && initial_master_seconds > 0.0 {
            initial_master_seconds
        } else {
            0.0
        };
        Self {
            state: Mutex::new(LivePtsAnchorState {
                epoch: 0,
                last_jump_id: 0,
                base_master_seconds: base,
                anchor_raw_pts: None,
                last_master_seconds: base,
                pending_audio_jump_ns: None,
                live_master_reader: None,
            }),
        }
    }

    /// ロックレスな音声マスター時刻リーダーを接続し、定期更新遅延（最大 100ms）に依存せず
    /// 消費境界ジャンプ直後の最新マスター時刻を参照できるようにする。
    pub fn attach_master_clock_reader(&self, reader: LiveMasterClockReader) {
        let mut state = crate::sync::lock_or_recover(&self.state);
        state.live_master_reader = Some(reader);
    }

    /// 音声側 `SpscClockJumpQueue` の未適用前方ギャップ残高カウンタを共有する。
    /// 同一の前方スキップに対する `AudioClock` 加算と映像側再アンカーの二重補正を抑止する。
    pub fn attach_pending_audio_jump_ns(&self, pending_ns: Arc<AtomicI64>) {
        let mut state = crate::sync::lock_or_recover(&self.state);
        state.pending_audio_jump_ns = Some(pending_ns);
    }

    pub fn pending_audio_jump_seconds(&self) -> f64 {
        let state = crate::sync::lock_or_recover(&self.state);
        state
            .pending_audio_jump_ns
            .as_ref()
            .map_or(0.0, |ns| ns.load(Ordering::Acquire).max(0) as f64 * 1e-9)
    }

    pub fn update_master_seconds(&self, master_seconds: f64) {
        if !master_seconds.is_finite() || master_seconds < 0.0 {
            return;
        }
        let mut state = crate::sync::lock_or_recover(&self.state);
        state.last_master_seconds = master_seconds;
    }

    pub fn master_seconds(&self) -> f64 {
        let (reader, fallback) = {
            let state = crate::sync::lock_or_recover(&self.state);
            (state.live_master_reader.clone(), state.last_master_seconds)
        };
        if let Some(reader) = reader {
            let live = reader();
            if live.is_finite() && live >= 0.0 {
                return live;
            }
        }
        fallback
    }

    pub fn epoch(&self) -> u64 {
        crate::sync::lock_or_recover(&self.state).epoch
    }

    /// raw PTS（秒）を現在のエポックで正規化し、`Some((epoch, normalized_seconds))` を返す。
    /// アンカー未確定であれば、このパケットの raw PTS を初回アンカーとして原子的に確定する。
    /// 非有限値（NaN / Inf）はアンカーを汚染しないよう `None` を返して拒否する。
    pub fn normalize(&self, raw_pts_seconds: f64) -> Option<(u64, f64)> {
        if !raw_pts_seconds.is_finite() {
            return None;
        }
        let mut state = crate::sync::lock_or_recover(&self.state);
        let anchor = *state.anchor_raw_pts.get_or_insert(raw_pts_seconds);
        let normalized = state.base_master_seconds + (raw_pts_seconds - anchor);
        Some((state.epoch, normalized))
    }

    /// アンカーを新規確定せずに raw PTS（秒）を現行エポックで正規化する。
    /// 未確定または非有限値の場合は `None` を返す。
    pub fn normalize_readonly(&self, raw_pts_seconds: f64) -> Option<f64> {
        if !raw_pts_seconds.is_finite() {
            return None;
        }
        let state = crate::sync::lock_or_recover(&self.state);
        let anchor = state.anchor_raw_pts?;
        Some(state.base_master_seconds + (raw_pts_seconds - anchor))
    }

    /// 再接続時など、次に到達する有効パケットの raw PTS を基準マスター位置へ再紐付けするため
    /// エポックを進めてアンカーを未確定へ戻す。
    pub fn begin_resync(&self, target_master_seconds: Option<f64>) -> u64 {
        let live_master = self.master_seconds();
        let mut state = crate::sync::lock_or_recover(&self.state);
        state.epoch = state.epoch.saturating_add(1);
        state.base_master_seconds = target_master_seconds
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(live_master);
        state.last_master_seconds = state.base_master_seconds;
        state.anchor_raw_pts = None;
        state.epoch
    }

    /// 明示的なライブエッジ復帰時に同一 `jump_id` につき 1 回だけ冪等にエポックを進め、
    /// 次パケットの raw PTS を `target_master_seconds` 基準へ再紐付けする。
    /// 同一 `jump_id` が既に適用済み、または `jump_id == 0` の場合は `(現在エポック, false)` を返す。
    pub fn begin_resync_for_jump(
        &self,
        jump_id: u64,
        target_master_seconds: Option<f64>,
    ) -> (u64, bool) {
        let mut state = crate::sync::lock_or_recover(&self.state);
        if jump_id == 0 || state.last_jump_id == jump_id {
            return (state.epoch, false);
        }
        state.last_jump_id = jump_id;
        state.epoch = state.epoch.saturating_add(1);
        state.base_master_seconds = target_master_seconds
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(state.last_master_seconds);
        state.last_master_seconds = state.base_master_seconds;
        state.anchor_raw_pts = None;
        (state.epoch, true)
    }

    /// 期待するエポックと一致している場合にのみ、現在の `last_master_seconds` を基準に
    /// 指定された `raw_pts_seconds` へ再アンカーし、`Some((new_epoch, normalized_seconds, resynced))` を返す。
    /// 既に別スレッドでエポックが進んでいた場合は、新エポックで正規化した結果を `resynced = false` で返す。
    /// 非有限値（NaN / Inf）は `None` を返して拒否する。
    pub fn resync_if_epoch(
        &self,
        expected_epoch: u64,
        raw_pts_seconds: f64,
    ) -> Option<(u64, f64, bool)> {
        if !raw_pts_seconds.is_finite() {
            return None;
        }
        let live_master = self.master_seconds();
        let mut state = crate::sync::lock_or_recover(&self.state);
        if state.epoch == expected_epoch {
            state.epoch = state.epoch.saturating_add(1);
            state.base_master_seconds = live_master;
            state.last_master_seconds = live_master;
            state.anchor_raw_pts = Some(raw_pts_seconds);
            Some((state.epoch, state.base_master_seconds, true))
        } else {
            let anchor = *state.anchor_raw_pts.get_or_insert(raw_pts_seconds);
            let normalized = state.base_master_seconds + (raw_pts_seconds - anchor);
            Some((state.epoch, normalized, false))
        }
    }
}

/// demuxer のライブ配信向け設定。
#[derive(Clone, Default)]
pub(crate) struct DemuxLiveConfig {
    pub(crate) is_live: bool,
    pub(crate) live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    pub(crate) reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
}

/// seek 後の decoder flush や EOF を decoder worker へ届ける ordered event。
pub enum DemuxEvent {
    Packet(Packet),
    Seek {
        target_seconds: f64,
        generation: u64,
        cache_leading_frames: bool,
    },
    Reconnect {
        discard_before_seconds: Option<f64>,
    },
    LiveJump {
        generation: u64,
        jump_id: u64,
        target_master_seconds: f64,
    },
    Eof,
    Error(String),
}

struct SharedPacketMemoryState {
    used: usize,
    capacity: usize,
    #[cfg(test)]
    acquire_waiters: usize,
}

pub(crate) struct SharedPacketMemory {
    state: Mutex<SharedPacketMemoryState>,
    available: Condvar,
    #[cfg(test)]
    acquire_wait_entered: Condvar,
}

impl SharedPacketMemory {
    pub(crate) fn new(capacity_bytes: usize) -> Self {
        Self {
            state: Mutex::new(SharedPacketMemoryState {
                used: 0,
                capacity: capacity_bytes.max(1),
                #[cfg(test)]
                acquire_waiters: 0,
            }),
            available: Condvar::new(),
            #[cfg(test)]
            acquire_wait_entered: Condvar::new(),
        }
    }

    fn acquire(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
        allow_if_stream_empty: bool,
        peer_overflow: Option<(&DemuxPacketStream, usize)>,
    ) -> bool {
        let mut guard = crate::sync::lock_or_recover(&self.state);
        #[cfg(test)]
        let mut counted_waiter = false;
        let acquired = loop {
            if cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire) {
                break false;
            }
            let used = guard.used;
            let capacity = guard.capacity;
            let effective_capacity = overflow_capacity.unwrap_or(capacity).max(capacity);
            if used + bytes <= effective_capacity
                || (used == 0 && bytes > effective_capacity)
                || allow_if_stream_empty
            {
                guard.used = used + bytes;
                break true;
            }
            // 高速経路のロックレス空き判定が相手側の pop 途中に非空を読んだ場合でも、
            // 待機再評価時に相手キューの空遷移を確認して追加枠へ切り替える。
            if overflow_capacity.is_none() {
                if let Some((peer, extra_cap)) = peer_overflow {
                    if peer.is_empty_atomic() {
                        let peer_effective = extra_cap.max(capacity);
                        if used + bytes <= peer_effective || (used == 0 && bytes > peer_effective) {
                            guard.used = used + bytes;
                            break true;
                        }
                    }
                }
            }
            #[cfg(test)]
            if !counted_waiter {
                guard.acquire_waiters += 1;
                counted_waiter = true;
                self.acquire_wait_entered.notify_all();
            }
            guard = crate::sync::wait_or_recover(&self.available, guard);
        };
        #[cfg(test)]
        if counted_waiter {
            guard.acquire_waiters = guard.acquire_waiters.saturating_sub(1);
            self.acquire_wait_entered.notify_all();
        }
        acquired
    }

    #[cfg(test)]
    pub(super) fn wait_until_acquire_blocked(
        &self,
        expected: usize,
        aborted: &AtomicBool,
        timeout: Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = crate::sync::lock_or_recover(&self.state);
        while guard.acquire_waiters < expected {
            if aborted.load(Ordering::Acquire) {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let wait_for = remaining.min(Duration::from_millis(50));
            let (next_guard, _) =
                crate::sync::wait_timeout_or_recover(&self.acquire_wait_entered, guard, wait_for);
            guard = next_guard;
        }
        true
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        {
            let mut guard = crate::sync::lock_or_recover(&self.state);
            guard.used = guard.used.saturating_sub(bytes);
        }
        self.available.notify_all();
    }

    pub(crate) fn wake(&self) {
        // cancel/interrupt 更新と Condvar 待機突入の間の Lost-Wakeup を防ぐ Mutex バリア。
        let _guard = crate::sync::lock_or_recover(&self.state);
        drop(_guard);
        self.available.notify_all();
    }
}

pub(super) struct PacketQueueInner {
    pub(super) events: VecDeque<(DemuxEvent, usize)>,
    pub(super) used_bytes: usize,
    closed: bool,
    #[cfg(test)]
    stream_budget_waiters: usize,
}

/// 1 ストリーム分の ordered packet queue。制御 event は bytes 上限の対象外。
pub struct DemuxPacketStream {
    pub(super) inner: Mutex<PacketQueueInner>,
    /// `inner.events.is_empty()` のロックレス参照用ミラー。全変更経路で `inner` 保持中に `Release` 更新する。
    empty: AtomicBool,
    memory: Arc<SharedPacketMemory>,
    pub(super) stream_capacity_bytes: Option<usize>,
    woke: Condvar,
    space_available: Condvar,
    #[cfg(test)]
    budget_wait_entered: Condvar,
}

impl DemuxPacketStream {
    pub(super) fn new(
        memory: Arc<SharedPacketMemory>,
        stream_capacity_bytes: Option<usize>,
    ) -> Self {
        Self {
            inner: Mutex::new(PacketQueueInner {
                events: VecDeque::new(),
                used_bytes: 0,
                closed: false,
                #[cfg(test)]
                stream_budget_waiters: 0,
            }),
            empty: AtomicBool::new(true),
            memory,
            stream_capacity_bytes: stream_capacity_bytes.map(|limit| limit.max(1)),
            woke: Condvar::new(),
            space_available: Condvar::new(),
            #[cfg(test)]
            budget_wait_entered: Condvar::new(),
        }
    }

    /// ストリーム単位の予算を待機し、通過時は同一 `inner` ロック内で空状態（`used_bytes == 0`）を返す。
    /// 中断・キャンセル・クローズ時は `None` を返す。
    pub(super) fn wait_stream_budget_and_check_empty(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        ignore_stream_limit: bool,
    ) -> Option<bool> {
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        let limit = (!ignore_stream_limit)
            .then_some(self.stream_capacity_bytes)
            .flatten();
        let Some(limit) = limit else {
            return Some(inner.used_bytes == 0);
        };
        #[cfg(test)]
        let mut counted_waiter = false;
        let result = loop {
            if inner.closed || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire) {
                break None;
            }
            if inner.used_bytes + bytes <= limit || (inner.used_bytes == 0 && bytes > limit) {
                break Some(inner.used_bytes == 0);
            }
            #[cfg(test)]
            if !counted_waiter {
                inner.stream_budget_waiters += 1;
                counted_waiter = true;
                self.budget_wait_entered.notify_all();
            }
            inner = crate::sync::wait_or_recover(&self.space_available, inner);
        };
        #[cfg(test)]
        if counted_waiter {
            inner.stream_budget_waiters = inner.stream_budget_waiters.saturating_sub(1);
            self.budget_wait_entered.notify_all();
        }
        result
    }

    #[cfg(test)]
    pub(super) fn wait_until_stream_budget_blocked(
        &self,
        expected: usize,
        aborted: &AtomicBool,
        timeout: Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        while inner.stream_budget_waiters < expected {
            if inner.closed || aborted.load(Ordering::Acquire) {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let wait_for = remaining.min(Duration::from_millis(50));
            let (next_guard, _) =
                crate::sync::wait_timeout_or_recover(&self.budget_wait_entered, inner, wait_for);
            inner = next_guard;
        }
        true
    }

    #[cfg(test)]
    pub(super) fn notify_budget_wait_observer(&self) {
        let _guard = crate::sync::lock_or_recover(&self.inner);
        self.budget_wait_entered.notify_all();
    }

    /// `peer_overflow` を渡すと、`memory.acquire` 待機中に相手キューが空へ遷移した際も
    /// 共有上限の再評価で追加枠へ切り替えられる。
    pub(super) fn push_packet(
        &self,
        packet: Packet,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
        peer_overflow: Option<(&DemuxPacketStream, usize)>,
    ) -> bool {
        let bytes = packet.size().saturating_add(PACKET_ACCOUNTING_OVERHEAD);
        let Some(stream_empty) = self.wait_stream_budget_and_check_empty(
            bytes,
            cancel,
            interrupt,
            overflow_capacity.is_some(),
        ) else {
            return false;
        };
        if !self.memory.acquire(
            bytes,
            cancel,
            interrupt,
            overflow_capacity,
            stream_empty,
            peer_overflow,
        ) {
            return false;
        }
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        if inner.closed {
            drop(inner);
            self.memory.release(bytes);
            return false;
        }
        inner.used_bytes = inner.used_bytes.saturating_add(bytes);
        inner.events.push_back((DemuxEvent::Packet(packet), bytes));
        self.empty.store(false, Ordering::Release);
        drop(inner);
        self.woke.notify_one();
        true
    }

    pub(super) fn push_control(&self, event: DemuxEvent) {
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        if inner.closed {
            return;
        }
        inner.events.push_back((event, 0));
        self.empty.store(false, Ordering::Release);
        drop(inner);
        self.woke.notify_one();
    }

    pub(super) fn clear(&self) {
        let mut released = 0;
        let became_empty;
        {
            let mut inner = crate::sync::lock_or_recover(&self.inner);
            became_empty = !inner.events.is_empty();
            for (_, bytes) in inner.events.drain(..) {
                released += bytes;
            }
            inner.used_bytes = 0;
            self.empty.store(true, Ordering::Release);
            if inner.events.capacity() > 64 {
                inner.events.shrink_to(64);
            }
        }
        if released > 0 {
            self.memory.release(released);
        } else if became_empty {
            // 制御イベントのみで bytes == 0 の空遷移でも待機側の peer_overflow 再評価を起こす。
            self.memory.wake();
        }
        self.space_available.notify_all();
    }

    /// ロックを取得せず `Ordering::Acquire` でキューの空状態を読み取る。
    pub(super) fn is_empty_atomic(&self) -> bool {
        self.empty.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        crate::sync::lock_or_recover(&self.inner).events.is_empty()
    }

    pub fn pop(&self) -> Option<DemuxEvent> {
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        loop {
            if let Some((event, bytes)) = inner.events.pop_front() {
                inner.used_bytes = inner.used_bytes.saturating_sub(bytes);
                let became_empty = inner.events.is_empty();
                if became_empty {
                    self.empty.store(true, Ordering::Release);
                }
                drop(inner);
                if bytes > 0 {
                    self.memory.release(bytes);
                    self.space_available.notify_all();
                } else if became_empty {
                    self.memory.wake();
                }
                return Some(event);
            }
            if inner.closed {
                return None;
            }
            inner = crate::sync::wait_or_recover(&self.woke, inner);
        }
    }

    /// デコード失敗ラッチ後に制御イベント（またはクローズ・キャンセル）だけを待機する。
    /// 先頭が `DemuxEvent::Packet` の間は pop せずメモリ予算を保持することで、
    /// 一時停止中などのバックプレッシャ喪失による無制限 HTTP ダウンロードと CPU 空転を防ぐ。
    pub fn pop_control_or_wait(&self, cancel: &AtomicBool) -> Option<DemuxEvent> {
        let mut inner = crate::sync::lock_or_recover(&self.inner);
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            if inner
                .events
                .front()
                .is_some_and(|(front, _)| !matches!(front, DemuxEvent::Packet(_)))
            {
                if let Some((event, bytes)) = inner.events.pop_front() {
                    inner.used_bytes = inner.used_bytes.saturating_sub(bytes);
                    let became_empty = inner.events.is_empty();
                    if became_empty {
                        self.empty.store(true, Ordering::Release);
                    }
                    drop(inner);
                    if bytes > 0 {
                        self.memory.release(bytes);
                        self.space_available.notify_all();
                    } else if became_empty {
                        self.memory.wake();
                    }
                    return Some(event);
                }
            }
            if inner.closed {
                return None;
            }
            inner = crate::sync::wait_or_recover(&self.woke, inner);
        }
    }

    pub(crate) fn close(&self) {
        let (released, became_empty) = {
            let mut inner = crate::sync::lock_or_recover(&self.inner);
            inner.closed = true;
            inner.used_bytes = 0;
            let was_non_empty = !inner.events.is_empty();
            let total = inner
                .events
                .drain(..)
                .map(|(_, bytes)| bytes)
                .sum::<usize>();
            self.empty.store(true, Ordering::Release);
            inner.events.shrink_to(0);
            (total, was_non_empty)
        };
        if released > 0 {
            self.memory.release(released);
        } else if became_empty {
            self.memory.wake();
        }
        self.woke.notify_all();
        self.space_available.notify_all();
        #[cfg(test)]
        self.budget_wait_entered.notify_all();
    }

    pub(super) fn wake(&self) {
        // cancel/interrupt 更新と Condvar 待機突入の間の Lost-Wakeup を防ぐ Mutex バリア。
        let _inner = crate::sync::lock_or_recover(&self.inner);
        drop(_inner);
        self.woke.notify_all();
        self.space_available.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self::new(
            Arc::new(SharedPacketMemory::new(capacity_bytes)),
            None,
        ))
    }

    #[cfg(test)]
    pub(crate) fn push_packet_for_test(&self, packet: Packet) {
        let cancel = AtomicBool::new(false);
        let interrupt = AtomicBool::new(false);
        assert!(
            self.push_packet(packet, &cancel, &interrupt, None, None),
            "test packet push must succeed"
        );
    }

    #[cfg(test)]
    pub(crate) fn push_control_for_test(&self, event: DemuxEvent) {
        self.push_control(event);
    }

    #[cfg(test)]
    pub(crate) fn queued_events_len_for_test(&self) -> usize {
        crate::sync::lock_or_recover(&self.inner).events.len()
    }
}

/// 映像・音声それぞれのストリーム単位パケット容量上限（`None` は個別上限なし）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StreamCapacityLimits {
    pub(crate) video: Option<usize>,
    pub(crate) audio: Option<usize>,
}
