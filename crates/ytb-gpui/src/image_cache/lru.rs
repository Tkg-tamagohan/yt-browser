//! バイト上限と枚数上限の双方で有界な汎用イントルーシブ双方向リスト LRU ストア。

use std::collections::{HashMap, HashSet};

#[cfg(test)]
use super::ImageCacheStats;

struct LruSlot<V> {
    key: String,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// バイト上限と枚数上限の双方で有界な汎用イントルーシブ双方向リスト LRU ストア。
pub struct LruStore<V> {
    max_bytes: usize,
    max_items: usize,
    total_bytes: usize,
    evictions: u64,
    index: HashMap<String, usize>,
    protected: HashSet<String>,
    slots: Vec<Option<LruSlot<V>>>,
    free_list: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl<V: Clone> LruStore<V> {
    pub fn new(max_bytes: usize, max_items: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(1),
            max_items: max_items.max(1),
            total_bytes: 0,
            evictions: 0,
            index: HashMap::new(),
            protected: HashSet::new(),
            slots: Vec::new(),
            free_list: Vec::new(),
            head: None,
            tail: None,
        }
    }

    /// 保護対象キー集合を更新する（追い出し時に非保護キーを優先させる）。
    pub fn set_protected_keys(&mut self, keys: HashSet<String>) {
        self.protected = keys;
    }

    pub fn get(&mut self, key: &str) -> Option<V> {
        let idx = *self.index.get(key)?;
        self.move_to_front(idx);
        self.slots[idx].as_ref().map(|slot| slot.value.clone())
    }

    /// 項目を挿入し、上限超過で追い出された値の一覧を返す。
    pub fn insert(&mut self, key: String, value: V, bytes: usize) -> Vec<V> {
        let mut evicted = Vec::new();
        let existing_update = match self.index.get(&key).copied() {
            Some(idx) => {
                if let Some(slot) = self.slots.get_mut(idx).and_then(Option::as_mut) {
                    let old_bytes = slot.bytes;
                    slot.bytes = bytes;
                    let prev_val = std::mem::replace(&mut slot.value, value);
                    Ok((idx, old_bytes, prev_val))
                } else {
                    tracing::warn!(
                        key = %key,
                        idx,
                        "LRU インデックスが空きスロットを指していたため再登録します"
                    );
                    self.index.remove(&key);
                    Err(value)
                }
            }
            None => Err(value),
        };
        match existing_update {
            Ok((idx, old_bytes, prev_val)) => {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(old_bytes)
                    .saturating_add(bytes);
                evicted.push(prev_val);
                self.move_to_front(idx);
            }
            Err(value) => {
                let slot = LruSlot {
                    key: key.clone(),
                    value,
                    bytes,
                    prev: None,
                    next: None,
                };
                let idx = if let Some(free_idx) = self.free_list.pop() {
                    self.slots[free_idx] = Some(slot);
                    free_idx
                } else {
                    let next_idx = self.slots.len();
                    self.slots.push(Some(slot));
                    next_idx
                };
                self.index.insert(key, idx);
                self.total_bytes = self.total_bytes.saturating_add(bytes);
                self.push_front(idx);
            }
        }

        while self.index.len() > self.max_items
            || (self.total_bytes > self.max_bytes && self.index.len() > 1)
        {
            let Some(victim_idx) = self.select_eviction_victim() else {
                break;
            };
            let Some(removed) = self.remove_slot(victim_idx) else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            self.evictions = self.evictions.saturating_add(1);
            evicted.push(removed.value);
        }
        evicted
    }

    /// `tail`（最古側）から順に辿り非保護キーを優先して追い出し対象を選ぶ。
    /// 全在籍キーが保護中（異常系）の場合に限り `tail` へフォールバックし、容量上限不変条件を維持する。
    fn select_eviction_victim(&self) -> Option<usize> {
        if self.protected.is_empty() {
            return self.tail;
        }
        let mut cur = self.tail;
        while let Some(idx) = cur {
            let Some(slot) = self.slots.get(idx).and_then(Option::as_ref) else {
                tracing::warn!(
                    idx,
                    "LRU リンクが空きスロットを指していたため tail へフォールバックします"
                );
                return self.tail;
            };
            if !self.protected.contains(&slot.key) {
                return Some(idx);
            }
            cur = slot.prev;
        }
        self.tail
    }

    pub fn clear(&mut self) -> Vec<V> {
        let evicted: Vec<V> = self
            .slots
            .drain(..)
            .flatten()
            .map(|slot| slot.value)
            .collect();
        self.index.clear();
        self.free_list.clear();
        self.head = None;
        self.tail = None;
        self.total_bytes = 0;
        evicted
    }

    #[cfg(test)]
    pub fn stats(&self) -> ImageCacheStats {
        ImageCacheStats {
            items: self.index.len(),
            max_items: self.max_items,
            bytes: self.total_bytes,
            max_bytes: self.max_bytes,
            evictions: self.evictions,
        }
    }

    fn unlink(&mut self, idx: usize) {
        let Some((prev, next)) = self
            .slots
            .get_mut(idx)
            .and_then(Option::as_mut)
            .map(|slot| (slot.prev.take(), slot.next.take()))
        else {
            tracing::warn!(idx, "LRU unlink 対象スロットが存在しません");
            return;
        };
        match prev {
            Some(p) => {
                if let Some(ps) = self.slots.get_mut(p).and_then(Option::as_mut) {
                    ps.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(ns) = self.slots.get_mut(n).and_then(Option::as_mut) {
                    ns.prev = prev;
                }
            }
            None => self.tail = prev,
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        let Some(slot) = self.slots.get_mut(idx).and_then(Option::as_mut) else {
            tracing::warn!(idx, "LRU push_front 対象スロットが存在しません");
            return;
        };
        slot.prev = None;
        slot.next = old_head;
        match old_head {
            Some(h) => {
                if let Some(hs) = self.slots.get_mut(h).and_then(Option::as_mut) {
                    hs.prev = Some(idx);
                }
            }
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn remove_slot(&mut self, idx: usize) -> Option<LruSlot<V>> {
        self.unlink(idx);
        let Some(slot) = self.slots.get_mut(idx).and_then(Option::take) else {
            tracing::warn!(idx, "LRU remove_slot 対象スロットが存在しません");
            return None;
        };
        self.index.remove(&slot.key);
        self.free_list.push(idx);
        Some(slot)
    }
}
