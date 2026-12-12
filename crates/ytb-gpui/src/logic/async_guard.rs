//! GPUI 非同期リクエストの世代管理と in-flight 排他ガードの共通型。
//!
//! 各画面に散在していた `u64` 世代カウンタと `HashSet<K>` / `bool` の手動リセットを
//! 型安全なトークン比較と RAII パーミットへ統一し、旧応答の誤適用や早期 `return`・
//! エラー・タスクキャンセル時のロック残留を構造的に防ぐ。

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

/// [`RequestGeneration`] が発行する不透明な世代トークン。
///
/// 生の `u64` を直接比較せず [`RequestGeneration::is_current`] で照合することで、
/// 異なる世代カウンタ間の取り違えや手動インクリメント漏れを防ぐ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GenerationToken(u64);

impl GenerationToken {
    /// テスト・診断ログ用の生世代番号を返す。
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// 非同期リクエストの世代管理カウンタ。
///
/// タブ切替・検索語変更・データインポート再同期などで [`Self::issue`] または
/// [`Self::invalidate`] を呼ぶことで、進行中だった旧世代の応答を確実に破棄できる。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestGeneration {
    current: u64,
}

impl RequestGeneration {
    /// 初期世代（0）のカウンタを生成する。
    #[inline]
    pub const fn new() -> Self {
        Self { current: 0 }
    }

    /// 新しい世代を発行し、対応する [`GenerationToken`] を返す。
    ///
    /// 以前に発行されたすべてのトークンは即座に失効する。
    #[inline]
    pub fn issue(&mut self) -> GenerationToken {
        self.current = self.current.wrapping_add(1);
        GenerationToken(self.current)
    }

    /// 発行済みのすべてのトークンを失効させる（新リクエストは開始しない）。
    #[inline]
    pub fn invalidate(&mut self) {
        self.current = self.current.wrapping_add(1);
    }

    /// 世代を進めずに現在の [`GenerationToken`] を返す。
    ///
    /// 次ページ追加読み込みや保存開始時のインポート世代スナップショットなど、
    /// 現行世代に紐づいた追従操作で使用する。
    #[inline]
    pub const fn current(&self) -> GenerationToken {
        GenerationToken(self.current)
    }

    /// 指定トークンが現在の有効世代と一致するか返す。
    #[inline]
    pub const fn is_current(&self, token: GenerationToken) -> bool {
        self.current == token.0
    }
}

/// 同一キーの重複非同期実行を抑止する RAII ベースの in-flight 排他トラッカー。
///
/// 単一操作の排他（旧 `bool` フラグ）には `InFlightTracker<()>` を用いる。
/// [`Self::try_acquire`] が返す [`InFlightPermit`] は `Drop` 時に自動でキーを解放するため、
/// 早期 `return`・エラー分岐・非同期タスクキャンセルでもロックが残留しない。
pub struct InFlightTracker<K> {
    active: Arc<Mutex<HashSet<K>>>,
}

impl<K> Default for InFlightTracker<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Clone> Clone for InFlightTracker<K> {
    fn clone(&self) -> Self {
        let snapshot = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Self {
            active: Arc::new(Mutex::new(snapshot)),
        }
    }
}

impl<K: fmt::Debug> fmt::Debug for InFlightTracker<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("InFlightTracker")
            .field("active", &*guard)
            .finish()
    }
}

impl<K> InFlightTracker<K> {
    /// 空のトラッカーを生成する。
    pub fn new() -> Self {
        Self {
            active: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// 進行中のキーが 1 件もなければ `true`。
    pub fn is_empty(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// 進行中のキーが 1 件以上あれば `true`（`InFlightTracker<()>` のビジー判定用）。
    #[inline]
    pub fn is_active(&self) -> bool {
        !self.is_empty()
    }

    /// 現在進行中のキー件数を返す。
    pub fn len(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 進行中キーの中に条件を満たす要素が存在するか返す。
    pub fn any(&self, mut pred: impl FnMut(&K) -> bool) -> bool {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().any(&mut pred)
    }

    /// 登録済みの全キーをクリアする（テストや強制リセット用）。
    pub fn clear(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl<K: Eq + Hash + Clone> InFlightTracker<K> {
    /// 指定キーの実行権取得を試みる。
    ///
    /// 未実行であれば登録して RAII ガード [`InFlightPermit`] を返す。
    /// すでに同一キーが実行中であれば `None` を返す。
    pub fn try_acquire(&mut self, key: K) -> Option<InFlightPermit<K>> {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(key.clone()) {
            return None;
        }
        Some(InFlightPermit {
            active: Arc::clone(&self.active),
            key: Some(key),
        })
    }

    /// 指定キーが現在実行中か返す。
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }
}

/// [`InFlightTracker::try_acquire`] が発行する RAII 解放ガード。
///
/// 破棄（`Drop`）または [`Self::release`] 呼び出し時に、対応するキーを
/// 1 回だけ確実に解放する。
#[must_use = "InFlightPermit is released immediately when dropped; bind it across the async scope"]
pub struct InFlightPermit<K: Eq + Hash> {
    active: Arc<Mutex<HashSet<K>>>,
    key: Option<K>,
}

impl<K: Eq + Hash + fmt::Debug> fmt::Debug for InFlightPermit<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InFlightPermit")
            .field("key", &self.key)
            .finish()
    }
}

impl<K: Eq + Hash> InFlightPermit<K> {
    /// 取得中のキー参照を返す。
    pub fn key(&self) -> Option<&K> {
        self.key.as_ref()
    }

    /// スコープ終了を待たずに即座にロックを解放する（UI 更新前の明示解放用）。
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if let Some(key) = self.key.take() {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&key);
        }
    }
}

impl<K: Eq + Hash> Drop for InFlightPermit<K> {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AG-01: `issue` は単調に新世代を発行し、旧トークンを失効させる。
    #[test]
    fn ag_01_issue_advances_generation_and_invalidates_prior_token() {
        let mut gen = RequestGeneration::new();
        let initial = gen.current();
        assert!(gen.is_current(initial));

        let t1 = gen.issue();
        assert_ne!(t1, initial);
        assert!(!gen.is_current(initial));
        assert!(gen.is_current(t1));

        let t2 = gen.issue();
        assert_ne!(t2, t1);
        assert!(!gen.is_current(t1));
        assert!(gen.is_current(t2));
    }

    /// AG-02: `invalidate` は発行済みトークンを失効させ、`current()` が新世代へ追従する。
    #[test]
    fn ag_02_invalidate_expires_issued_tokens_and_updates_current() {
        let mut gen = RequestGeneration::default();
        let t1 = gen.issue();
        assert!(gen.is_current(t1));

        gen.invalidate();
        assert!(!gen.is_current(t1));

        let snap = gen.current();
        assert!(gen.is_current(snap));
        assert_ne!(snap, t1);
    }

    /// AG-03: `u64::MAX` 境界でラップアラウンドしても旧トークンが失効する。
    #[test]
    fn ag_03_generation_wraps_cleanly_at_u64_max() {
        let mut gen = RequestGeneration { current: u64::MAX };
        let before = gen.current();
        let after = gen.issue();
        assert_eq!(after.raw(), 0);
        assert!(!gen.is_current(before));
        assert!(gen.is_current(after));
    }

    /// AG-04: `InFlightTracker` は同一キーの重複取得を抑止し、別キーの並走を許可する。
    #[test]
    fn ag_04_tracker_excludes_same_key_and_allows_distinct_keys() {
        let mut tracker: InFlightTracker<String> = InFlightTracker::new();
        assert!(tracker.is_empty());
        assert!(!tracker.is_active());

        let p1 = tracker
            .try_acquire("vid_a".to_string())
            .expect("first acquire");
        assert!(tracker.contains("vid_a"));
        assert!(!tracker.contains("vid_b"));
        assert!(tracker.is_active());
        assert_eq!(tracker.len(), 1);
        assert!(tracker.any(|k| k == "vid_a"));

        // 同一キーは拒否
        assert!(tracker.try_acquire("vid_a".to_string()).is_none());

        // 別キーは並走許可
        let p2 = tracker
            .try_acquire("vid_b".to_string())
            .expect("distinct key acquire");
        assert_eq!(tracker.len(), 2);
        assert_eq!(p1.key().map(String::as_str), Some("vid_a"));
        assert_eq!(p2.key().map(String::as_str), Some("vid_b"));

        drop(p1);
        assert!(!tracker.contains("vid_a"));
        assert!(tracker.contains("vid_b"));
        assert_eq!(tracker.len(), 1);

        drop(p2);
        assert!(tracker.is_empty());
    }

    /// AG-05: 早期 `return` やスコープ脱出で `InFlightPermit` が自動解放される。
    #[test]
    fn ag_05_permit_auto_releases_on_early_return_and_scope_exit() {
        let mut tracker: InFlightTracker<i64> = InFlightTracker::new();

        fn run_with_early_return(tracker: &mut InFlightTracker<i64>, fail: bool) -> Result<(), ()> {
            let _permit = tracker.try_acquire(42).expect("acquire");
            assert!(tracker.contains(&42));
            if fail {
                return Err(());
            }
            Ok(())
        }

        assert!(run_with_early_return(&mut tracker, true).is_err());
        assert!(!tracker.contains(&42));
        assert!(tracker.is_empty());

        // 解放後は再取得可能
        let p = tracker.try_acquire(42).expect("re-acquire after failure");
        assert!(tracker.contains(&42));
        p.release();
        assert!(!tracker.contains(&42));
    }

    /// AG-06: 明示 `release()` 後の `Drop` が、別操作で再取得された同一キーを誤解放しない。
    #[test]
    fn ag_06_explicit_release_does_not_double_remove_reacquired_key() {
        let mut tracker: InFlightTracker<i64> = InFlightTracker::new();
        let p1 = tracker.try_acquire(7).expect("first");
        p1.release();
        assert!(!tracker.contains(&7));

        let _p2 = tracker.try_acquire(7).expect("second");
        assert!(tracker.contains(&7));
    }

    /// AG-07: `InFlightTracker<()>` で単一排他（旧 `bool` フラグ）を安全に管理できる。
    #[test]
    fn ag_07_unit_tracker_replaces_boolean_busy_flag() {
        let mut busy: InFlightTracker<()> = InFlightTracker::default();
        assert!(!busy.is_active());

        let permit = busy.try_acquire(()).expect("enter busy");
        assert!(busy.is_active());
        assert!(busy.try_acquire(()).is_none());

        permit.release();
        assert!(!busy.is_active());
        assert!(busy.try_acquire(()).is_some());
        // 戻り値を束縛せず即 Drop されたため、次の取得も成功する
        assert!(!busy.is_active());
    }
}
