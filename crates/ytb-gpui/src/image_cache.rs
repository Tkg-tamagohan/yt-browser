//! 二重有界（バイト上限＋枚数上限）LRU 画像キャッシュとバックグラウンド取得・デコード。
//!
//! - `HttpClients::no_redirect` の `reqwest::Client` を共用する
//! - 同時フェッチ上限（`Semaphore`）・in-flight 重複排除・1 枚サイズ上限・タイムアウトを強制する
//! - 外部ラスタ画像デコーダ（`decode_thumbnail_image` 等）は `ImageReader::limits` でソース寸法上限
//!   （`MAX_THUMB_SOURCE_DIM`）と最大割当バイト上限（`MAX_THUMB_DECODE_ALLOC_BYTES`）を設定して解凍爆弾
//!   （CWE-400）を遮断し、`DynamicImage::crop_imm` による中間フル複製ではなく `image::imageops::crop_imm` ビューを使う
//! - LRU エビクションまたはクリア時に追い出された `Arc<RenderImage>` を保持し、
//!   UI スレッドの `flush_evicted_gpu()` で `cx.drop_image()` により GPU テクスチャを解放する

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use gpui::{App, Image, ImageFormat, RenderImage, Window};
use tokio::sync::{broadcast, Semaphore};

/// `SvgRenderer` を型名露出させずにバックグラウンドデコードを行うためのクロージャ型。
pub type ImageDecoder =
    Arc<dyn Fn(ImageFormat, &[u8]) -> Result<Arc<RenderImage>, String> + Send + Sync>;

/// GPUI の `App` からスレッド安全な画像デコーダを生成する。
pub fn make_decoder(cx: &App) -> ImageDecoder {
    let svg = cx.svg_renderer();
    Arc::new(move |format: ImageFormat, bytes: &[u8]| {
        let img = Image::from_bytes(format, bytes.to_vec());
        img.to_image_data(svg.clone())
            .map_err(|e| format!("image decode failed: {e}"))
    })
}

/// サムネイル縮小デコード後の目標幅（16:9・高 DPI の 2x 描画を想定した 320x180）。
pub const THUMB_TARGET_WIDTH: u32 = 320;
/// サムネイル縮小デコード後の目標高さ（16:9・高 DPI の 2x 描画を想定した 320x180）。
pub const THUMB_TARGET_HEIGHT: u32 = 180;
/// サムネイル元画像の許容最大幅・高さ（ピクセル爆弾対策）。
pub const MAX_THUMB_SOURCE_DIM: u32 = 4096;
/// サムネイルデコード時の最大メモリ割当上限（64 MiB、ピクセル爆弾対策）。
pub const MAX_THUMB_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// 1 フレームあたりの GPU テクスチャ解放上限（コマ落ち抑止用チャンクサイズ）。
pub const MAX_EVICTED_GPU_FLUSH_PER_FRAME: usize = 32;
/// L2 ディスクサムネイルキャッシュの既定最大バイト数（64 MiB）。
pub const DEFAULT_DISK_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// L2 ディスクサムネイルキャッシュの既定最大枚数（2,000 枚）。
pub const DEFAULT_DISK_CACHE_MAX_ITEMS: usize = 2_000;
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

/// 任意アスペクト比の画像寸法から中央 16:9 クロップ矩形 `(x, y, width, height)` を計算する。
///
/// 4:3 レターボックス画像の上下黒帯や超横長画像の左右余白を整数演算のみで除去する。
pub fn compute_16_9_center_crop(src_w: u32, src_h: u32) -> Result<(u32, u32, u32, u32), String> {
    if src_w == 0 || src_h == 0 {
        return Err(format!("invalid image dimensions: {src_w}x{src_h}"));
    }
    let lhs = src_w as u64 * 9;
    let rhs = src_h as u64 * 16;
    if lhs == rhs {
        Ok((0, 0, src_w, src_h))
    } else if lhs < rhs {
        let crop_w = src_w;
        let crop_h = ((src_w as u64 * 9 + 8) / 16).clamp(1, src_h as u64) as u32;
        let x = 0;
        let y = (src_h - crop_h) / 2;
        Ok((x, y, crop_w, crop_h))
    } else {
        let crop_h = src_h;
        let crop_w = ((src_h as u64 * 16 + 4) / 9).clamp(1, src_w as u64) as u32;
        let x = (src_w - crop_w) / 2;
        let y = 0;
        Ok((x, y, crop_w, crop_h))
    }
}

/// RGBA8 バイト列をインプレースで BGRA8 へ変換する（4 バイト単位で R/B チャンネルを入れ替え）。
///
/// 連続スライスを固定長 4 バイトチャンク（`as_chunks_mut::<4>()`）＋ 32-bit レーン演算で走査し、
/// baseline x86_64 SSE2 を含む環境で LLVM の SIMD 自動ベクトル化を可能にする。
pub fn swap_rgba_to_bgra_in_place(bytes: &mut [u8]) {
    let (pixels, _) = bytes.as_chunks_mut::<4>();
    for px in pixels {
        let v = u32::from_le_bytes(*px);
        let swapped = (v & 0xFF00_FF00) | ((v & 0x00FF_0000) >> 16) | ((v & 0x0000_00FF) << 16);
        *px = swapped.to_le_bytes();
    }
}

/// ラスタ形式のサムネイル画像バイト列をデコードし、中央 16:9 クロップ・必要時縮小・BGRA 変換を行う。
fn decode_thumbnail_bytes(format: ImageFormat, bytes: &[u8]) -> Result<Arc<RenderImage>, String> {
    let fmt = match format {
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Webp => image::ImageFormat::WebP,
        ImageFormat::Gif => image::ImageFormat::Gif,
        ImageFormat::Bmp => image::ImageFormat::Bmp,
        other => return Err(format!("unsupported thumbnail image format: {other:?}")),
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMB_SOURCE_DIM);
    limits.max_image_height = Some(MAX_THUMB_SOURCE_DIM);
    limits.max_alloc = Some(MAX_THUMB_DECODE_ALLOC_BYTES);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("thumbnail decode failed: {e}"))?;
    let (src_w, src_h) = (decoded.width(), decoded.height());
    let (x, y, cw, ch) = compute_16_9_center_crop(src_w, src_h)?;
    let mut rgba = if cw > THUMB_TARGET_WIDTH || ch > THUMB_TARGET_HEIGHT {
        let view = image::imageops::crop_imm(&decoded, x, y, cw, ch);
        image::imageops::resize(
            &*view,
            THUMB_TARGET_WIDTH,
            THUMB_TARGET_HEIGHT,
            image::imageops::FilterType::CatmullRom,
        )
    } else if x == 0 && y == 0 && cw == src_w && ch == src_h {
        decoded.into_rgba8()
    } else {
        image::imageops::crop_imm(&decoded, x, y, cw, ch).to_image()
    };
    // GPUI の RenderImage は BGRA8 前提のため R と B を入れ替える
    swap_rgba_to_bgra_in_place(rgba.as_mut());
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// ラスタ形式のサムネイル画像をデコードし、中央 16:9 クロップ・必要時縮小・BGRA 変換を行う。
pub fn decode_thumbnail_image(img: &Image) -> Result<Arc<RenderImage>, String> {
    decode_thumbnail_bytes(img.format(), img.bytes())
}

/// サムネイル用のスレッド安全な画像デコーダを生成する。
///
/// ラスタ形式（PNG/JPEG/WebP/GIF/BMP）は 16:9 中央クロップ付きでデコードし、
/// SVG 等の非ラスタ形式は汎用デコーダ（`make_decoder`）へフォールバックする。
pub fn make_thumbnail_decoder(cx: &App) -> ImageDecoder {
    let fallback = make_decoder(cx);
    Arc::new(move |format: ImageFormat, bytes: &[u8]| match format {
        ImageFormat::Png
        | ImageFormat::Jpeg
        | ImageFormat::Webp
        | ImageFormat::Gif
        | ImageFormat::Bmp => decode_thumbnail_bytes(format, bytes),
        _ => fallback(format, bytes),
    })
}

/// 画像キャッシュの既定制限値。
#[derive(Clone, Debug)]
pub struct ImageCacheConfig {
    /// キャッシュ全体の最大バイト数（デコード済み推定サイズ基準）。
    pub max_bytes: usize,
    /// キャッシュ全体の最大枚数。
    pub max_items: usize,
    /// バックグラウンド HTTP 取得の最大同時並列数。
    pub max_concurrent_fetches: usize,
    /// 1 枚の画像ダウンロードの最大バイト数。
    pub max_single_image_bytes: usize,
    /// 1 枚の画像取得タイムアウト。
    pub fetch_timeout: Duration,
    /// L2 ディスクキャッシュの保存ディレクトリ（`None` の場合はメモリのみ）。
    pub disk_cache_dir: Option<PathBuf>,
    /// L2 ディスクキャッシュの最大合計バイト数（圧縮済み原画像バイト基準）。
    pub disk_max_bytes: u64,
    /// L2 ディスクキャッシュの最大枚数。
    pub disk_max_items: usize,
}

impl Default for ImageCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 48 * 1024 * 1024,
            max_items: 192,
            max_concurrent_fetches: 6,
            max_single_image_bytes: 8 * 1024 * 1024,
            fetch_timeout: Duration::from_secs(10),
            disk_cache_dir: None,
            disk_max_bytes: DEFAULT_DISK_CACHE_MAX_BYTES,
            disk_max_items: DEFAULT_DISK_CACHE_MAX_ITEMS,
        }
    }
}

/// キャッシュ統計のスナップショット。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCacheStats {
    pub items: usize,
    pub max_items: usize,
    pub bytes: usize,
    pub max_bytes: usize,
    pub evictions: u64,
}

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

/// 先頭マジックバイトから画像フォーマットを判定する。
pub fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        return Some(ImageFormat::Bmp);
    }
    None
}

/// サムネイル取得エラー。
///
/// キャンセル（タスク中断・Leader 離脱・セマフォ閉鎖）と実失敗（HTTP エラー・許可リスト拒否・
/// サイズ超過・デコード失敗）を明確に分離し、キャンセル時の永久空欄化を防ぐ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThumbFetchError {
    /// 取得キャンセル（`ThumbnailTracker::failed` へは登録しない）。
    Cancelled,
    /// 実失敗（フォールバック試行および失敗履歴登録の対象）。
    Failed(String),
}

impl std::fmt::Display for ThumbFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("thumbnail fetch cancelled"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ThumbFetchError {}

/// HTTP 応答ボディ未指定時の初期バッファ容量（32 KiB）。
const INITIAL_IMAGE_BUF_CAP: usize = 32 * 1024;
/// Content-Length 事前確保の安全上限（512 KiB）。
const MAX_PREALLOC_IMAGE_BUF_CAP: usize = 512 * 1024;
/// デコード用セマフォの最大並列数（HTTP I/O と独立に CPU デコードを制限）。
const MAX_CONCURRENT_DECODES: usize = 4;

type InFlightMap = HashMap<
    String,
    (
        u64,
        broadcast::Sender<Result<Arc<RenderImage>, ThumbFetchError>>,
    ),
>;

/// `Leader` Future が途中キャンセル（drop / abort）されても `in_flight` から
/// 同一 `flight_id` のエントリだけを確実に除去するための RAII ガード。
struct InFlightGuard {
    map: Arc<Mutex<InFlightMap>>,
    key: String,
    flight_id: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            if map
                .get(&self.key)
                .is_some_and(|(id, _)| *id == self.flight_id)
            {
                map.remove(&self.key);
            }
        }
    }
}

/// 剪定フラグ `pruning` をパニック時を含め必ず解除するガード。
struct PruneGuard {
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

fn sha256_hex(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(input.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn is_orphan_tmp_name(name: &str) -> bool {
    name.starts_with(".tmp-") && name.ends_with(".part")
}

fn is_cache_img_name(name: &str) -> bool {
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
struct DiskThumbCache {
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
    clear_epoch: AtomicU64,
    /// `self.dir` の作成済み確認キャッシュ（`NotFound` 発生時と `clear_all_with` 実行時に `false` へ戻す）。
    dir_ensured: AtomicBool,
    #[cfg(test)]
    create_dir_calls: AtomicU64,
    /// `write_entry` の最終 `epoch` 検査〜`rename`（read）と `clear_all` の世代更新〜削除完了（write）を排他する。
    dir_lock: RwLock<()>,
}

impl DiskThumbCache {
    fn new(dir: PathBuf, max_bytes: u64, max_items: usize, max_single_file_bytes: usize) -> Self {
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

    fn current_epoch(&self) -> u64 {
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

    fn entry_path(&self, url: &str) -> PathBuf {
        self.dir
            .join(format!("{}.{}", sha256_hex(url), DISK_CACHE_EXT))
    }

    /// 保存済みバイト列と更新時刻を読み取る。
    ///
    /// 再解析ポイント非追跡で開いた同一ハンドルから種別・サイズを検査し、
    /// `take(max_len + 1)` で読込量を物理制限する。破損・超過ファイルは自動削除して `None` を返す。
    fn read_entry(&self, url: &str) -> Option<(Vec<u8>, Option<SystemTime>)> {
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
    fn touch_if_stale(&self, url: &str, modified: Option<SystemTime>) {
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
    fn remove_entry(&self, url: &str) {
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
    fn write_entry(&self, url: &str, bytes: &[u8], expected_epoch: u64) -> bool {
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
    fn try_begin_prune(&self) -> Option<PruneGuard> {
        self.pruning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| PruneGuard {
                flag: Arc::clone(&self.pruning),
            })
    }

    /// 超過時に `mtime` 昇順で 80% 水準まで削除し、孤立 `.tmp-*.part` を掃除する。
    fn prune_inner(&self) {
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
    fn prune_if_idle(&self) {
        let Some(_guard) = self.try_begin_prune() else {
            return;
        };
        self.prune_inner();
    }

    /// キャッシュ済み `.img` ファイルの合計バイト数を返す（ディレクトリ未作成時は 0）。
    fn total_bytes(&self) -> Result<u64, String> {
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
    fn clear_all(&self) -> Result<u64, String> {
        self.clear_all_with(|| {})
    }

    /// `dir_lock` 書込保持下で全削除を完了させ、`on_cleared_before_epoch`（L1 消去）を
    /// `clear_epoch` 更新より先に実行してから新世代を公開する。
    fn clear_all_with<F: FnOnce()>(&self, on_cleared_before_epoch: F) -> Result<u64, String> {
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

/// GPU テクスチャ解放連動付きの二重有界 LRU 画像キャッシュ。
#[derive(Clone)]
pub struct ImageCache {
    config: ImageCacheConfig,
    http: reqwest::Client,
    store: Arc<Mutex<LruStore<Arc<RenderImage>>>>,
    evicted_gpu: Arc<Mutex<Vec<Arc<RenderImage>>>>,
    gpu_flush_scheduled: Arc<AtomicBool>,
    in_flight: Arc<Mutex<InFlightMap>>,
    /// `InFlightGuard` が新世代 Leader のエントリを誤削除しないための単調増加 ID。
    next_flight_id: Arc<AtomicU64>,
    /// HTTP ダウンロード専用セマフォ（デコード前に即解放して I/O パイプラインを詰まらせない）。
    http_semaphore: Arc<Semaphore>,
    /// CPU ラスタデコード専用セマフォ（同時デコードによるスレッド枯渇・フレーム遅延を抑止）。
    decode_semaphore: Arc<Semaphore>,
    /// 任意有効の L2 ディスクサムネイルキャッシュ（隔離パス配下）。
    disk: Option<Arc<DiskThumbCache>>,
    /// `clear()` 実行後に進行中タスクが旧画像を L1 へ再格納するのを防ぐ世代番号。
    l1_epoch: Arc<AtomicU64>,
}

impl ImageCache {
    pub fn new(http: reqwest::Client, config: ImageCacheConfig) -> Self {
        let http_limit = config.max_concurrent_fetches.max(1);
        let decode_limit = http_limit.clamp(1, MAX_CONCURRENT_DECODES);
        let disk = config.disk_cache_dir.clone().map(|dir| {
            Arc::new(DiskThumbCache::new(
                dir,
                config.disk_max_bytes,
                config.disk_max_items,
                config.max_single_image_bytes,
            ))
        });
        Self {
            store: Arc::new(Mutex::new(LruStore::new(
                config.max_bytes,
                config.max_items,
            ))),
            evicted_gpu: Arc::new(Mutex::new(Vec::new())),
            gpu_flush_scheduled: Arc::new(AtomicBool::new(false)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            next_flight_id: Arc::new(AtomicU64::new(0)),
            http_semaphore: Arc::new(Semaphore::new(http_limit)),
            decode_semaphore: Arc::new(Semaphore::new(decode_limit)),
            disk,
            l1_epoch: Arc::new(AtomicU64::new(0)),
            config,
            http,
        }
    }

    /// 共有 HTTP クライアントの複製を返す（検証用の小容量キャッシュ生成等に利用）。
    pub fn http_client(&self) -> reqwest::Client {
        self.http.clone()
    }

    /// キャッシュ済みの画像を取得する（ヒット時は LRU 順序を更新）。
    pub fn get(&self, key: &str) -> Option<Arc<RenderImage>> {
        self.store.lock().ok()?.get(key)
    }

    /// 可視帯などの保護対象キー集合を更新する（追い出し時に非保護キーを優先させる）。
    pub fn set_protected_keys(&self, keys: HashSet<String>) {
        if let Ok(mut store) = self.store.lock() {
            store.set_protected_keys(keys);
        }
    }

    /// キャッシュ統計を返す。
    pub fn stats(&self) -> ImageCacheStats {
        self.store
            .lock()
            .map(|s| s.stats())
            .unwrap_or(ImageCacheStats {
                max_items: self.config.max_items,
                max_bytes: self.config.max_bytes,
                ..Default::default()
            })
    }

    /// バイト列をデコードしてキャッシュへ登録する（テスト・埋め込み画像・ローカル検証用）。
    pub fn insert_encoded_bytes(
        &self,
        key: impl Into<String>,
        bytes: Vec<u8>,
        decoder: &ImageDecoder,
    ) -> Result<Arc<RenderImage>, String> {
        let key = key.into();
        let (render_img, decoded_bytes) = decode_to_render_image(&bytes, decoder)?;
        self.store_decoded(key, render_img.clone(), decoded_bytes);
        Ok(render_img)
    }

    /// URL からバックグラウンドで画像を取得・デコードし、キャッシュへ格納して返す（テスト専用）。
    ///
    /// 本番コードからは URL 検証コールバック必須の `fetch_or_get_validated` のみを使用する。
    /// - 既にキャッシュ済みなら即座に返す
    /// - 同一 URL が取得中なら in-flight へ合流して重複 HTTP 取得を抑止する
    /// - `Semaphore` で同時取得数を制限し、1 枚サイズ上限とタイムアウトを強制する
    #[cfg(test)]
    async fn fetch_or_get(
        &self,
        url: String,
        decoder: ImageDecoder,
    ) -> Result<Arc<RenderImage>, ThumbFetchError> {
        self.fetch_or_get_validated(url, decoder, |_| true).await
    }

    /// URL 検証コールバック付きで画像を取得・デコードしてキャッシュへ格納する。
    /// 送信前および応答 URL の双方を検証し、非許可ホストへの遷移を拒否する。
    pub async fn fetch_or_get_validated(
        &self,
        url: String,
        decoder: ImageDecoder,
        allow_url: fn(&str) -> bool,
    ) -> Result<Arc<RenderImage>, ThumbFetchError> {
        if !allow_url(&url) {
            return Err(ThumbFetchError::Failed(
                "image URL rejected by allowlist".to_string(),
            ));
        }
        if let Some(hit) = self.get(&url) {
            return Ok(hit);
        }

        enum FlightRole {
            Leader {
                tx: broadcast::Sender<Result<Arc<RenderImage>, ThumbFetchError>>,
                guard: InFlightGuard,
            },
            Follower(broadcast::Receiver<Result<Arc<RenderImage>, ThumbFetchError>>),
        }

        let role = {
            let mut map = self
                .in_flight
                .lock()
                .map_err(|_| ThumbFetchError::Failed("in_flight lock poisoned".to_string()))?;
            if let Some((_, tx)) = map.get(&url) {
                FlightRole::Follower(tx.subscribe())
            } else {
                let (tx, _rx) = broadcast::channel(4);
                let flight_id = self.next_flight_id.fetch_add(1, Ordering::Relaxed);
                map.insert(url.clone(), (flight_id, tx.clone()));
                FlightRole::Leader {
                    tx,
                    guard: InFlightGuard {
                        map: Arc::clone(&self.in_flight),
                        key: url.clone(),
                        flight_id,
                    },
                }
            }
        };

        match role {
            FlightRole::Follower(mut rx) => match rx.recv().await {
                Ok(res) => res,
                // Leader が途中キャンセル（drop / abort）された場合、Follower 側も Cancelled 扱いとし
                // 呼び出し元の failed 集合へ誤登録されないようにする
                Err(broadcast::error::RecvError::Closed)
                | Err(broadcast::error::RecvError::Lagged(_)) => Err(ThumbFetchError::Cancelled),
            },
            FlightRole::Leader { tx, guard } => {
                let result = self.fetch_decode_and_store(&url, decoder, allow_url).await;
                drop(guard);
                let _ = tx.send(result.clone());
                result
            }
        }
    }

    async fn fetch_decode_and_store(
        &self,
        url: &str,
        decoder: ImageDecoder,
        allow_url: fn(&str) -> bool,
    ) -> Result<Arc<RenderImage>, ThumbFetchError> {
        // 0. L2 ディスクキャッシュを参照する（呼び出し元で allow_url 検証済み）。
        // ヒット時も必ず decode_to_render_image（ImageReader::limits 付き）を通し、
        // 破損時は自動削除して HTTP 取得へフォールバックする。
        let l1_epoch = self.l1_epoch.load(Ordering::Acquire);
        let write_epoch = self.disk.as_ref().map(|d| d.current_epoch());
        if let Some(disk) = self.disk.clone() {
            let _decode_permit = self
                .decode_semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ThumbFetchError::Cancelled)?;
            let dec = Arc::clone(&decoder);
            let hit_url = url.to_string();
            let hit_disk = Arc::clone(&disk);
            let decoded = tokio::task::spawn_blocking(move || {
                let (disk_bytes, modified) = hit_disk.read_entry(&hit_url)?;
                match decode_to_render_image(&disk_bytes, &dec) {
                    Ok(res) => {
                        hit_disk.touch_if_stale(&hit_url, modified);
                        Some(res)
                    }
                    Err(_) => {
                        hit_disk.remove_entry(&hit_url);
                        None
                    }
                }
            })
            .await;
            drop(_decode_permit);
            if let Ok(Some((render_img, decoded_bytes))) = decoded {
                if !self.store_decoded_if_epoch(
                    url.to_string(),
                    render_img.clone(),
                    decoded_bytes,
                    l1_epoch,
                ) {
                    return Err(ThumbFetchError::Cancelled);
                }
                return Ok(render_img);
            }
        }

        // 1. HTTP ダウンロード区間のみ HTTP セマフォを占有し、受信完了と同時に解放する
        let bytes =
            {
                let _http_permit = self
                    .http_semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| ThumbFetchError::Cancelled)?;

                let max_bytes = self.config.max_single_image_bytes;
                let http = self.http.clone();
                let req_url = url.to_string();

                tokio::time::timeout(self.config.fetch_timeout, async move {
                    let mut resp = http.get(&req_url).send().await.map_err(|e| {
                        ThumbFetchError::Failed(format!("image HTTP request failed: {e}"))
                    })?;
                    if !resp.status().is_success() {
                        return Err(ThumbFetchError::Failed(format!(
                            "image HTTP status {}",
                            resp.status()
                        )));
                    }
                    if !allow_url(resp.url().as_str()) {
                        return Err(ThumbFetchError::Failed(
                            "image response URL rejected by allowlist".to_string(),
                        ));
                    }
                    let initial_cap = if let Some(cl) = resp.content_length() {
                        let cl_usize = usize::try_from(cl).unwrap_or(usize::MAX);
                        if cl_usize > max_bytes {
                            return Err(ThumbFetchError::Failed(format!(
                                "image content-length {cl} exceeds limit {max_bytes}"
                            )));
                        }
                        cl_usize.min(MAX_PREALLOC_IMAGE_BUF_CAP)
                    } else {
                        INITIAL_IMAGE_BUF_CAP.min(max_bytes)
                    };
                    let mut buf = Vec::with_capacity(initial_cap);
                    while let Some(chunk) = resp.chunk().await.map_err(|e| {
                        ThumbFetchError::Failed(format!("image chunk read failed: {e}"))
                    })? {
                        if buf.len().saturating_add(chunk.len()) > max_bytes {
                            return Err(ThumbFetchError::Failed(format!(
                                "image body exceeds limit {max_bytes}"
                            )));
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    Ok::<Vec<u8>, ThumbFetchError>(buf)
                })
                .await
                .map_err(|_| ThumbFetchError::Failed("image fetch timed out".to_string()))??
            };

        // 2. CPU デコード区間は独立したデコードセマフォで同時実行数を制御する
        let _decode_permit = self
            .decode_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ThumbFetchError::Cancelled)?;

        let disk_for_write = self.disk.clone();
        let write_url = url.to_string();
        let (render_img, decoded_bytes, should_prune) = tokio::task::spawn_blocking(move || {
            let (render_img, decoded_bytes) = decode_to_render_image(&bytes, &decoder)?;
            let should_prune = match (disk_for_write, write_epoch) {
                (Some(disk), Some(epoch)) => disk.write_entry(&write_url, &bytes, epoch),
                _ => false,
            };
            Ok::<(Arc<RenderImage>, usize, bool), String>((render_img, decoded_bytes, should_prune))
        })
        .await
        .map_err(|e| {
            if e.is_cancelled() {
                ThumbFetchError::Cancelled
            } else {
                ThumbFetchError::Failed(format!("image decode task join error: {e}"))
            }
        })?
        .map_err(ThumbFetchError::Failed)?;

        drop(_decode_permit);
        if should_prune {
            self.spawn_disk_prune();
        }
        if !self.store_decoded_if_epoch(
            url.to_string(),
            render_img.clone(),
            decoded_bytes,
            l1_epoch,
        ) {
            return Err(ThumbFetchError::Cancelled);
        }
        Ok(render_img)
    }

    /// 剪定をバックグラウンド `spawn_blocking` で 1 重起動する（定期タイマーなし）。
    fn spawn_disk_prune(&self) {
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let Some(guard) = disk.try_begin_prune() else {
            return;
        };
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            disk.prune_inner();
        });
    }

    /// L2 ディスクキャッシュの使用バイト数を返す（無効時・未作成時は `0`）。
    pub fn disk_cache_bytes(&self) -> Result<u64, String> {
        match &self.disk {
            Some(disk) => disk.total_bytes(),
            None => Ok(0),
        }
    }

    /// L2 ディスクキャッシュと L1 メモリキャッシュ（`in_flight` 含む）を世代整合を保って全消去する。
    ///
    /// `DiskThumbCache::dir_lock` 書込保持下で L2 全削除 → L1 消去 → `clear_epoch` 更新の順に
    /// 実行し、削除完了前に新世代が露出する問題と削除中タスクの L2 書戻しを防ぐ。
    pub fn clear_disk_and_memory(&self) -> Result<u64, String> {
        match &self.disk {
            Some(disk) => disk.clear_all_with(|| self.clear()),
            None => {
                self.clear();
                Ok(0)
            }
        }
    }

    /// L2 ディスクキャッシュを全削除し、削除した合計バイト数を返す（無効時は `0`）。
    #[cfg(test)]
    pub fn clear_disk(&self) -> Result<u64, String> {
        match &self.disk {
            Some(disk) => disk.clear_all(),
            None => Ok(0),
        }
    }

    fn store_decoded(&self, key: String, render_img: Arc<RenderImage>, decoded_bytes: usize) {
        let evicted = match self.store.lock() {
            Ok(mut store) => store.insert(key, render_img, decoded_bytes),
            Err(_) => Vec::new(),
        };
        if !evicted.is_empty() {
            if let Ok(mut queue) = self.evicted_gpu.lock() {
                queue.extend(evicted);
            }
        }
    }

    fn store_decoded_if_epoch(
        &self,
        key: String,
        render_img: Arc<RenderImage>,
        decoded_bytes: usize,
        expected_l1_epoch: u64,
    ) -> bool {
        let evicted = match self.store.lock() {
            Ok(mut store) => {
                if self.l1_epoch.load(Ordering::Acquire) != expected_l1_epoch {
                    return false;
                }
                store.insert(key, render_img, decoded_bytes)
            }
            Err(_) => return false,
        };
        if !evicted.is_empty() {
            if let Ok(mut queue) = self.evicted_gpu.lock() {
                queue.extend(evicted);
            }
        }
        true
    }

    /// キャッシュと in-flight 登録を全消去し、保持していた画像を GPU 解放キューへ移す。
    pub fn clear(&self) {
        let evicted = match self.store.lock() {
            Ok(mut store) => {
                self.l1_epoch.fetch_add(1, Ordering::AcqRel);
                if let Ok(mut in_flight) = self.in_flight.lock() {
                    in_flight.clear();
                }
                store.clear()
            }
            Err(_) => {
                self.l1_epoch.fetch_add(1, Ordering::AcqRel);
                if let Ok(mut in_flight) = self.in_flight.lock() {
                    in_flight.clear();
                }
                Vec::new()
            }
        };
        if !evicted.is_empty() {
            if let Ok(mut queue) = self.evicted_gpu.lock() {
                queue.extend(evicted);
            }
        }
    }

    /// エビクトまたはクリアされた画像の GPU テクスチャを UI スレッド上で解放する。
    ///
    /// 1 フレームあたりの解放枚数は [`MAX_EVICTED_GPU_FLUSH_PER_FRAME`]（32 枚）を上限とし、
    /// 解放後も残余がある場合のみ `window.on_next_frame` で次フレーム継続を 1 回予約する。
    /// キューが空のときは `on_next_frame` を予約しない。
    pub fn flush_evicted_gpu(&self, window: &mut Window, cx: &mut App) -> usize {
        let (count, schedule_cache) =
            self.flush_evicted_gpu_with(|img| cx.drop_image(img, Some(window)));
        if let Some(cache) = schedule_cache {
            window.on_next_frame(move |window, cx| {
                cache.finish_scheduled_gpu_flush(window, cx);
            });
        }
        count
    }

    fn finish_scheduled_gpu_flush(&self, window: &mut Window, cx: &mut App) -> usize {
        self.gpu_flush_scheduled.store(false, Ordering::Release);
        self.flush_evicted_gpu(window, cx)
    }

    fn flush_evicted_gpu_with<D>(&self, mut drop_image: D) -> (usize, Option<ImageCache>)
    where
        D: FnMut(Arc<RenderImage>),
    {
        let (chunk, has_remaining) = match self.evicted_gpu.lock() {
            Ok(mut queue) => {
                let take_len = queue.len().min(MAX_EVICTED_GPU_FLUSH_PER_FRAME);
                let chunk: Vec<Arc<RenderImage>> = queue.drain(..take_len).collect();
                let has_remaining = !queue.is_empty();
                (chunk, has_remaining)
            }
            Err(_) => (Vec::new(), false),
        };
        let count = chunk.len();
        for img in chunk {
            drop_image(img);
        }
        let schedule_cache =
            if has_remaining && !self.gpu_flush_scheduled.swap(true, Ordering::AcqRel) {
                Some(self.clone())
            } else {
                None
            };
        (count, schedule_cache)
    }
}

fn decode_to_render_image(
    bytes: &[u8],
    decoder: &ImageDecoder,
) -> Result<(Arc<RenderImage>, usize), String> {
    let format = detect_image_format(bytes)
        .ok_or_else(|| "unsupported or unrecognized image format".to_string())?;
    let encoded_len = bytes.len();
    let render_img = decoder(format, bytes)?;
    // RenderImage の先頭フレーム実寸法からデコード済みバイト数（BGRA8 = 4B/px）を見積もる
    let size = render_img.size(0);
    let pixel_bytes = (size.width.0.max(0) as usize)
        .saturating_mul(size.height.0.max(0) as usize)
        .saturating_mul(4)
        .saturating_mul(render_img.frame_count().max(1));
    let estimated_bytes = pixel_bytes.max(encoded_len).max(1);
    Ok((render_img, estimated_bytes))
}

/// 動作確認・テスト用に単色 BMP（24bit）バイト列を外部依存なしで生成する。
pub fn generate_solid_bmp(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
    let row_stride = (width as usize * 3).div_ceil(4) * 4;
    let pixel_data_size = row_stride * height as usize;
    let file_size = 54 + pixel_data_size;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&24u16.to_le_bytes()); // bpp
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // Pixel rows (BGR + padding)
    let pad = row_stride - (width as usize * 3);
    for _ in 0..height {
        for _ in 0..width {
            out.push(b);
            out.push(g);
            out.push(r);
        }
        out.resize(out.len() + pad, 0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_enforces_both_item_and_byte_limits() {
        let mut store: LruStore<u32> = LruStore::new(100, 3);
        assert!(store.insert("a".into(), 1, 40).is_empty());
        assert!(store.insert("b".into(), 2, 40).is_empty());
        // "a" を参照して LRU 末尾へ昇格
        assert_eq!(store.get("a"), Some(1));
        // "c" (40B) を入れると 120B > 100B となり、最も古い "b" が追い出される
        let evicted = store.insert("c".into(), 3, 40);
        assert_eq!(evicted, vec![2]);
        assert_eq!(store.stats().items, 2);
        assert_eq!(store.stats().bytes, 80);
        assert_eq!(store.stats().evictions, 1);

        // 枚数上限 3 を超える挿入（10B x 2）で最古の "a" が追い出される
        assert!(store.insert("d".into(), 4, 10).is_empty());
        let evicted2 = store.insert("e".into(), 5, 10);
        assert_eq!(evicted2, vec![1]);
        assert_eq!(store.stats().items, 3);
        assert!(store.stats().bytes <= 100);
    }

    #[test]
    fn lru_overwrite_reuses_slots_and_preserves_order_after_clear() {
        let mut store: LruStore<u32> = LruStore::new(100, 2);
        assert!(store.insert("a".into(), 10, 30).is_empty());
        assert!(store.insert("b".into(), 20, 30).is_empty());
        // 既存キー上書きは旧値を返し、evictions を増やさず MRU へ昇格する
        let prev = store.insert("a".into(), 11, 40);
        assert_eq!(prev, vec![10]);
        assert_eq!(store.stats().items, 2);
        assert_eq!(store.stats().bytes, 70);
        assert_eq!(store.stats().evictions, 0);

        // "c" 挿入で最古の "b" が追い出され、スロットが再利用される
        let evicted = store.insert("c".into(), 30, 40);
        assert_eq!(evicted, vec![20]);
        assert_eq!(store.get("b"), None);
        assert_eq!(store.get("a"), Some(11));

        let cleared = store.clear();
        assert_eq!(cleared.len(), 2);
        assert_eq!(store.stats().items, 0);
        assert_eq!(store.stats().bytes, 0);
        assert!(store.insert("d".into(), 40, 25).is_empty());
        assert_eq!(store.get("d"), Some(40));
    }

    #[test]
    fn detect_image_format_recognizes_magic_headers() {
        assert_eq!(
            detect_image_format(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            detect_image_format(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(ImageFormat::Webp)
        );
        assert_eq!(
            detect_image_format(&generate_solid_bmp(4, 4, 255, 0, 0)),
            Some(ImageFormat::Bmp)
        );
        assert_eq!(detect_image_format(b"not an image"), None);
    }

    #[tokio::test]
    async fn leader_abort_releases_in_flight_and_unblocks_follower_and_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_accepted_tx, first_accepted_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // 1 回目の接続: ヘッダだけ読んで応答せず Leader キャンセルまで保持する
            let (mut sock1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock1.read(&mut buf).await;
            let _ = first_accepted_tx.send(());

            // 2 回目の接続: 即座に 404 を返して再取得がデッドロックせず完了することを確認
            let (mut sock2, _) = listener.accept().await.unwrap();
            let _ = sock2.read(&mut buf).await;
            let _ = sock2
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .await;
            drop(sock1);
        });

        let http = ytb_core::util::http::HttpClients::new().unwrap().standard;
        let cache = ImageCache::new(
            http,
            ImageCacheConfig {
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );
        let url = format!("http://{addr}/thumb.bmp");
        let decoder: ImageDecoder = Arc::new(|_, _| Err("unused".to_string()));

        // Leader 起動
        let leader_cache = cache.clone();
        let leader_url = url.clone();
        let leader_dec = Arc::clone(&decoder);
        let leader =
            tokio::spawn(async move { leader_cache.fetch_or_get(leader_url, leader_dec).await });

        // サーバが Leader の接続を受理した時点で Follower を合流させる
        first_accepted_rx.await.unwrap();
        let follower_cache = cache.clone();
        let follower_url = url.clone();
        let follower_dec = Arc::clone(&decoder);
        let follower = tokio::spawn(async move {
            follower_cache
                .fetch_or_get(follower_url, follower_dec)
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Leader を途中キャンセル（abort）
        leader.abort();
        let _ = leader.await;

        // Follower が永久待機せず Cancelled として解放されること（実失敗と区別）
        let follower_res = tokio::time::timeout(Duration::from_secs(2), follower)
            .await
            .expect("follower must not deadlock")
            .unwrap();
        assert_eq!(follower_res.unwrap_err(), ThumbFetchError::Cancelled);

        // 同一 URL の再取得が新しい Leader として実行・完了し、HTTP 404 は Failed となること
        let retry_res =
            tokio::time::timeout(Duration::from_secs(2), cache.fetch_or_get(url, decoder))
                .await
                .expect("retry must not deadlock");
        assert!(
            matches!(retry_res, Err(ThumbFetchError::Failed(ref msg)) if msg.contains("404")),
            "expected Failed(404), got {retry_res:?}"
        );

        let _ = server.await;
    }

    /// 上下黒帯（レターボックス）付きの 24bit BMP をテスト用に生成する。
    fn generate_letterboxed_bmp(
        width: u32,
        height: u32,
        bar_height: u32,
        r: u8,
        g: u8,
        b: u8,
    ) -> Vec<u8> {
        let row_stride = (width as usize * 3).div_ceil(4) * 4;
        let pixel_data_size = row_stride * height as usize;
        let file_size = 54 + pixel_data_size;
        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(pixel_data_size as u32).to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let pad = row_stride - (width as usize * 3);
        // BMP は下から上へ格納される（row 0 が最下行）
        for row in 0..height {
            let is_bar = row < bar_height || row >= height.saturating_sub(bar_height);
            let (pr, pg, pb) = if is_bar { (0, 0, 0) } else { (r, g, b) };
            for _ in 0..width {
                out.push(pb);
                out.push(pg);
                out.push(pr);
            }
            out.resize(out.len() + pad, 0);
        }
        out
    }

    #[test]
    fn crop_16_9_handles_standard_extreme_and_invalid_sizes() {
        assert_eq!(compute_16_9_center_crop(1280, 720), Ok((0, 0, 1280, 720)));
        assert_eq!(compute_16_9_center_crop(480, 360), Ok((0, 45, 480, 270)));
        assert_eq!(compute_16_9_center_crop(640, 480), Ok((0, 60, 640, 360)));
        assert_eq!(compute_16_9_center_crop(120, 90), Ok((0, 11, 120, 68)));
        assert_eq!(compute_16_9_center_crop(1, 1), Ok((0, 0, 1, 1)));
        assert_eq!(compute_16_9_center_crop(10, 1000), Ok((0, 497, 10, 6)));
        assert_eq!(
            compute_16_9_center_crop(2560, 1080),
            Ok((320, 0, 1920, 1080))
        );
        assert_eq!(compute_16_9_center_crop(1000, 10), Ok((491, 0, 18, 10)));
        assert!(compute_16_9_center_crop(0, 10).is_err());
        assert!(compute_16_9_center_crop(10, 0).is_err());
    }

    #[test]
    fn thumbnail_decoder_strips_4_3_bars_swaps_bgra_and_avoids_upscale() {
        // 1. 480x360 BMP（上下 45px 黒帯・中央 RGB=(220, 110, 40)）→ 黒帯除去＋320x180 縮小＋BGRA 変換
        let bmp_4_3 = generate_letterboxed_bmp(480, 360, 45, 220, 110, 40);
        let img_4_3 = Image::from_bytes(ImageFormat::Bmp, bmp_4_3);
        let render_4_3 = decode_thumbnail_image(&img_4_3).expect("480x360 decode");
        let size_4_3 = render_4_3.size(0);
        assert_eq!(size_4_3.width.0, THUMB_TARGET_WIDTH as i32);
        assert_eq!(size_4_3.height.0, THUMB_TARGET_HEIGHT as i32);
        let bytes_4_3 = render_4_3.as_bytes(0).expect("480x360 bytes");
        // 先頭行・中央・末尾行のいずれも黒帯ではなく BGRA=(40, 110, 220, 255) であること
        let expected_bgra = [40u8, 110, 220, 255];
        assert_eq!(&bytes_4_3[0..4], &expected_bgra);
        let center_offset = ((90 * THUMB_TARGET_WIDTH + 160) * 4) as usize;
        assert_eq!(&bytes_4_3[center_offset..center_offset + 4], &expected_bgra);
        let last_offset = bytes_4_3.len() - 4;
        assert_eq!(&bytes_4_3[last_offset..last_offset + 4], &expected_bgra);

        // 2. 1280x720 → 320x180 縮小
        let bmp_hd = generate_solid_bmp(1280, 720, 10, 20, 30);
        let render_hd =
            decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_hd)).expect("hd");
        assert_eq!(render_hd.size(0).width.0, THUMB_TARGET_WIDTH as i32);
        assert_eq!(render_hd.size(0).height.0, THUMB_TARGET_HEIGHT as i32);

        // 3. 160x120 → 160x90（拡大抑止）
        let bmp_small = generate_solid_bmp(160, 120, 200, 100, 50);
        let render_small =
            decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_small)).expect("small");
        assert_eq!(render_small.size(0).width.0, 160);
        assert_eq!(render_small.size(0).height.0, 90);
        let bytes_small = render_small.as_bytes(0).expect("small bytes");
        assert_eq!(&bytes_small[0..4], &[50, 100, 200, 255]);

        // 4. 1x1 → 1x1 維持
        let bmp_1x1 = generate_solid_bmp(1, 1, 15, 25, 35);
        let render_1x1 =
            decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_1x1)).expect("1x1");
        assert_eq!(render_1x1.size(0).width.0, 1);
        assert_eq!(render_1x1.size(0).height.0, 1);
        let bytes_1x1 = render_1x1.as_bytes(0).expect("1x1 bytes");
        assert_eq!(bytes_1x1, &[35, 25, 15, 255]);
    }

    #[test]
    fn thumbnail_decoder_enforces_dimension_limits_and_preserves_exact_16_9_small() {
        // THUMB-01: 縮小不要かつ 16:9 完全一致（320x180）はクロップ複製なしでそのまま BGRA 変換される
        let bmp_exact = generate_solid_bmp(THUMB_TARGET_WIDTH, THUMB_TARGET_HEIGHT, 180, 90, 45);
        let render_exact = decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_exact))
            .expect("320x180 exact decode");
        assert_eq!(render_exact.size(0).width.0, THUMB_TARGET_WIDTH as i32);
        assert_eq!(render_exact.size(0).height.0, THUMB_TARGET_HEIGHT as i32);
        let bytes_exact = render_exact.as_bytes(0).expect("320x180 bytes");
        assert_eq!(&bytes_exact[0..4], &[45, 90, 180, 255]);
        let last_offset = bytes_exact.len() - 4;
        assert_eq!(
            &bytes_exact[last_offset..last_offset + 4],
            &[45, 90, 180, 255]
        );

        // THUMB-02: MAX_THUMB_SOURCE_DIM 境界内（4096x1）は許容される
        let bmp_max_w = generate_solid_bmp(MAX_THUMB_SOURCE_DIM, 1, 12, 34, 56);
        let render_max_w = decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_max_w))
            .expect("4096x1 within limit");
        assert_eq!(render_max_w.size(0).height.0, 1);

        // THUMB-03: 幅超過（4097x1）はデコード制限で Err 拒否される
        let bmp_over_w = generate_solid_bmp(MAX_THUMB_SOURCE_DIM + 1, 1, 1, 2, 3);
        let err_over_w = decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_over_w))
            .expect_err("4097x1 must be rejected");
        assert!(
            err_over_w.contains("thumbnail decode failed"),
            "unexpected error: {err_over_w}"
        );

        // THUMB-04: 高さ超過（1x4097）はデコード制限で Err 拒否される
        let bmp_over_h = generate_solid_bmp(1, MAX_THUMB_SOURCE_DIM + 1, 1, 2, 3);
        let err_over_h = decode_thumbnail_image(&Image::from_bytes(ImageFormat::Bmp, bmp_over_h))
            .expect_err("1x4097 must be rejected");
        assert!(
            err_over_h.contains("thumbnail decode failed"),
            "unexpected error: {err_over_h}"
        );
    }

    #[test]
    fn lru_protected_keys_evict_unprotected_before_older_protected() {
        let mut store: LruStore<u32> = LruStore::new(100, 3);
        assert!(store.insert("p1".into(), 1, 40).is_empty());
        assert!(store.insert("u1".into(), 2, 40).is_empty());
        // "p1" は "u1" より古い（tail）が保護中
        store.set_protected_keys(HashSet::from(["p1".to_string()]));
        // "u2" (40B) 挿入で 120B > 100B となるが、非保護の "u1" が先に追い出され "p1" が残留する
        let evicted = store.insert("u2".into(), 3, 40);
        assert_eq!(evicted, vec![2]);
        assert_eq!(store.get("u1"), None);
        assert_eq!(store.get("p1"), Some(1));
        assert_eq!(store.get("u2"), Some(3));
        assert_eq!(store.stats().items, 2);
        assert_eq!(store.stats().bytes, 80);
        assert_eq!(store.stats().evictions, 1);

        // 枚数上限超過でも同様に古い保護キーを温存し非保護キーを優先追い出しする
        let mut item_store: LruStore<u32> = LruStore::new(1000, 2);
        assert!(item_store.insert("p1".into(), 10, 10).is_empty());
        assert!(item_store.insert("u1".into(), 20, 10).is_empty());
        item_store.set_protected_keys(HashSet::from(["p1".to_string()]));
        let evicted_item = item_store.insert("p2".into(), 30, 10);
        assert_eq!(evicted_item, vec![20]);
        assert_eq!(item_store.get("p1"), Some(10));
        assert_eq!(item_store.get("u1"), None);
        assert_eq!(item_store.get("p2"), Some(30));
        assert_eq!(item_store.stats().evictions, 1);
    }

    #[test]
    fn lru_clearing_protected_keys_restores_normal_eviction() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(
            http,
            ImageCacheConfig {
                max_items: 2,
                max_bytes: 1024 * 1024,
                ..ImageCacheConfig::default()
            },
        );
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let bmp = generate_solid_bmp(16, 9, 10, 20, 30);

        cache
            .insert_encoded_bytes("k1", bmp.clone(), &decoder)
            .unwrap();
        cache
            .insert_encoded_bytes("k2", bmp.clone(), &decoder)
            .unwrap();
        cache.set_protected_keys(HashSet::from(["k1".to_string()]));

        // 保護中は古い "k1" が温存され "k2" が追い出される
        cache
            .insert_encoded_bytes("k3", bmp.clone(), &decoder)
            .unwrap();
        assert!(cache.get("k2").is_none());
        assert!(cache.get("k3").is_some());
        // 注意: k1 を get すると MRU に昇格するため、k1 が tail のまま保護解除する
        // 先に k3 を get して MRU 側へ置き、k1 が tail である状態を明示する
        assert!(cache.get("k3").is_some());
        assert_eq!(cache.stats().evictions, 1);

        // 保護解除後は通常の LRU に戻り、最古の "k1" が追い出される
        cache.set_protected_keys(HashSet::new());
        cache.insert_encoded_bytes("k4", bmp, &decoder).unwrap();
        assert!(cache.get("k1").is_none());
        assert!(cache.get("k3").is_some());
        assert!(cache.get("k4").is_some());
        assert_eq!(cache.stats().items, 2);
        assert_eq!(cache.stats().evictions, 2);
        assert_eq!(cache.evicted_gpu.lock().unwrap().len(), 2);
    }

    #[test]
    fn lru_all_protected_falls_back_to_tail_and_collects_evicted_gpu() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let bmp = generate_solid_bmp(16, 9, 40, 80, 120);

        // 1. 枚数上限超過: 全件保護状態でも tail フォールバックで max_items を厳守し evicted_gpu へ回収される
        let item_cache = ImageCache::new(
            http.clone(),
            ImageCacheConfig {
                max_items: 2,
                max_bytes: 1024 * 1024,
                ..ImageCacheConfig::default()
            },
        );
        item_cache.set_protected_keys(HashSet::from([
            "k1".to_string(),
            "k2".to_string(),
            "k3".to_string(),
        ]));
        item_cache
            .insert_encoded_bytes("k1", bmp.clone(), &decoder)
            .unwrap();
        item_cache
            .insert_encoded_bytes("k2", bmp.clone(), &decoder)
            .unwrap();
        item_cache
            .insert_encoded_bytes("k3", bmp.clone(), &decoder)
            .unwrap();

        let item_stats = item_cache.stats();
        assert_eq!(item_stats.items, 2);
        assert!(item_stats.items <= item_stats.max_items);
        assert!(item_stats.bytes <= item_stats.max_bytes);
        assert_eq!(item_stats.evictions, 1);
        assert!(item_cache.get("k1").is_none());
        assert!(item_cache.get("k2").is_some());
        assert!(item_cache.get("k3").is_some());
        assert_eq!(item_cache.evicted_gpu.lock().unwrap().len(), 1);

        // 2. バイト上限超過: 16x9 BGRA = 576B/枚、max_bytes = 1200B（2 枚=1152B まで）で全件保護時も上限厳守
        let byte_cache = ImageCache::new(
            http,
            ImageCacheConfig {
                max_items: 10,
                max_bytes: 1200,
                ..ImageCacheConfig::default()
            },
        );
        byte_cache.set_protected_keys(HashSet::from([
            "b1".to_string(),
            "b2".to_string(),
            "b3".to_string(),
        ]));
        byte_cache
            .insert_encoded_bytes("b1", bmp.clone(), &decoder)
            .unwrap();
        byte_cache
            .insert_encoded_bytes("b2", bmp.clone(), &decoder)
            .unwrap();
        byte_cache
            .insert_encoded_bytes("b3", bmp, &decoder)
            .unwrap();

        let byte_stats = byte_cache.stats();
        assert_eq!(byte_stats.items, 2);
        assert!(byte_stats.bytes <= byte_stats.max_bytes);
        assert_eq!(byte_stats.evictions, 1);
        assert!(byte_cache.get("b1").is_none());
        assert!(byte_cache.get("b2").is_some());
        assert!(byte_cache.get("b3").is_some());
        assert_eq!(byte_cache.evicted_gpu.lock().unwrap().len(), 1);
    }

    #[test]
    fn swap_rgba_to_bgra_matches_reference_pixels_mut() {
        // 空・端数バイト境界（末尾の 4 バイト未満は不変）
        let mut empty: Vec<u8> = Vec::new();
        swap_rgba_to_bgra_in_place(&mut empty);
        assert!(empty.is_empty());

        let mut trailing = vec![10, 20, 30, 40, 50, 60, 70];
        swap_rgba_to_bgra_in_place(&mut trailing);
        assert_eq!(trailing, vec![30, 20, 10, 40, 50, 60, 70]);

        // 1px・非 SIMD 倍数（17px）・実サムネイル寸法（320x180）で pixels_mut 参照実装と完全一致する
        for (w, h) in [
            (1u32, 1u32),
            (17, 1),
            (THUMB_TARGET_WIDTH, THUMB_TARGET_HEIGHT),
        ] {
            let len = (w * h * 4) as usize;
            let raw: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(37).wrapping_add(13)) & 0xFF) as u8)
                .collect();

            let mut expected = image::RgbaImage::from_raw(w, h, raw.clone()).expect("rgba buf");
            for px in expected.pixels_mut() {
                px.0.swap(0, 2);
            }

            let mut actual = image::RgbaImage::from_raw(w, h, raw).expect("rgba buf");
            swap_rgba_to_bgra_in_place(actual.as_mut());

            assert_eq!(actual.as_raw(), expected.as_raw(), "mismatch for {w}x{h}");
        }
    }

    /// IMG-GPU-01: `ImageCacheConfig::default()` が 192 枚 / 48 MiB かつ 320x180 RGBA 容量不変条件を満たすことを検証する。
    #[test]
    fn img_gpu_01_default_config_matches_48mib_192_invariants() {
        let cfg = ImageCacheConfig::default();
        assert_eq!(cfg.max_items, 192);
        assert_eq!(cfg.max_bytes, 48 * 1024 * 1024);
        let per_thumb_bytes = (THUMB_TARGET_WIDTH as usize) * (THUMB_TARGET_HEIGHT as usize) * 4;
        assert!(cfg.max_bytes >= cfg.max_items * per_thumb_bytes);
    }

    /// IMG-GPU-02: `flush_evicted_gpu_with` は空キュー時および 32 枚ちょうど解放時に次フレーム継続を予約しないことを検証する。
    #[test]
    fn img_gpu_02_flush_evicted_gpu_empty_and_exact_chunk_boundary_do_not_schedule() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(
            http,
            ImageCacheConfig {
                max_items: 64,
                max_bytes: 1024 * 1024,
                ..ImageCacheConfig::default()
            },
        );
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let bmp = generate_solid_bmp(16, 9, 10, 20, 30);

        // 空キュー時は解放 0 件かつ次フレーム予約なし
        let mut dropped = 0usize;
        let (count, next) = cache.flush_evicted_gpu_with(|_| dropped += 1);
        assert_eq!(count, 0);
        assert_eq!(dropped, 0);
        assert!(next.is_none());
        assert!(!cache.gpu_flush_scheduled.load(Ordering::Acquire));

        // 32 枚ちょうど（上限境界）では 1 回で全解放され次フレーム予約なし
        for idx in 0..MAX_EVICTED_GPU_FLUSH_PER_FRAME {
            cache
                .insert_encoded_bytes(format!("k-{idx}"), bmp.clone(), &decoder)
                .unwrap();
        }
        cache.clear();
        assert_eq!(
            cache.evicted_gpu.lock().unwrap().len(),
            MAX_EVICTED_GPU_FLUSH_PER_FRAME
        );

        let (count, next) = cache.flush_evicted_gpu_with(|_| dropped += 1);
        assert_eq!(count, MAX_EVICTED_GPU_FLUSH_PER_FRAME);
        assert_eq!(dropped, MAX_EVICTED_GPU_FLUSH_PER_FRAME);
        assert!(next.is_none());
        assert!(cache.evicted_gpu.lock().unwrap().is_empty());
        assert!(!cache.gpu_flush_scheduled.load(Ordering::Acquire));
    }

    /// IMG-GPU-03: 32 枚超のエビクトキューが 32 枚チャンク単位で FIFO 解放され、
    /// 残余がある間のみ次フレーム継続（重複予約抑止付き）が発火することを検証する。
    #[test]
    fn img_gpu_03_flush_evicted_gpu_chunks_at_32_and_continues_until_empty() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(
            http,
            ImageCacheConfig {
                max_items: 1,
                max_bytes: 1024 * 1024,
                ..ImageCacheConfig::default()
            },
        );
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let bmp = generate_solid_bmp(16, 9, 50, 60, 70);

        // 71 件挿入 -> max_items=1 のため 70 件が evicted_gpu へ蓄積される
        for idx in 0..71 {
            cache
                .insert_encoded_bytes(format!("evict-{idx}"), bmp.clone(), &decoder)
                .unwrap();
        }
        let expected_ptrs: Vec<usize> = cache
            .evicted_gpu
            .lock()
            .unwrap()
            .iter()
            .map(Arc::as_ptr)
            .map(|p| p as usize)
            .collect();
        assert_eq!(expected_ptrs.len(), 70);

        let mut dropped_ptrs = Vec::new();

        // 1 フレーム目: 32 枚解放し、残余 38 枚のため継続を 1 回予約
        let (c1, next1) =
            cache.flush_evicted_gpu_with(|img| dropped_ptrs.push(Arc::as_ptr(&img) as usize));
        assert_eq!(c1, 32);
        assert_eq!(cache.evicted_gpu.lock().unwrap().len(), 38);
        let scheduled_cache = next1.expect("remaining items should schedule next frame");
        assert!(cache.gpu_flush_scheduled.load(Ordering::Acquire));

        // 予約消化前の再呼び出しでは 32 枚解放するが重複予約は増やさない
        let (c2, next2) =
            cache.flush_evicted_gpu_with(|img| dropped_ptrs.push(Arc::as_ptr(&img) as usize));
        assert_eq!(c2, 32);
        assert_eq!(cache.evicted_gpu.lock().unwrap().len(), 6);
        assert!(next2.is_none());

        // 予約済み継続コールバック実行（フラグ解除後に残り 6 枚を解放し、再予約なし）
        scheduled_cache
            .gpu_flush_scheduled
            .store(false, Ordering::Release);
        let (c3, next3) = scheduled_cache
            .flush_evicted_gpu_with(|img| dropped_ptrs.push(Arc::as_ptr(&img) as usize));
        assert_eq!(c3, 6);
        assert!(next3.is_none());
        assert!(cache.evicted_gpu.lock().unwrap().is_empty());
        assert!(!cache.gpu_flush_scheduled.load(Ordering::Acquire));
        assert_eq!(dropped_ptrs, expected_ptrs);

        // 純粋なフレーム継続チェーン（32 -> 32 -> 7 -> 完了）でも完了時に停止することを確認
        for idx in 0..71 {
            cache
                .insert_encoded_bytes(format!("chain-{idx}"), bmp.clone(), &decoder)
                .unwrap();
        }
        // 前回 1 件だけ store に残っているため 71 件追加で合計 71 件追い出し
        assert_eq!(cache.evicted_gpu.lock().unwrap().len(), 71);
        let mut chain_counts = Vec::new();
        let mut chain_scheduled = 0usize;

        let (first, mut pending) = cache.flush_evicted_gpu_with(|_| {});
        chain_counts.push(first);
        if pending.is_some() {
            chain_scheduled += 1;
        }
        while let Some(next_cache) = pending.take() {
            next_cache
                .gpu_flush_scheduled
                .store(false, Ordering::Release);
            let (n, next) = next_cache.flush_evicted_gpu_with(|_| {});
            chain_counts.push(n);
            if next.is_some() {
                chain_scheduled += 1;
            }
            pending = next;
        }
        assert_eq!(chain_counts, vec![32, 32, 7]);
        assert_eq!(chain_scheduled, 2);
        assert!(cache.evicted_gpu.lock().unwrap().is_empty());
        assert!(!cache.gpu_flush_scheduled.load(Ordering::Acquire));
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ytb-disk-thumb-test-{}-{label}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[tokio::test]
    async fn disk_cache_l2_hit_avoids_http_and_checks_allowlist_first() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = TempDirGuard::new("l2-hit");
        let bmp = generate_solid_bmp(16, 9, 10, 120, 220);
        let bmp_for_srv = bmp.clone();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_for_srv = Arc::clone(&http_hits);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_for_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bmp_for_srv.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&bmp_for_srv).await;
            }
        });

        let url = format!("http://{addr}/thumb.bmp");
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&decode_calls);
        let decoder: ImageDecoder = Arc::new(move |format, bytes| {
            dc.fetch_add(1, Ordering::SeqCst);
            decode_thumbnail_bytes(format, bytes)
        });

        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache1 = ImageCache::new(
            http.clone(),
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );

        // 初回は HTTP 取得 + デコード + L2 保存
        let _img1 = cache1
            .fetch_or_get_validated(url.clone(), Arc::clone(&decoder), |_| true)
            .await
            .unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert_eq!(decode_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache1.disk_cache_bytes().unwrap(), bmp.len() as u64);

        // 別インスタンスで再起動後を再現し、allowlist 拒否が L2 参照より先に働くことを確認
        let cache2 = ImageCache::new(
            http,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );
        let rejected = cache2
            .fetch_or_get_validated(url.clone(), Arc::clone(&decoder), |_| false)
            .await;
        assert!(matches!(rejected, Err(ThumbFetchError::Failed(_))));
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert_eq!(decode_calls.load(Ordering::SeqCst), 1);

        // allowlist 許可時は L2 ヒットし、HTTP 取得 0 回で decode_to_render_image を通る
        let _img2 = cache2
            .fetch_or_get_validated(url, Arc::clone(&decoder), |_| true)
            .await
            .unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert_eq!(decode_calls.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test]
    async fn disk_cache_corrupt_and_oversized_entries_fallback_to_http() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = TempDirGuard::new("corrupt");
        let bmp = generate_solid_bmp(16, 9, 200, 50, 80);
        let bmp_for_srv = bmp.clone();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_for_srv = Arc::clone(&http_hits);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_for_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bmp_for_srv.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&bmp_for_srv).await;
            }
        });

        let url = format!("http://{addr}/broken.bmp");
        let disk = DiskThumbCache::new(dir.path().to_path_buf(), 64 * 1024, 100, bmp.len() + 64);
        // 破損バイト列を事前配置
        std::fs::write(disk.entry_path(&url), b"not-an-image").unwrap();

        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(
            http,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                max_single_image_bytes: bmp.len() + 64,
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let _img = cache
            .fetch_or_get_validated(url.clone(), decoder, |_| true)
            .await
            .unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(disk.entry_path(&url)).unwrap(), bmp);

        // サイズ超過ファイルは read_entry で自動削除される
        let oversized_url = "https://i.ytimg.com/vi/aaaaaaaaaaa/hqdefault.jpg";
        std::fs::write(disk.entry_path(oversized_url), vec![0u8; bmp.len() + 128]).unwrap();
        assert!(disk.read_entry(oversized_url).is_none());
        assert!(!disk.entry_path(oversized_url).exists());

        server.abort();
    }

    #[test]
    fn disk_cache_atomic_write_existing_and_clear_epoch_guard() {
        let dir = TempDirGuard::new("atomic");
        let disk = DiskThumbCache::new(dir.path().to_path_buf(), 1024 * 1024, 100, 1024 * 1024);
        let url = "https://i.ytimg.com/vi/bbbbbbbbbbb/hqdefault.jpg";
        let epoch0 = disk.current_epoch();

        // 初回書込は count == 1 のため剪定トリガ true を返す。2 回目の同一 URL 書込は宛先既存で false
        assert!(disk.write_entry(url, b"first", epoch0));
        assert!(!disk.write_entry(url, b"second", epoch0));
        assert_eq!(std::fs::read(disk.entry_path(url)).unwrap(), b"first");
        let tmp_count = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| is_orphan_tmp_name(&e.file_name().to_string_lossy()))
            .count();
        assert_eq!(tmp_count, 0);

        // clear_all 後に古い epoch の書込は復活しない
        let removed = disk.clear_all().unwrap();
        assert_eq!(removed, 5);
        assert!(!disk.write_entry(url, b"stale", epoch0));
        assert!(!disk.entry_path(url).exists());

        // clear_all が dir_lock の write を保持している間、write_entry はブロックし、
        // 完了後（epoch 更新後）に旧 epoch 書込を拒否する
        let disk_arc = Arc::new(disk);
        let epoch1 = disk_arc.current_epoch();
        let write_guard = disk_arc.dir_lock.write().unwrap();
        let worker_disk = Arc::clone(&disk_arc);
        let handle = std::thread::spawn(move || worker_disk.write_entry(url, b"raced", epoch1));
        std::thread::sleep(Duration::from_millis(30));
        disk_arc.clear_epoch.fetch_add(1, Ordering::AcqRel);
        drop(write_guard);
        assert!(!handle.join().unwrap());
        assert!(!disk_arc.entry_path(url).exists());
    }

    #[test]
    fn disk_cache_prune_to_80_percent_cleans_stale_tmp_and_touches_old_mtime() {
        let dir = TempDirGuard::new("prune");
        let now = SystemTime::now();
        let disk = DiskThumbCache::new(dir.path().to_path_buf(), 100, 4, 1024);

        // 5 枚 × 25 バイト = 125 バイト（枚数・バイト上限ともに超過）
        // 目標 80%: 80 バイト かつ 3 枚以下（3 枚 × 25 = 75 バイト）
        for i in 0..5u64 {
            let p = dir.path().join(format!("{i:064x}.img"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(25).unwrap();
            f.set_modified(now - Duration::from_secs(1000 - i * 10))
                .unwrap();
        }
        // 1 時間超の孤立 tmp は削除、新しい tmp は保持
        let stale_tmp = dir.path().join(".tmp-100-1.part");
        let fresh_tmp = dir.path().join(".tmp-100-2.part");
        std::fs::File::create(&stale_tmp)
            .unwrap()
            .set_modified(now - Duration::from_secs(3 * 60 * 60))
            .unwrap();
        std::fs::File::create(&fresh_tmp)
            .unwrap()
            .set_modified(now - Duration::from_secs(60))
            .unwrap();

        disk.prune_if_idle();

        let remaining_imgs: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| is_cache_img_name(n))
            .collect();
        assert_eq!(remaining_imgs.len(), 3);
        assert!(dir.path().join(format!("{:064x}.img", 4)).exists());
        assert!(dir.path().join(format!("{:064x}.img", 3)).exists());
        assert!(dir.path().join(format!("{:064x}.img", 2)).exists());
        assert!(!stale_tmp.exists());
        assert!(fresh_tmp.exists());

        // 24 時間超の古い mtime は更新され、新しい mtime は更新されない
        let touch_url = "https://i.ytimg.com/vi/ccccccccccc/hqdefault.jpg";
        let touch_path = disk.entry_path(touch_url);
        let old_time = now - Duration::from_secs(25 * 60 * 60);
        std::fs::File::create(&touch_path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        disk.touch_if_stale(touch_url, Some(old_time));
        let after_old = std::fs::metadata(&touch_path).unwrap().modified().unwrap();
        assert!(after_old > old_time + Duration::from_secs(60 * 60));

        let recent_time = now - Duration::from_secs(60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&touch_path)
            .unwrap()
            .set_modified(recent_time)
            .unwrap();
        disk.touch_if_stale(touch_url, Some(recent_time));
        let after_recent = std::fs::metadata(&touch_path).unwrap().modified().unwrap();
        assert_eq!(after_recent, recent_time);
    }

    #[test]
    fn disk_cache_clear_disk_preserves_unrelated_files() {
        let dir = TempDirGuard::new("clear");
        let cache = ImageCache::new(
            ytb_core::util::http::HttpClients::new()
                .unwrap()
                .no_redirect,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                ..ImageCacheConfig::default()
            },
        );
        let img_a = dir.path().join(format!("{:064x}.img", 1));
        let non_hash_img = dir.path().join("custom.img");
        let tmp_a = dir.path().join(".tmp-99-1.part");
        let keep = dir.path().join("keep.txt");
        std::fs::write(&img_a, vec![1u8; 42]).unwrap();
        std::fs::write(&non_hash_img, vec![3u8; 7]).unwrap();
        std::fs::write(&tmp_a, vec![2u8; 10]).unwrap();
        std::fs::write(&keep, b"stay").unwrap();

        assert_eq!(cache.disk_cache_bytes().unwrap(), 42);
        let removed = cache.clear_disk().unwrap();
        assert_eq!(removed, 42);
        assert_eq!(cache.disk_cache_bytes().unwrap(), 0);
        assert!(!img_a.exists());
        assert!(!tmp_a.exists());
        assert!(non_hash_img.exists());
        assert!(keep.exists());

        // l1_epoch が進んだ後の旧世代 store_decoded_if_epoch は false を返し L1 へ再格納されない
        let bmp = generate_solid_bmp(16, 9, 10, 20, 30);
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let (render_img, decoded_bytes) = decode_to_render_image(&bmp, &decoder).unwrap();
        let stale_epoch = cache.l1_epoch.load(Ordering::Acquire);
        cache.clear();
        assert!(!cache.store_decoded_if_epoch(
            "https://i.ytimg.com/vi/ddddddddddd/hqdefault.jpg".to_string(),
            render_img,
            decoded_bytes,
            stale_epoch,
        ));
        assert_eq!(cache.stats().items, 0);
    }

    #[test]
    fn disk_cache_clear_disk_and_memory_updates_l1_before_disk_epoch() {
        let dir = TempDirGuard::new("clear-order");
        let cache = ImageCache::new(
            ytb_core::util::http::HttpClients::new()
                .unwrap()
                .no_redirect,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                ..ImageCacheConfig::default()
            },
        );
        let disk = cache.disk.as_ref().unwrap();
        let url = "https://i.ytimg.com/vi/eeeeeeeeeee/hqdefault.jpg";
        let initial_disk_epoch = disk.current_epoch();
        let initial_l1_epoch = cache.l1_epoch.load(Ordering::Acquire);
        std::fs::write(disk.entry_path(url), b"payload").unwrap();

        let mut observed_disk_epoch_during_l1_clear = None;
        let removed = disk
            .clear_all_with(|| {
                // on_cleared_before_epoch の時点では clear_epoch はまだ旧世代のままであること
                observed_disk_epoch_during_l1_clear = Some(disk.current_epoch());
                cache.clear();
            })
            .unwrap();
        assert_eq!(removed, 7);
        assert_eq!(
            observed_disk_epoch_during_l1_clear,
            Some(initial_disk_epoch)
        );
        assert_eq!(disk.current_epoch(), initial_disk_epoch + 1);
        assert_eq!(cache.l1_epoch.load(Ordering::Acquire), initial_l1_epoch + 1);
        assert!(!disk.entry_path(url).exists());

        // clear_disk_and_memory も L1・L2 双方の世代を進め、L2 ファイルを削除する
        std::fs::write(disk.entry_path(url), b"again").unwrap();
        let l1_before = cache.l1_epoch.load(Ordering::Acquire);
        let disk_before = disk.current_epoch();
        assert_eq!(cache.clear_disk_and_memory().unwrap(), 5);
        assert_eq!(cache.l1_epoch.load(Ordering::Acquire), l1_before + 1);
        assert_eq!(disk.current_epoch(), disk_before + 1);
        assert_eq!(cache.disk_cache_bytes().unwrap(), 0);
    }

    #[tokio::test]
    async fn clear_during_in_flight_cancels_old_and_allows_fresh_refetch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = TempDirGuard::new("clear-inflight");
        let bmp = generate_solid_bmp(16, 9, 30, 160, 220);
        let bmp_first = bmp.clone();
        let bmp_second = bmp.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_accepted_tx, first_accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // 1 回目（旧世代 Leader）: 接続受理後に release_first_rx まで応答を遅延させる
            let (mut sock1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock1.read(&mut buf).await;
            let _ = first_accepted_tx.send(());

            // 2 回目（clear 後の新世代 Leader）: 即座に応答する
            let (mut sock2, _) = listener.accept().await.unwrap();
            let _ = sock2.read(&mut buf).await;
            let header2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bmp_second.len()
            );
            let _ = sock2.write_all(header2.as_bytes()).await;
            let _ = sock2.write_all(&bmp_second).await;
            drop(sock2);

            // 新世代完了後に 1 回目を解放する
            let _ = release_first_rx.await;
            let header1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bmp_first.len()
            );
            let _ = sock1.write_all(header1.as_bytes()).await;
            let _ = sock1.write_all(&bmp_first).await;
        });

        let cache = ImageCache::new(
            ytb_core::util::http::HttpClients::new()
                .unwrap()
                .no_redirect,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );
        let url = format!("http://{addr}/race.bmp");
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);

        let old_cache = cache.clone();
        let old_url = url.clone();
        let old_dec = Arc::clone(&decoder);
        let old_task = tokio::spawn(async move {
            old_cache
                .fetch_or_get_validated(old_url, old_dec, |_| true)
                .await
        });

        first_accepted_rx.await.unwrap();
        // 削除操作で L2/L1・in_flight を一括クリア
        assert_eq!(cache.clear_disk_and_memory().unwrap(), 0);

        // クリア後の再取得は旧 Leader に合流せず新 Leader として成功し、L1・L2 へ格納される
        let new_img = cache
            .fetch_or_get_validated(url.clone(), Arc::clone(&decoder), |_| true)
            .await
            .unwrap();
        assert!(cache.get(&url).is_some());
        assert_eq!(cache.disk_cache_bytes().unwrap(), bmp.len() as u64);

        // 旧世代 Leader を解放すると Cancelled を返し、新世代の L1 エントリを上書き・削除しない
        let _ = release_first_tx.send(());
        let old_res = old_task.await.unwrap();
        assert_eq!(old_res.err(), Some(ThumbFetchError::Cancelled));
        let cached = cache
            .get(&url)
            .expect("new generation entry must remain in L1");
        assert!(Arc::ptr_eq(&cached, &new_img));

        server.await.unwrap();
    }

    /// IC-L2-01: L2 ヒットが `_decode_permit` 保護下の単一 `spawn_blocking` で完結し、
    /// L2 ミス時（未登録・破損）は HTTP 待機前に `_decode_permit` を確実に解放することを検証する。
    #[tokio::test]
    async fn ic_l2_01_single_blocking_hit_and_release_decode_permit_before_http() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = TempDirGuard::new("ic-l2-01");
        let bmp = generate_solid_bmp(16, 9, 40, 120, 200);
        let bmp_srv = bmp.clone();

        let (miss_accepted_tx, miss_accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let (miss_release_tx, miss_release_rx) = tokio::sync::oneshot::channel::<()>();
        let (corrupt_accepted_tx, corrupt_accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let (corrupt_release_tx, corrupt_release_rx) = tokio::sync::oneshot::channel::<()>();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_for_srv = Arc::clone(&http_hits);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            // 1 件目: L2 ミス
            let (mut sock1, _) = listener.accept().await.unwrap();
            hits_for_srv.fetch_add(1, Ordering::SeqCst);
            let _ = sock1.read(&mut buf).await;
            let _ = miss_accepted_tx.send(());
            let _ = miss_release_rx.await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/bmp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bmp_srv.len()
            );
            let _ = sock1.write_all(header.as_bytes()).await;
            let _ = sock1.write_all(&bmp_srv).await;
            drop(sock1);

            // 2 件目: L2 破損エントリからの HTTP フォールバック
            let (mut sock2, _) = listener.accept().await.unwrap();
            hits_for_srv.fetch_add(1, Ordering::SeqCst);
            let _ = sock2.read(&mut buf).await;
            let _ = corrupt_accepted_tx.send(());
            let _ = corrupt_release_rx.await;
            let _ = sock2.write_all(header.as_bytes()).await;
            let _ = sock2.write_all(&bmp_srv).await;
        });

        let cache = ImageCache::new(
            ytb_core::util::http::HttpClients::new()
                .unwrap()
                .no_redirect,
            ImageCacheConfig {
                disk_cache_dir: Some(dir.path().to_path_buf()),
                max_concurrent_fetches: 1,
                fetch_timeout: Duration::from_secs(5),
                ..ImageCacheConfig::default()
            },
        );
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&decode_calls);
        let decoder: ImageDecoder = Arc::new(move |format, bytes| {
            dc.fetch_add(1, Ordering::SeqCst);
            decode_thumbnail_bytes(format, bytes)
        });

        // 事前配置した L2 ヒットは _decode_permit 保持中には開始されず、解放後に HTTP 0 回で完了する
        let disk = cache.disk.as_ref().unwrap();
        let hit_url = format!("http://{addr}/hit.bmp");
        assert!(disk.write_entry(&hit_url, &bmp, disk.current_epoch()));
        let held_permit = cache
            .decode_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let hit_cache = cache.clone();
        let hit_url_task = hit_url.clone();
        let hit_dec = Arc::clone(&decoder);
        let mut hit_task = tokio::spawn(async move {
            hit_cache
                .fetch_or_get_validated(hit_url_task, hit_dec, |_| true)
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut hit_task)
                .await
                .is_err()
        );
        assert_eq!(decode_calls.load(Ordering::SeqCst), 0);
        drop(held_permit);
        hit_task.await.unwrap().unwrap();
        assert_eq!(decode_calls.load(Ordering::SeqCst), 1);
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);
        assert_eq!(cache.decode_semaphore.available_permits(), 1);

        // L2 ミス時、HTTP 応答待機中に decode_semaphore が解放済みであること
        let miss_url = format!("http://{addr}/miss.bmp");
        let miss_cache = cache.clone();
        let miss_url_task = miss_url.clone();
        let miss_dec = Arc::clone(&decoder);
        let miss_task = tokio::spawn(async move {
            miss_cache
                .fetch_or_get_validated(miss_url_task, miss_dec, |_| true)
                .await
        });
        miss_accepted_rx.await.unwrap();
        let permit_during_miss_http = cache.decode_semaphore.clone().try_acquire_owned();
        assert!(
            permit_during_miss_http.is_ok(),
            "decode permit must be dropped before HTTP wait on L2 miss"
        );
        drop(permit_during_miss_http);
        let _ = miss_release_tx.send(());
        miss_task.await.unwrap().unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(disk.entry_path(&miss_url)).unwrap(), bmp);

        // L2 破損エントリ削除後の HTTP 応答待機中にも decode_semaphore が解放済みであること
        let corrupt_url = format!("http://{addr}/corrupt.bmp");
        std::fs::write(disk.entry_path(&corrupt_url), b"corrupt-bytes").unwrap();
        let corrupt_cache = cache.clone();
        let corrupt_url_task = corrupt_url.clone();
        let corrupt_dec = Arc::clone(&decoder);
        let corrupt_task = tokio::spawn(async move {
            corrupt_cache
                .fetch_or_get_validated(corrupt_url_task, corrupt_dec, |_| true)
                .await
        });
        corrupt_accepted_rx.await.unwrap();
        let permit_during_corrupt_http = cache.decode_semaphore.clone().try_acquire_owned();
        assert!(
            permit_during_corrupt_http.is_ok(),
            "decode permit must be dropped before HTTP wait on corrupt L2 fallback"
        );
        drop(permit_during_corrupt_http);
        let _ = corrupt_release_tx.send(());
        corrupt_task.await.unwrap().unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(disk.entry_path(&corrupt_url)).unwrap(), bmp);

        server.await.unwrap();
    }

    /// IC-L2-02: `dir_ensured` で `create_dir_all` を 1 回化し、`NotFound` と `clear_all` で
    /// `false` へ復帰することと、`decode_to_render_image(&[u8], ...)` の動作を検証する。
    #[test]
    fn ic_l2_02_dir_ensured_recreates_on_not_found_and_clear_all_and_decodes_slice() {
        let dir = TempDirGuard::new("ic-l2-02");
        let cache_dir = dir.path().join("nested-thumb-cache");
        let disk = DiskThumbCache::new(cache_dir.clone(), 1024 * 1024, 100, 1024 * 1024);
        let url1 = "https://i.ytimg.com/vi/11111111111/hqdefault.jpg";
        let url2 = "https://i.ytimg.com/vi/22222222222/hqdefault.jpg";
        let url3 = "https://i.ytimg.com/vi/33333333333/hqdefault.jpg";
        let url4 = "https://i.ytimg.com/vi/44444444444/hqdefault.jpg";
        let epoch0 = disk.current_epoch();

        assert!(!disk.dir_ensured.load(Ordering::Acquire));
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 0);

        // 初回書込のみ create_dir_all を呼び、2 回目は省略する
        assert!(disk.write_entry(url1, b"first", epoch0));
        assert!(disk.dir_ensured.load(Ordering::Acquire));
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 1);
        disk.write_entry(url2, b"second", epoch0);
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(disk.entry_path(url2)).unwrap(), b"second");

        // 外部削除（NotFound）後の read_entry でフラグを false へ戻し、次の write_entry で再作成する
        std::fs::remove_dir_all(&cache_dir).unwrap();
        assert!(disk.read_entry(url1).is_none());
        assert!(!disk.dir_ensured.load(Ordering::Acquire));
        disk.write_entry(url3, b"third", epoch0);
        assert!(disk.dir_ensured.load(Ordering::Acquire));
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 2);
        assert_eq!(std::fs::read(disk.entry_path(url3)).unwrap(), b"third");

        // dir_ensured が true のままディレクトリが消えた場合の write_entry でも NotFound 検知して再作成する
        std::fs::remove_dir_all(&cache_dir).unwrap();
        disk.write_entry(url4, b"fourth", epoch0);
        assert!(disk.dir_ensured.load(Ordering::Acquire));
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 3);
        assert_eq!(std::fs::read(disk.entry_path(url4)).unwrap(), b"fourth");

        // clear_all は dir_ensured を false へ戻し、次回書込で create_dir_all が再び呼ばれる
        assert!(disk.clear_all().is_ok());
        assert!(!disk.dir_ensured.load(Ordering::Acquire));
        let epoch1 = disk.current_epoch();
        disk.write_entry(url1, b"after-clear", epoch1);
        assert!(disk.dir_ensured.load(Ordering::Acquire));
        assert_eq!(disk.create_dir_calls.load(Ordering::Relaxed), 4);
        assert_eq!(
            std::fs::read(disk.entry_path(url1)).unwrap(),
            b"after-clear"
        );

        // decode_to_render_image がスライス参照 (&[u8]) のままデコードし、サイズ見積りを返す
        let bmp = generate_solid_bmp(16, 9, 10, 200, 30);
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_bytes);
        let (render_img, estimated_bytes) = decode_to_render_image(&bmp, &decoder).unwrap();
        assert_eq!(render_img.size(0).width.0, 16);
        assert_eq!(render_img.size(0).height.0, 9);
        assert!(estimated_bytes >= bmp.len());
    }
}
