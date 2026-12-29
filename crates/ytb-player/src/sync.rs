//! `Mutex` / `RwLock` / `Condvar` の汚染（poisoned）状態を回収して継続する共有ロックヘルパ。
//!
//! `std::sync` と `std::time` のみに依存する最底辺の下位共有層モジュールとし、
//! `ytb-player` の全層（他の下位共有層を含む）から循環依存なく利用する。
//! ホットパスでのオーバーヘッドと不要なログ出力・ヒープ確保を避けるため、
//! 各関数は `#[inline]` で `PoisonError::into_inner` による最小限の回収のみを行う。
//!
//! 注意: D3D11VA の排他や再入深度のように、汚染時の継続が未定義動作やデータ競合へ
//! 直結するロック（例: `ReentrantDeviceLock::state`）には本ヘルパを適用せず、
//! 意図的なフェイルストップを維持すること。

use std::sync::{Condvar, Mutex, MutexGuard, TryLockError, WaitTimeoutResult};
#[cfg(test)]
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

/// `Mutex` をロックし、汚染状態であっても保持中の値を回収して返す。
#[inline]
pub fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `Mutex` を非ブロッキングでロックし、競合中（`WouldBlock`）のみ `None` を返す。
/// 汚染状態（`Poisoned`）であっても保持中の値を回収して `Some` で返す。
#[inline]
pub fn try_lock_or_recover<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// `RwLock` の読み取りロックを取得し、汚染状態であっても保持中の値を回収して返す。
#[cfg(test)]
#[inline]
pub fn read_or_recover<T>(rwlock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rwlock
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `RwLock` の書き込みロックを取得し、汚染状態であっても保持中の値を回収して返す。
#[cfg(test)]
#[inline]
pub fn write_or_recover<T>(rwlock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rwlock
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `Condvar::wait` で待機し、汚染状態であってもロックガードを回収して返す。
#[inline]
pub fn wait_or_recover<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar
        .wait(guard)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `Condvar::wait_timeout` でタイムアウト付き待機し、汚染状態であっても結果を回収して返す。
#[inline]
pub fn wait_timeout_or_recover<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    dur: Duration,
) -> (MutexGuard<'a, T>, WaitTimeoutResult) {
    condvar
        .wait_timeout(guard, dur)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn poison_mutex<T: Send + 'static>(
        mutex: &Arc<Mutex<T>>,
        mutate: impl FnOnce(&mut T) + Send + 'static,
    ) {
        let cloned = Arc::clone(mutex);
        let handle = thread::spawn(move || {
            let mut guard = cloned.lock().unwrap_or_else(|e| e.into_inner());
            mutate(&mut guard);
            panic!("intentional poison");
        });
        assert!(handle.join().is_err());
        assert!(mutex.is_poisoned());
    }

    fn poison_rwlock<T: Send + Sync + 'static>(
        rwlock: &Arc<RwLock<T>>,
        mutate: impl FnOnce(&mut T) + Send + 'static,
    ) {
        let cloned = Arc::clone(rwlock);
        let handle = thread::spawn(move || {
            let mut guard = cloned.write().unwrap_or_else(|e| e.into_inner());
            mutate(&mut guard);
            panic!("intentional poison");
        });
        assert!(handle.join().is_err());
        assert!(rwlock.is_poisoned());
    }

    fn poison_pair(pair: &Arc<(Mutex<bool>, Condvar)>) {
        let cloned = Arc::clone(pair);
        let handle = thread::spawn(move || {
            let (lock, _) = &*cloned;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            panic!("intentional poison");
        });
        assert!(handle.join().is_err());
        assert!(pair.0.is_poisoned());
    }

    /// SYNC-01: 汚染された Mutex から値を回収して読み書きを継続できること。
    #[test]
    fn sync_01_lock_or_recover_reads_and_mutates_poisoned_mutex() {
        let mutex = Arc::new(Mutex::new(10_u32));
        poison_mutex(&mutex, |v| *v = 42);

        let mut guard = lock_or_recover(&mutex);
        assert_eq!(*guard, 42);
        *guard = 99;
        drop(guard);

        assert_eq!(*lock_or_recover(&mutex), 99);
    }

    /// SYNC-02: 汚染された RwLock から読み取り・書き込みの両方を回収して継続できること。
    #[test]
    fn sync_02_read_and_write_or_recover_handle_poisoned_rwlock() {
        let rwlock = Arc::new(RwLock::new(String::from("init")));
        poison_rwlock(&rwlock, |s| s.push_str("-poisoned"));

        assert_eq!(&*read_or_recover(&rwlock), "init-poisoned");
        write_or_recover(&rwlock).push_str("-recovered");
        assert_eq!(&*read_or_recover(&rwlock), "init-poisoned-recovered");
    }

    /// SYNC-03: 汚染された Mutex に対する wait_or_recover がパニックせず通知後にガードを回収できること。
    #[test]
    fn sync_03_wait_or_recover_recovers_after_notify_on_poisoned_mutex() {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let (lock, cvar) = &*pair;
        poison_pair(&pair);

        let notifier_pair = Arc::clone(&pair);
        let notifier = thread::spawn(move || {
            let (lock, cvar) = &*notifier_pair;
            let mut ready = lock_or_recover(lock);
            *ready = true;
            cvar.notify_one();
        });

        let mut ready = lock_or_recover(lock);
        while !*ready {
            ready = wait_or_recover(cvar, ready);
        }
        assert!(*ready);
        drop(ready);
        notifier.join().expect("notifier thread should finish");
    }

    /// SYNC-04: 汚染された Mutex に対する wait_timeout_or_recover が通知起床とタイムアウトの両方を回収できること。
    #[test]
    fn sync_04_wait_timeout_or_recover_handles_timeout_and_notify_on_poisoned_mutex() {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let (lock, cvar) = &*pair;
        poison_pair(&pair);

        let guard = lock_or_recover(lock);
        let (guard, timeout_result) =
            wait_timeout_or_recover(cvar, guard, Duration::from_millis(10));
        assert!(timeout_result.timed_out());
        drop(guard);

        let notifier_pair = Arc::clone(&pair);
        let notifier = thread::spawn(move || {
            let (lock, cvar) = &*notifier_pair;
            let mut ready = lock_or_recover(lock);
            *ready = true;
            cvar.notify_one();
        });

        let mut ready = lock_or_recover(lock);
        while !*ready {
            let (next_guard, result) = wait_timeout_or_recover(cvar, ready, Duration::from_secs(2));
            ready = next_guard;
            if result.timed_out() && !*ready {
                panic!("wait_timeout_or_recover timed out before notification");
            }
        }
        assert!(*ready);
        drop(ready);
        notifier.join().expect("notifier thread should finish");
    }

    /// SYNC-05: try_lock_or_recover が汚染済み Mutex を回収し、競合中のみ None を返すこと。
    #[test]
    fn sync_05_try_lock_or_recover_handles_poisoned_and_contended_mutex() {
        let mutex = Arc::new(Mutex::new(7_u32));
        poison_mutex(&mutex, |v| *v = 21);

        let guard = try_lock_or_recover(&mutex).expect("poisoned mutex should still be acquired");
        assert_eq!(*guard, 21);
        assert!(try_lock_or_recover(&mutex).is_none());
        drop(guard);
    }
}
