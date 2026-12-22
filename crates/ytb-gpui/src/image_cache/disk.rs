//! 圧縮済み原画像バイト列を永続保存するタイマーレス有界 LRU ディスクキャッシュ。

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

/// L2 ディスクキャッシュ剪定を起動する新規保存件数の間隔。
const DISK_PRUNE_EVERY_WRITES: u64 = 64;
/// L2 ディスクキャッシュ剪定の目標水準（上限の 80%）。
const DISK_PRUNE_TARGET_NUM: u64 = 4;
const DISK_PRUNE_TARGET_DEN: u64 = 5;
/// 読取時の mtime 更新を行う最小経過時間（書込増幅を抑止するため 24 時間）。
const DISK_TOUCH_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// 孤立した `.tmp-*.part` を削除対象とみなす経過時間（1 時間）。
const DISK_ORPHAN_TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// L2 キャッシュファイルの拡張子。
const DISK_CACHE_EXT: &str = "img";
const DISK_CACHE_EXT_SUFFIX: &str = ".img";

/// 剪定フラグ `pruning` をパニック時を含め必ず解除するガード。
pub(super) struct PruneGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for PruneGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// ゼロ依存の SHA-256（FIPS 180-4 準拠）で 32 バイトダイジェストを算出する。
fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((input.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() + 8) % 64 != 0 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub(super) fn sha256_hex(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(input.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub(super) fn is_orphan_tmp_name(name: &str) -> bool {
    name.starts_with(".tmp-") && name.ends_with(".part")
}

pub(super) fn is_cache_img_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(DISK_CACHE_EXT_SUFFIX) else {
        return false;
    };
    stem.len() == 64
        && stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// シンボリックリンク / ジャンクションを含まない実ディレクトリであるか確認する。
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

/// 再解析ポイント（symlink / NTFS リパースポイント）を追従せずにファイルを開く。
fn open_no_follow(opts: &mut std::fs::OpenOptions, path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

fn is_regular_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && !meta.file_type().is_symlink()
}

fn touch_file_mtime(path: &Path) {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    let Ok(file) = open_no_follow(&mut opts, path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if is_regular_file(&meta) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// 圧縮済み原画像バイト列を永続保存するタイマーレス有界 LRU ディスクキャッシュ。
///
/// - キーは URL の SHA-256（`<sha256>.img`）で外部クレートに依存しない
/// - 書込は同一ディレクトリの一時ファイル `.tmp-<pid>-<seq>.part` 経由のアトミック rename とし、
///   `rename` 失敗時は一時ファイルを削除して競合書き込み済み等を正常扱いする
/// - 定期タイマーは持たず、初回保存および一定保存件数ごとの遅延剪定と 1 時間超の孤立 `.tmp` 回収のみ行う
pub(super) struct DiskThumbCache {
    dir: PathBuf,
    max_bytes: u64,
    max_items: usize,
    max_single_file_bytes: usize,
    prune_every_writes: u64,
    touch_min_age: Duration,
    orphan_tmp_max_age: Duration,
    write_count: AtomicU64,
    tmp_seq: AtomicU64,
    pruning: Arc<AtomicBool>,
    pub(super) clear_epoch: AtomicU64,
    /// `self.dir` の作成済み確認キャッシュ（`NotFound` 発生時と `clear_all_with` 実行時に `false` へ戻す）。
    pub(super) dir_ensured: AtomicBool,
    #[cfg(test)]
    pub(super) create_dir_calls: AtomicU64,
    /// `write_entry` の最終 `epoch` 検査〜`rename`（read）と `clear_all` の世代更新〜削除完了（write）を排他する。
    pub(super) dir_lock: RwLock<()>,
}

impl DiskThumbCache {
    pub(super) fn new(
        dir: PathBuf,
        max_bytes: u64,
        max_items: usize,
        max_single_file_bytes: usize,
    ) -> Self {
        Self {
            dir,
            max_bytes,
            max_items,
            max_single_file_bytes,
            prune_every_writes: DISK_PRUNE_EVERY_WRITES,
            touch_min_age: DISK_TOUCH_MIN_AGE,
            orphan_tmp_max_age: DISK_ORPHAN_TMP_MAX_AGE,
            write_count: AtomicU64::new(0),
            tmp_seq: AtomicU64::new(0),
            pruning: Arc::new(AtomicBool::new(false)),
            clear_epoch: AtomicU64::new(0),
            dir_ensured: AtomicBool::new(false),
            #[cfg(test)]
            create_dir_calls: AtomicU64::new(0),
            dir_lock: RwLock::new(()),
        }
    }

    pub(super) fn current_epoch(&self) -> u64 {
        self.clear_epoch.load(Ordering::Acquire)
    }

    /// キャッシュディレクトリが実ディレクトリとして存在することを保証する。
    ///
    /// 作成済み確認後は `create_dir_all` を省略しつつ `symlink_metadata` で
    /// 実ディレクトリ検査を維持し、`NotFound` 時は `dir_ensured` を `false` へ戻して再作成する。
    fn ensure_real_dir(&self) -> bool {
        if self.dir_ensured.load(Ordering::Acquire) {
            match std::fs::symlink_metadata(&self.dir) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => return true,
                Ok(_) => return false,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.dir_ensured.store(false, Ordering::Release);
                }
                Err(_) => return false,
            }
        }
        #[cfg(test)]
        self.create_dir_calls.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = std::fs::create_dir_all(&self.dir) {
            tracing::debug!(error = %e, "サムネイル L2 キャッシュディレクトリ作成に失敗");
            return false;
        }
        if !is_real_dir(&self.dir) {
            return false;
        }
        self.dir_ensured.store(true, Ordering::Release);
        true
    }

    pub(super) fn entry_path(&self, url: &str) -> PathBuf {
        self.dir
            .join(format!("{}.{}", sha256_hex(url), DISK_CACHE_EXT))
    }

    /// 保存済みバイト列と更新時刻を読み取る。
    ///
    /// 再解析ポイント非追跡で開いた同一ハンドルから種別・サイズを検査し、
    /// `take(max_len + 1)` で読込量を物理制限する。破損・超過ファイルは自動削除して `None` を返す。
    pub(super) fn read_entry(&self, url: &str) -> Option<(Vec<u8>, Option<SystemTime>)> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.dir_ensured.store(false, Ordering::Release);
                return None;
            }
            _ => return None,
        }
        let path = self.entry_path(url);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        let file = open_no_follow(&mut opts, &path).ok()?;
        let meta = file.metadata().ok()?;
        if !is_regular_file(&meta) {
            return None;
        }
        let max_len = self.max_single_file_bytes as u64;
        if meta.len() == 0 || meta.len() > max_len {
            drop(file);
            self.remove_entry(url);
            return None;
        }
        let modified = meta.modified().ok();
        let cap = (meta.len() as usize).min(self.max_single_file_bytes);
        let mut bytes = Vec::with_capacity(cap);
        let read_res = file.take(max_len.saturating_add(1)).read_to_end(&mut bytes);
        if read_res.is_err() {
            return None;
        }
        if bytes.is_empty() || bytes.len() > self.max_single_file_bytes {
            self.remove_entry(url);
            return None;
        }
        Some((bytes, modified))
    }

    /// 最終更新から `touch_min_age`（既定 24 時間）以上経過している場合のみ `mtime` を更新する。
    pub(super) fn touch_if_stale(&self, url: &str, modified: Option<SystemTime>) {
        let Some(modified) = modified else {
            return;
        };
        let Ok(age) = SystemTime::now().duration_since(modified) else {
            return;
        };
        if age >= self.touch_min_age && is_real_dir(&self.dir) {
            touch_file_mtime(&self.entry_path(url));
        }
    }

    /// 破損またはデコード不能と判明したキャッシュファイルを削除する。
    pub(super) fn remove_entry(&self, url: &str) {
        if !is_real_dir(&self.dir) {
            return;
        }
        let path = self.entry_path(url);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if is_regular_file(&meta) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// 圧縮済み原画像バイト列をアトミックに保存する。
    ///
    /// 初回保存時または新規保存が一定間隔に達し、剪定を起動すべき場合は `true` を返す。
    pub(super) fn write_entry(&self, url: &str, bytes: &[u8], expected_epoch: u64) -> bool {
        if bytes.is_empty() || bytes.len() > self.max_single_file_bytes {
            return false;
        }
        if self.current_epoch() != expected_epoch {
            return false;
        }
        if !self.ensure_real_dir() {
            return false;
        }
        let target = self.entry_path(url);
        if std::fs::symlink_metadata(&target).is_ok() {
            return false;
        }
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .dir
            .join(format!(".tmp-{}-{seq}.part", std::process::id()));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(f) => f,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    self.dir_ensured.store(false, Ordering::Release);
                }
                tracing::debug!(error = %e, "サムネイル一時ファイル作成に失敗");
                return false;
            }
        };
        if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            tracing::debug!(error = %e, "サムネイル一時ファイル書込に失敗");
            return false;
        }
        drop(file);

        // 最終 epoch 検査と rename を dir_lock 読取側で保護し、clear_all との交錯復活を防ぐ
        let _dir_guard = self.dir_lock.read().unwrap_or_else(|e| e.into_inner());
        if self.current_epoch() != expected_epoch || !is_real_dir(&self.dir) {
            if matches!(
                std::fs::symlink_metadata(&self.dir),
                Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
            ) {
                self.dir_ensured.store(false, Ordering::Release);
            }
            let _ = std::fs::remove_file(&tmp_path);
            return false;
        }
        if std::fs::symlink_metadata(&target).is_ok() {
            let _ = std::fs::remove_file(&tmp_path);
            return false;
        }

        match std::fs::rename(&tmp_path, &target) {
            Ok(()) => {
                let count = self.write_count.fetch_add(1, Ordering::Relaxed) + 1;
                count == 1 || count.is_multiple_of(self.prune_every_writes.max(1))
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    self.dir_ensured.store(false, Ordering::Release);
                }
                let _ = std::fs::remove_file(&tmp_path);
                if e.kind() != std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(&target).is_err()
                {
                    tracing::debug!(error = %e, "サムネイル L2 キャッシュの rename に失敗");
                }
                false
            }
        }
    }

    /// 剪定の多重起動ガードを取得できた場合のみ `PruneGuard` を返す。
    pub(super) fn try_begin_prune(&self) -> Option<PruneGuard> {
        self.pruning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| PruneGuard {
                flag: Arc::clone(&self.pruning),
            })
    }

    /// 超過時に `mtime` 昇順で 80% 水準まで削除し、孤立 `.tmp-*.part` を掃除する。
    pub(super) fn prune_inner(&self) {
        if !is_real_dir(&self.dir) {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let now = SystemTime::now();
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes = 0u64;

        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_regular_file(&meta) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if is_orphan_tmp_name(name) {
                if let Ok(age) = now.duration_since(modified) {
                    if age >= self.orphan_tmp_max_age {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                continue;
            }
            if is_cache_img_name(name) {
                let len = meta.len();
                total_bytes = total_bytes.saturating_add(len);
                entries.push((path, len, modified));
            }
        }

        let mut total_items = entries.len();
        if total_bytes <= self.max_bytes && total_items <= self.max_items {
            return;
        }
        let target_bytes =
            self.max_bytes.saturating_mul(DISK_PRUNE_TARGET_NUM) / DISK_PRUNE_TARGET_DEN;
        let target_items =
            (self.max_items as u64).saturating_mul(DISK_PRUNE_TARGET_NUM) / DISK_PRUNE_TARGET_DEN;
        let target_items = target_items as usize;

        entries.sort_by_key(|(_, _, modified)| *modified);
        for (path, len, _) in entries {
            if total_bytes <= target_bytes && total_items <= target_items {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                total_items = total_items.saturating_sub(1);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn prune_if_idle(&self) {
        let Some(_guard) = self.try_begin_prune() else {
            return;
        };
        self.prune_inner();
    }

    /// キャッシュ済み `.img` ファイルの合計バイト数を返す（ディレクトリ未作成時は 0）。
    pub(super) fn total_bytes(&self) -> Result<u64, String> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Err("thumbnail cache dir is not a real directory".to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("stat thumbnail cache dir failed: {e}")),
        }
        let read_dir = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("read thumbnail cache dir failed: {e}")),
        };
        let mut total = 0u64;
        for entry in read_dir {
            let entry = entry.map_err(|e| format!("read thumbnail cache entry failed: {e}"))?;
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_regular_file(&meta) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_cache_img_name(name) {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    /// ディレクトリ内のキャッシュファイルと一時ファイルを全削除し、削除した合計バイト数を返す。
    #[cfg(test)]
    pub(super) fn clear_all(&self) -> Result<u64, String> {
        self.clear_all_with(|| {})
    }

    /// `dir_lock` 書込保持下で全削除を完了させ、`on_cleared_before_epoch`（L1 消去）を
    /// `clear_epoch` 更新より先に実行してから新世代を公開する。
    pub(super) fn clear_all_with<F: FnOnce()>(
        &self,
        on_cleared_before_epoch: F,
    ) -> Result<u64, String> {
        let _dir_guard = self.dir_lock.write().unwrap_or_else(|e| e.into_inner());
        let mut not_real_dir = false;
        let result = match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                match std::fs::read_dir(&self.dir) {
                    Ok(read_dir) => {
                        let mut removed_bytes = 0u64;
                        let mut first_err: Option<String> = None;
                        for entry in read_dir {
                            let entry = match entry {
                                Ok(e) => e,
                                Err(e) => {
                                    first_err.get_or_insert_with(|| {
                                        format!("read cache entry failed: {e}")
                                    });
                                    continue;
                                }
                            };
                            let path = entry.path();
                            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                                continue;
                            };
                            if !is_regular_file(&meta) {
                                continue;
                            }
                            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                                continue;
                            };
                            if !is_cache_img_name(name) && !is_orphan_tmp_name(name) {
                                continue;
                            }
                            match std::fs::remove_file(&path) {
                                Ok(()) => {
                                    if is_cache_img_name(name) {
                                        removed_bytes = removed_bytes.saturating_add(meta.len());
                                    }
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => {
                                    first_err.get_or_insert_with(|| {
                                        format!("remove cache file failed: {e}")
                                    });
                                }
                            }
                        }
                        if let Some(err) = first_err {
                            Err(err)
                        } else {
                            Ok(removed_bytes)
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
                    Err(e) => Err(format!("read thumbnail cache dir failed: {e}")),
                }
            }
            Ok(_) => {
                not_real_dir = true;
                Err("thumbnail cache dir is not a real directory".to_string())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(format!("stat thumbnail cache dir failed: {e}")),
        };
        // 実ディレクトリ検証に失敗した場合を除き、全削除完了後に L1 クリア -> clear_epoch 更新の順で
        // ロック解放直前に新世代を公開する。これにより (l1_epoch = N, write_epoch = N+1) の分裂と
        // 削除中タスクの L2 書戻しを防ぐ。
        if !not_real_dir {
            on_cleared_before_epoch();
            self.dir_ensured.store(false, Ordering::Release);
            self.clear_epoch.fetch_add(1, Ordering::AcqRel);
            self.write_count.store(0, Ordering::Relaxed);
        }
        result
    }
}
