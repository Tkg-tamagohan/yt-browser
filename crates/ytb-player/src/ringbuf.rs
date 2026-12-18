//! 音声ストリーミング用の共有リングバッファモジュール。

use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(windows))]
use std::sync::Condvar;
use std::sync::Mutex;
#[cfg(test)]
use std::time::Duration;

/// 生産者待機用のレベルトリガ（sticky）起床イベント。
///
/// Windows では `windows-sys` の auto-reset Event を用い、消費者 (`pop_frames`) から
/// Mutex を取らずに `SetEvent` できる構成にする。非 Windows では `Mutex<bool>` + `Condvar`
/// の sticky フラグで同等の Lost-Wakeup 耐性を保つ。
#[cfg(windows)]
struct StickyWakeEvent {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: Win32 Event カーネルハンドルはプロセス共通テーブル上の値であり、別スレッドへ移動して
// `Drop` で 1 回だけ `CloseHandle` できる。
#[cfg(windows)]
unsafe impl Send for StickyWakeEvent {}
// SAFETY: Win32 Event カーネルハンドルへの `SetEvent` / `WaitForSingleObject` は
// OS カーネル側で同期されるため複数スレッドから共有参照で安全に使用できる。
#[cfg(windows)]
unsafe impl Sync for StickyWakeEvent {}

#[cfg(windows)]
impl StickyWakeEvent {
    fn new() -> Self {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // bManualReset = 0 (auto-reset), bInitialState = 0 (non-signaled)
        // SAFETY: NULL セキュリティ属性（既定）・無名 auto-reset Event の生成。
        // 直後に非 null 検証し、所有権は `Self` へ保持して `Drop` で 1 回だけ `CloseHandle` する。
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!handle.is_null(), "CreateEventW に失敗しました");
        Self { handle }
    }

    #[inline]
    fn signal(&self) {
        use windows_sys::Win32::System::Threading::SetEvent;
        // SAFETY: `self.handle` は `new()` で非 null 確認済みの有効な Event ハンドルであり、`Drop` まで生存する。
        let _ = unsafe { SetEvent(self.handle) };
    }

    #[inline]
    fn wait(&self) {
        use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
        // SAFETY: `self.handle` は `new()` で非 null 確認済みの有効な Event ハンドルであり、`Drop` まで生存する。
        let _ = unsafe { WaitForSingleObject(self.handle, INFINITE) };
    }
}

#[cfg(windows)]
impl Drop for StickyWakeEvent {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: `self.handle` は本構造体が独占所有する有効な Event ハンドルであり、`Drop` で 1 回だけ閉じる。
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(not(windows))]
struct StickyWakeEvent {
    signaled: Mutex<bool>,
    cvar: Condvar,
}

#[cfg(not(windows))]
impl StickyWakeEvent {
    fn new() -> Self {
        Self {
            signaled: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    #[inline]
    fn signal(&self) {
        let mut signaled = self.signaled.lock().expect("pcm ring wake event poisoned");
        *signaled = true;
        drop(signaled);
        self.cvar.notify_all();
    }

    #[inline]
    fn wait(&self) {
        let mut signaled = self.signaled.lock().expect("pcm ring wake event poisoned");
        while !*signaled {
            signaled = self
                .cvar
                .wait(signaled)
                .expect("pcm ring wake event poisoned");
        }
        *signaled = false;
    }
}

/// 書き込みがキャンセル、クローズ、または形式不正で中断されたことを示す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpscPcmWriteError;

const MAX_FRAME_CHANNELS: usize = 64;
/// `pop_frames` 1 チャンクあたりの最大フレーム数。
const POP_CHUNK_MAX_FRAMES: usize = 128;
/// スタック一時バッファのサンプル数上限（4 KiB）。
/// 1〜8 チャンネルでは常に最大 128 フレームを 1 チャンクで処理し、
/// 9〜64 チャンネルでもスタック消費を抑えつつ安全にチャンク読取する。
const POP_CHUNK_SCRATCH_SAMPLES: usize = POP_CHUNK_MAX_FRAMES * 8;

/// 64 バイトキャッシュライン境界へ分離し、生産者・消費者間の False Sharing を防ぐラッパ。
#[repr(align(64))]
struct CacheLinePadded<T>(T);

/// 固定容量・単一生産者/単一消費者のロックフリー PCM リングバッファ。
///
/// サンプルは `f32::to_bits` で `AtomicU32` へ格納し、消費者側は head/tail の
/// Acquire/Release と単一 `epoch`（seqlock 方式: 偶数=安定、奇数=clear 進行中）だけで
/// 読み進める。生産者側の空き待ちはレベルトリガ（sticky）イベントと `SeqCst` メモリ順序で
/// Lost-Wakeup を構造的に防ぎ、リアルタイム消費者は Mutex を取らない。
pub struct SpscPcmRingBuffer {
    channels: usize,
    capacity_values: usize,
    slots: Box<[AtomicU32]>,
    head: CacheLinePadded<AtomicUsize>,
    tail: CacheLinePadded<AtomicUsize>,
    /// 偶数は安定状態、奇数は `clear()` 実行中を表す世代カウンタ。
    epoch: CacheLinePadded<AtomicU64>,
    producer_waiting: CacheLinePadded<AtomicBool>,
    closed: AtomicBool,
    producer_gate: Mutex<()>,
    space_event: StickyWakeEvent,
    produced_frames: AtomicU64,
    consumed_frames: AtomicU64,
}

impl SpscPcmRingBuffer {
    pub fn new(capacity_values: usize, channels: usize) -> Self {
        let capacity_values = match capacity_values.max(channels).checked_div(channels) {
            Some(units) => units * channels,
            None => capacity_values.max(1),
        };
        Self {
            channels,
            capacity_values,
            slots: (0..capacity_values)
                .map(|_| AtomicU32::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            head: CacheLinePadded(AtomicUsize::new(0)),
            tail: CacheLinePadded(AtomicUsize::new(0)),
            epoch: CacheLinePadded(AtomicU64::new(0)),
            producer_waiting: CacheLinePadded(AtomicBool::new(false)),
            closed: AtomicBool::new(false),
            producer_gate: Mutex::new(()),
            space_event: StickyWakeEvent::new(),
            produced_frames: AtomicU64::new(0),
            consumed_frames: AtomicU64::new(0),
        }
    }

    /// インターリーブ PCM を追加する。満杯の間は消費またはキャンセルを待つ。
    pub fn push_samples(
        &self,
        samples: &[f32],
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), SpscPcmWriteError> {
        if samples.is_empty() {
            return Ok(());
        }
        if self.channels == 0
            || self.channels > MAX_FRAME_CHANNELS
            || !samples.len().is_multiple_of(self.channels)
        {
            return Err(SpscPcmWriteError);
        }
        let mut producer_gate = self.producer_gate.lock().expect("pcm ring gate poisoned");
        let mut offset = 0;
        while offset < samples.len() {
            if should_cancel() || self.closed.load(Ordering::Acquire) {
                return Err(SpscPcmWriteError);
            }
            let tail = self.tail.0.load(Ordering::Relaxed);
            let head = self.head.0.load(Ordering::Acquire);
            let used = tail.wrapping_sub(head);
            let free = self.capacity_values.saturating_sub(used);
            let writable = (free / self.channels) * self.channels;
            let count = writable.min(samples.len() - offset);
            if count == 0 {
                // `producer_waiting = true` を SeqCst で公開してから `producer_gate` を解放し、
                // 解放後に `head` / `closed` / `should_cancel` を SeqCst で再確認することで、
                // ロックフリー消費者 (`pop_frames` / `discard_frames`) および `clear()` / `close()` /
                // `wake_waiters()` との Lost-Wakeup を構造的に排除する。
                self.producer_waiting.0.store(true, Ordering::SeqCst);
                drop(producer_gate);
                let recheck_tail = self.tail.0.load(Ordering::Acquire);
                let recheck_head = self.head.0.load(Ordering::SeqCst);
                let recheck_free = self
                    .capacity_values
                    .saturating_sub(recheck_tail.wrapping_sub(recheck_head));
                if recheck_free < self.channels
                    && !should_cancel()
                    && !self.closed.load(Ordering::SeqCst)
                {
                    self.space_event.wait();
                }
                self.producer_waiting.0.store(false, Ordering::SeqCst);
                producer_gate = self.producer_gate.lock().expect("pcm ring gate poisoned");
                continue;
            }
            let start = tail % self.capacity_values;
            let first_len = count.min(self.capacity_values - start);
            for (slot, &sample) in self.slots[start..start + first_len]
                .iter()
                .zip(&samples[offset..offset + first_len])
            {
                slot.store(sample.to_bits(), Ordering::Relaxed);
            }
            let second_len = count - first_len;
            if second_len > 0 {
                for (slot, &sample) in self.slots[..second_len]
                    .iter()
                    .zip(&samples[offset + first_len..offset + count])
                {
                    slot.store(sample.to_bits(), Ordering::Relaxed);
                }
            }
            self.tail
                .0
                .store(tail.wrapping_add(count), Ordering::Release);
            self.produced_frames
                .fetch_add((count / self.channels) as u64, Ordering::AcqRel);
            offset += count;
        }
        Ok(())
    }

    /// 最大 `max_frames` フレームを取り出し、有効なサンプルだけをインターリーブ順で渡す。
    /// 返り値は `write` へ出力したフレーム数。flush 世代へ切り替わった入力は破棄する。
    pub fn pop_frames(&self, max_frames: usize, mut write: impl FnMut(usize, f32)) -> usize {
        if self.channels == 0 || self.channels > MAX_FRAME_CHANNELS || max_frames == 0 {
            return 0;
        }
        let chunk_max_frames =
            (POP_CHUNK_SCRATCH_SAMPLES / self.channels).clamp(1, POP_CHUNK_MAX_FRAMES);
        let mut scratch = [0.0_f32; POP_CHUNK_SCRATCH_SAMPLES];
        let mut popped_frames = 0_usize;
        let mut written_values = 0_usize;
        while popped_frames < max_frames {
            // (1) epoch_before を Acquire で読み取り、奇数（clear 進行中）なら即中断する。
            let epoch_before = self.epoch.0.load(Ordering::Acquire);
            if (epoch_before & 1) != 0 {
                break;
            }
            let head = self.head.0.load(Ordering::Acquire);
            let tail = self.tail.0.load(Ordering::Acquire);
            let available_values = tail.wrapping_sub(head);
            if available_values < self.channels {
                break;
            }
            if available_values > self.capacity_values {
                // 並行 clear() + push_samples() によりスナップショットが不整合になったため再試行する。
                continue;
            }
            // (2) チャンク先頭で 1 回だけ剰余計算し、最大 2 区間をスタック一時バッファへコピーする。
            let available_frames = available_values / self.channels;
            let chunk_frames = available_frames
                .min(max_frames - popped_frames)
                .min(chunk_max_frames);
            let chunk_values = chunk_frames * self.channels;
            let start = head % self.capacity_values;
            let first_len = chunk_values.min(self.capacity_values - start);
            for (dst, slot) in scratch[..first_len]
                .iter_mut()
                .zip(&self.slots[start..start + first_len])
            {
                *dst = f32::from_bits(slot.load(Ordering::Relaxed));
            }
            let second_len = chunk_values - first_len;
            if second_len > 0 {
                for (dst, slot) in scratch[first_len..chunk_values]
                    .iter_mut()
                    .zip(&self.slots[..second_len])
                {
                    *dst = f32::from_bits(slot.load(Ordering::Relaxed));
                }
            }
            // (3)(4) スロット読み取り完了後に Acquire フェンスを挟んで世代を再確認する。
            fence(Ordering::Acquire);
            if self.epoch.0.load(Ordering::Relaxed) != epoch_before {
                continue;
            }
            // (5) head の CAS 成功後にのみ出力コールバックへ書き出す。
            let next_head = head.wrapping_add(chunk_values);
            if self
                .head
                .0
                .compare_exchange(head, next_head, Ordering::SeqCst, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            popped_frames += chunk_frames;
            for &sample in &scratch[..chunk_values] {
                write(written_values, sample);
                written_values += 1;
            }
        }
        if popped_frames > 0 {
            self.consumed_frames
                .fetch_add(popped_frames as u64, Ordering::AcqRel);
            // (6) 生産者が満杯待機しているときのみ sticky wakeup を発火する。
            if self.producer_waiting.0.load(Ordering::SeqCst) {
                self.space_event.signal();
            }
        }
        popped_frames
    }

    /// 最大 `max_frames` フレームを出力せずに破棄する。
    pub fn discard_frames(&self, max_frames: u64) -> u64 {
        if self.channels == 0 || max_frames == 0 {
            return 0;
        }
        let mut discarded = 0_u64;
        while discarded < max_frames {
            let head = self.head.0.load(Ordering::Acquire);
            let tail = self.tail.0.load(Ordering::Acquire);
            let available_frames = (tail.wrapping_sub(head) / self.channels) as u64;
            if available_frames == 0 {
                break;
            }
            let frames = available_frames.min(max_frames - discarded);
            let advance = usize::try_from(frames).unwrap_or(usize::MAX) * self.channels;
            if self
                .head
                .0
                .compare_exchange(
                    head,
                    head.wrapping_add(advance),
                    Ordering::SeqCst,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                discarded += frames;
            }
        }
        if discarded > 0 {
            self.consumed_frames.fetch_add(discarded, Ordering::AcqRel);
            if self.producer_waiting.0.load(Ordering::SeqCst) {
                self.space_event.signal();
            }
        }
        discarded
    }

    /// 現在の内容を flush し、新旧データを世代で区別する。
    /// 生産者ゲートを取るため、公開途中のバッチと競合しない。
    pub fn clear(&self) {
        let _producer_gate = self.producer_gate.lock().expect("pcm ring gate poisoned");
        // 奇数世代へ遷移させて消費者の旧データ読み取りを無効化する。
        self.epoch.0.fetch_add(1, Ordering::AcqRel);
        let tail = self.tail.0.load(Ordering::Acquire);
        loop {
            let head = self.head.0.load(Ordering::Acquire);
            if head == tail
                || self
                    .head
                    .0
                    .compare_exchange(head, tail, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok()
            {
                break;
            }
        }
        self.produced_frames.store(0, Ordering::Release);
        self.consumed_frames.store(0, Ordering::Release);
        // 偶数世代へ戻し、以降の書き込みを有効化する。
        self.epoch.0.fetch_add(1, Ordering::Release);
        self.space_event.signal();
    }

    pub fn buffered_frames(&self) -> usize {
        if self.channels == 0 {
            return 0;
        }
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(head) / self.channels
    }

    pub fn produced_frames(&self) -> u64 {
        self.produced_frames.load(Ordering::Acquire)
    }

    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Acquire)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.space_event.signal();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn wake_waiters(&self) {
        fence(Ordering::SeqCst);
        self.space_event.signal();
    }

    #[cfg(test)]
    fn is_producer_waiting(&self) -> bool {
        self.producer_waiting.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use super::*;

    fn wait_until(condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::yield_now();
        }
        condition()
    }

    #[test]
    fn p9e_ring_001_wraparound_preserves_interleaved_order() {
        let ring = SpscPcmRingBuffer::new(8, 2);
        ring.push_samples(&[0.0, 0.1, 1.0, 1.1, 2.0, 2.1], || false)
            .unwrap();
        let mut first = Vec::new();
        assert_eq!(ring.pop_frames(2, |_, sample| first.push(sample)), 2);
        ring.push_samples(&[3.0, 3.1, 4.0, 4.1, 5.0, 5.1], || false)
            .unwrap();
        let mut rest = Vec::new();
        assert_eq!(ring.pop_frames(4, |_, sample| rest.push(sample)), 4);
        assert_eq!(first, vec![0.0, 0.1, 1.0, 1.1]);
        assert_eq!(rest, vec![2.0, 2.1, 3.0, 3.1, 4.0, 4.1, 5.0, 5.1]);
    }

    #[test]
    fn p9e_ring_002_full_write_waits_and_resumes_after_pop() {
        let ring = Arc::new(SpscPcmRingBuffer::new(4, 1));
        ring.push_samples(&[1.0, 2.0, 3.0, 4.0], || false).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let producer_ring = Arc::clone(&ring);
        let producer = thread::spawn(move || {
            let result = producer_ring.push_samples(&[5.0], || false);
            done_tx.send(result).unwrap();
        });
        assert!(wait_until(|| ring.is_producer_waiting()));
        assert!(done_rx.try_recv().is_err());
        let mut popped = Vec::new();
        assert_eq!(ring.pop_frames(1, |_, sample| popped.push(sample)), 1);
        assert_eq!(popped, vec![1.0]);
        let result = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("満杯待機の書き込みが再開すること");
        assert!(result.is_ok());
        producer.join().unwrap();
    }

    #[test]
    fn p9e_ring_003_empty_pop_returns_zero_and_close_rejects_write() {
        let ring = SpscPcmRingBuffer::new(4, 1);
        assert_eq!(ring.pop_frames(2, |_, _| {}), 0);
        assert_eq!(ring.discard_frames(2), 0);
        ring.close();
        assert!(ring.is_closed());
        assert!(ring.push_samples(&[1.0], || false).is_err());
    }

    #[test]
    fn p9e_ring_004_clear_discards_pending_samples_and_resets_counts() {
        let ring = SpscPcmRingBuffer::new(8, 2);
        ring.push_samples(&[1.0, 1.0, 2.0, 2.0], || false).unwrap();
        assert_eq!(ring.produced_frames(), 2);
        ring.clear();
        assert_eq!(ring.buffered_frames(), 0);
        assert_eq!(ring.produced_frames(), 0);
        assert_eq!(ring.consumed_frames(), 0);
        let mut output = Vec::new();
        assert_eq!(ring.pop_frames(2, |_, sample| output.push(sample)), 0);
        ring.push_samples(&[3.0, 3.5], || false).unwrap();
        assert_eq!(ring.pop_frames(1, |_, sample| output.push(sample)), 1);
        assert_eq!(output, vec![3.0, 3.5]);
    }

    #[test]
    fn p9e_ring_005_concurrent_write_read_stress_preserves_sequence() {
        let ring = Arc::new(SpscPcmRingBuffer::new(64, 1));
        let producer_ring = Arc::clone(&ring);
        let producer = thread::spawn(move || {
            for chunk in 0..100_u32 {
                let samples = (0..16)
                    .map(|index| (chunk * 16 + index) as f32)
                    .collect::<Vec<_>>();
                producer_ring.push_samples(&samples, || false).unwrap();
            }
        });
        let mut output = Vec::new();
        while output.len() < 1_600 {
            ring.pop_frames(32, |_, sample| output.push(sample));
            thread::yield_now();
        }
        producer.join().unwrap();
        assert_eq!(output.len(), 1_600);
        for (index, sample) in output.iter().enumerate() {
            assert_eq!(*sample, index as f32, "index={index}");
        }
    }

    #[test]
    fn v42_zc_005_concurrent_clear_and_pop_preserves_frame_generation_integrity() {
        let ring = Arc::new(SpscPcmRingBuffer::new(32, 2));
        let stop = Arc::new(AtomicBool::new(false));
        let producer_ring = Arc::clone(&ring);
        let producer_stop = Arc::clone(&stop);
        let producer = thread::spawn(move || {
            let mut gen_value = 1_u32;
            while !producer_stop.load(Ordering::Acquire) {
                let sample = gen_value as f32;
                let batch = [sample; 16];
                if producer_ring
                    .push_samples(&batch, || producer_stop.load(Ordering::Acquire))
                    .is_err()
                {
                    break;
                }
                if gen_value.is_multiple_of(17) {
                    producer_ring.clear();
                }
                gen_value = gen_value.wrapping_add(1).max(1);
            }
        });

        let mut popped_frames = 0_usize;
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && popped_frames < 50_000 {
            let mut frame_buf = Vec::with_capacity(16);
            let frames = ring.pop_frames(8, |_, sample| frame_buf.push(sample));
            assert_eq!(frame_buf.len(), frames * 2);
            for pair in frame_buf.as_chunks::<2>().0 {
                assert_eq!(
                    pair[0].to_bits(),
                    pair[1].to_bits(),
                    "同一フレームの L/R チャンネルが別世代のデータと混在してはならない: L={}, R={}",
                    pair[0],
                    pair[1]
                );
            }
            popped_frames += frames;
            if frames == 0 {
                thread::yield_now();
            }
        }

        stop.store(true, Ordering::Release);
        ring.close();
        producer.join().unwrap();
        assert!(
            popped_frames > 0,
            "並行読み出しで 1 フレーム以上取得できること"
        );
    }

    #[test]
    fn player_opt_01_ringbuf_10000_concurrent_stress_no_hang() {
        // Phase 1: 5,000 ラウンドの満杯 push_samples / pop_frames / clear / wake_waiters 並行ストレス。
        let ring = Arc::new(SpscPcmRingBuffer::new(4, 2));
        let phase1_done = Arc::new(AtomicBool::new(false));
        let producer_ring = Arc::clone(&ring);
        let producer = thread::spawn(move || {
            let batch = [0.25_f32; 8]; // 4 フレーム > 容量 2 フレームのため毎ラウンド満杯待機が発生する
            for round in 0..5_000_usize {
                producer_ring
                    .push_samples(&batch, || false)
                    .unwrap_or_else(|_| panic!("phase1 round={round} の push_samples が失敗"));
            }
        });
        let consumer_ring = Arc::clone(&ring);
        let consumer_done = Arc::clone(&phase1_done);
        let consumer = thread::spawn(move || {
            let mut total_popped = 0_usize;
            while !consumer_done.load(Ordering::Acquire) {
                let n = consumer_ring.pop_frames(1, |_, _| {});
                if n > 0 {
                    total_popped += n;
                } else {
                    thread::yield_now();
                }
            }
            total_popped
        });
        let waker_ring = Arc::clone(&ring);
        let waker_done = Arc::clone(&phase1_done);
        let waker = thread::spawn(move || {
            let mut tick = 0_usize;
            while !waker_done.load(Ordering::Acquire) {
                tick += 1;
                if tick.is_multiple_of(19) {
                    waker_ring.clear();
                } else if tick.is_multiple_of(5) {
                    waker_ring.wake_waiters();
                }
                thread::yield_now();
            }
        });

        let (p1_tx, p1_rx) = mpsc::channel();
        let join_watcher = thread::spawn(move || {
            producer.join().expect("phase1 producer panicked");
            let _ = p1_tx.send(());
        });
        p1_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("Phase 1 (5,000 ラウンド) で Lost-Wakeup ハングが発生してはならない");
        phase1_done.store(true, Ordering::Release);
        join_watcher.join().unwrap();
        let _ = consumer.join().unwrap();
        waker.join().unwrap();

        // Phase 2: 5,000 ラウンドの満杯待機 -> (pop_frames / discard_frames / clear / cancel+wake_waiters / close)
        // 全 5 経路の起床レースを直接検証し、合計 10,000 回並行ストレスでハング 0 件を確認する。
        let mut completed = 0_usize;
        for round in 0..5_000_usize {
            let ring = Arc::new(SpscPcmRingBuffer::new(2, 1));
            ring.push_samples(&[1.0, 2.0], || false).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let (done_tx, done_rx) = mpsc::channel();
            let p_ring = Arc::clone(&ring);
            let p_cancel = Arc::clone(&cancel);
            let handle = thread::spawn(move || {
                let res = p_ring.push_samples(&[3.0], || p_cancel.load(Ordering::SeqCst));
                let _ = done_tx.send(res);
            });
            // 意図的に待機突入前後（producer_waiting 遷移の極近傍）で起床操作を叩き込む。
            if round % 2 == 0 {
                let _ = wait_until(|| ring.is_producer_waiting());
            }
            match round % 5 {
                0 => {
                    let _ = ring.pop_frames(1, |_, _| {});
                }
                1 => {
                    let _ = ring.discard_frames(1);
                }
                2 => {
                    ring.clear();
                }
                3 => {
                    cancel.store(true, Ordering::SeqCst);
                    ring.wake_waiters();
                }
                _ => {
                    ring.close();
                }
            }
            let _ = done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| {
                    panic!(
                        "Phase 2 round={round} (mode={}) で Lost-Wakeup ハングを検出",
                        round % 5
                    )
                });
            handle.join().unwrap();
            completed += 1;
        }
        assert_eq!(completed, 5_000);
    }

    #[test]
    fn player_opt_07_ringbuf_cache_line_separation_and_multi_chunk_wraparound() {
        assert_eq!(std::mem::align_of::<CacheLinePadded<AtomicUsize>>(), 64);
        assert_eq!(std::mem::align_of::<CacheLinePadded<AtomicU64>>(), 64);
        assert_eq!(std::mem::align_of::<CacheLinePadded<AtomicBool>>(), 64);

        let ring = SpscPcmRingBuffer::new(1024, 2);
        let addrs = [
            std::ptr::addr_of!(ring.head) as usize,
            std::ptr::addr_of!(ring.tail) as usize,
            std::ptr::addr_of!(ring.epoch) as usize,
            std::ptr::addr_of!(ring.producer_waiting) as usize,
        ];
        for (i, &a) in addrs.iter().enumerate() {
            assert_eq!(a % 64, 0, "field[{i}] が 64 バイト境界に揃っていること");
            for (j, &b) in addrs.iter().enumerate().skip(i + 1) {
                assert!(
                    a.abs_diff(b) >= 64,
                    "field[{i}] と field[{j}] が同一キャッシュラインを共有してはならない"
                );
            }
        }

        // 先頭オフセットを進めてから 128 フレーム超（300 フレーム）を折り返し跨ぎで一括 pop する。
        let warmup = vec![-1.0_f32; 400 * 2];
        ring.push_samples(&warmup, || false).unwrap();
        assert_eq!(ring.pop_frames(400, |_, _| {}), 400);

        let total_frames = 300_usize;
        let samples: Vec<f32> = (0..total_frames * 2).map(|i| i as f32 * 0.25).collect();
        ring.push_samples(&samples, || false).unwrap();
        let mut out = vec![0.0_f32; total_frames * 2];
        let popped = ring.pop_frames(total_frames, |index, sample| {
            out[index] = sample;
        });
        assert_eq!(popped, total_frames);
        assert_eq!(out, samples);

        // 64 チャンネル（MAX_FRAME_CHANNELS）でもチャンク上限計算が安全に機能すること。
        let wide = SpscPcmRingBuffer::new(64 * 40, 64);
        let wide_samples: Vec<f32> = (0..64 * 25).map(|i| i as f32).collect();
        wide.push_samples(&wide_samples, || false).unwrap();
        let mut wide_out = vec![0.0_f32; wide_samples.len()];
        assert_eq!(
            wide.pop_frames(25, |index, sample| wide_out[index] = sample),
            25
        );
        assert_eq!(wide_out, wide_samples);
    }
}
