//! 音声ストリーミング用の共有リングバッファモジュール。

use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// 書き込みがキャンセル、クローズ、または形式不正で中断されたことを示す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpscPcmWriteError;

const MAX_FRAME_CHANNELS: usize = 64;

/// 固定容量・単一生産者/単一消費者のロックフリー PCM リングバッファ。
///
/// サンプルは `f32::to_bits` で `AtomicU32` へ格納し、消費者側は head/tail の
/// Acquire/Release と単一 `epoch`（seqlock 方式: 偶数=安定、奇数=clear 進行中）だけで
/// 読み進める。生産者側の空き待ちと flush だけを `Condvar` と生産者ゲートで直列化し、
/// リアルタイム消費者は Mutex を取らない。
pub struct SpscPcmRingBuffer {
    channels: usize,
    capacity_values: usize,
    slots: Box<[AtomicU32]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    /// 偶数は安定状態、奇数は `clear()` 実行中を表す世代カウンタ。
    epoch: AtomicU64,
    closed: AtomicBool,
    producer_gate: Mutex<()>,
    space_available: Condvar,
    producer_waiting: AtomicBool,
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
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            epoch: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            producer_gate: Mutex::new(()),
            space_available: Condvar::new(),
            producer_waiting: AtomicBool::new(false),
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
            let tail = self.tail.load(Ordering::Relaxed);
            let head = self.head.load(Ordering::Acquire);
            let used = tail.wrapping_sub(head);
            let free = self.capacity_values.saturating_sub(used);
            let writable = (free / self.channels) * self.channels;
            let count = writable.min(samples.len() - offset);
            if count == 0 {
                self.producer_waiting.store(true, Ordering::Release);
                let (guard, _) = self
                    .space_available
                    .wait_timeout(producer_gate, Duration::from_millis(50))
                    .expect("pcm ring gate poisoned");
                producer_gate = guard;
                self.producer_waiting.store(false, Ordering::Release);
                continue;
            }
            for index in 0..count {
                let position = tail.wrapping_add(index);
                let slot = position % self.capacity_values;
                self.slots[slot].store(samples[offset + index].to_bits(), Ordering::Relaxed);
            }
            self.tail.store(tail.wrapping_add(count), Ordering::Release);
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
        let mut frame_bits = [0_u32; MAX_FRAME_CHANNELS];
        let mut popped_frames = 0_usize;
        let mut written_frames = 0_usize;
        let mut written_values = 0_usize;
        while popped_frames < max_frames {
            let epoch_before = self.epoch.load(Ordering::Acquire);
            if (epoch_before & 1) != 0 {
                // clear() 実行中は旧世代フレームを出力せず即座に切り上げる。
                break;
            }
            let head = self.head.load(Ordering::Acquire);
            let tail = self.tail.load(Ordering::Acquire);
            if tail.wrapping_sub(head) < self.channels {
                break;
            }
            for (channel, frame_bits) in frame_bits.iter_mut().enumerate().take(self.channels) {
                let position = head.wrapping_add(channel);
                let slot = position % self.capacity_values;
                *frame_bits = self.slots[slot].load(Ordering::Acquire);
            }
            // スロット読み取り完了後に世代を再確認し、clear() 後の上書きデータ混入を遮断する。
            fence(Ordering::Acquire);
            if self.epoch.load(Ordering::Acquire) != epoch_before {
                continue;
            }
            let next_head = head.wrapping_add(self.channels);
            if self
                .head
                .compare_exchange(head, next_head, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            popped_frames += 1;
            for bits in frame_bits.iter().take(self.channels) {
                write(written_values, f32::from_bits(*bits));
                written_values += 1;
            }
            written_frames += 1;
        }
        if popped_frames > 0 {
            self.consumed_frames
                .fetch_add(popped_frames as u64, Ordering::AcqRel);
            self.space_available.notify_all();
        }
        written_frames
    }

    /// 最大 `max_frames` フレームを出力せずに破棄する。
    pub fn discard_frames(&self, max_frames: u64) -> u64 {
        if self.channels == 0 || max_frames == 0 {
            return 0;
        }
        let mut discarded = 0_u64;
        while discarded < max_frames {
            let head = self.head.load(Ordering::Acquire);
            let tail = self.tail.load(Ordering::Acquire);
            let available_frames = (tail.wrapping_sub(head) / self.channels) as u64;
            if available_frames == 0 {
                break;
            }
            let frames = available_frames.min(max_frames - discarded);
            let advance = usize::try_from(frames).unwrap_or(usize::MAX) * self.channels;
            if self
                .head
                .compare_exchange(
                    head,
                    head.wrapping_add(advance),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                discarded += frames;
            }
        }
        if discarded > 0 {
            self.consumed_frames.fetch_add(discarded, Ordering::AcqRel);
            self.space_available.notify_all();
        }
        discarded
    }

    /// 現在の内容を flush し、新旧データを世代で区別する。
    /// 生産者ゲートを取るため、公開途中のバッチと競合しない。
    pub fn clear(&self) {
        let _producer_gate = self.producer_gate.lock().expect("pcm ring gate poisoned");
        // 奇数世代へ遷移させて消費者の旧データ読み取りを無効化する。
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let tail = self.tail.load(Ordering::Acquire);
        loop {
            let head = self.head.load(Ordering::Acquire);
            if head == tail
                || self
                    .head
                    .compare_exchange(head, tail, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                break;
            }
        }
        self.produced_frames.store(0, Ordering::Release);
        self.consumed_frames.store(0, Ordering::Release);
        // 偶数世代へ戻し、以降の書き込みを有効化する。
        self.epoch.fetch_add(1, Ordering::Release);
        self.space_available.notify_all();
    }

    pub fn buffered_frames(&self) -> usize {
        if self.channels == 0 {
            return 0;
        }
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head) / self.channels
    }

    pub fn produced_frames(&self) -> u64 {
        self.produced_frames.load(Ordering::Acquire)
    }

    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Acquire)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.space_available.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn wake_waiters(&self) {
        self.space_available.notify_all();
    }

    #[cfg(test)]
    fn is_producer_waiting(&self) -> bool {
        self.producer_waiting.load(Ordering::Acquire)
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
}
