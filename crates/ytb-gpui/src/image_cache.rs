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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{App, Image, ImageFormat, RenderImage, Window};
use tokio::sync::{broadcast, Semaphore};

/// `SvgRenderer` を型名露出させずにバックグラウンドデコードを行うためのクロージャ型。
pub type ImageDecoder = Arc<dyn Fn(&Image) -> Result<Arc<RenderImage>, String> + Send + Sync>;

/// GPUI の `App` からスレッド安全な画像デコーダを生成する。
pub fn make_decoder(cx: &App) -> ImageDecoder {
    let svg = cx.svg_renderer();
    Arc::new(move |img: &Image| {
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

/// ラスタ形式のサムネイル画像をデコードし、中央 16:9 クロップ・必要時縮小・BGRA 変換を行う。
pub fn decode_thumbnail_image(img: &Image) -> Result<Arc<RenderImage>, String> {
    let fmt = match img.format() {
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
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(img.bytes()), fmt);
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

/// サムネイル用のスレッド安全な画像デコーダを生成する。
///
/// ラスタ形式（PNG/JPEG/WebP/GIF/BMP）は 16:9 中央クロップ付きでデコードし、
/// SVG 等の非ラスタ形式は汎用デコーダ（`make_decoder`）へフォールバックする。
pub fn make_thumbnail_decoder(cx: &App) -> ImageDecoder {
    let fallback = make_decoder(cx);
    Arc::new(move |img: &Image| match img.format() {
        ImageFormat::Png
        | ImageFormat::Jpeg
        | ImageFormat::Webp
        | ImageFormat::Gif
        | ImageFormat::Bmp => decode_thumbnail_image(img),
        _ => fallback(img),
    })
}

/// 画像キャッシュの既定制限値。
#[derive(Clone, Copy, Debug)]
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
}

impl Default for ImageCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 48 * 1024 * 1024,
            max_items: 192,
            max_concurrent_fetches: 6,
            max_single_image_bytes: 8 * 1024 * 1024,
            fetch_timeout: Duration::from_secs(10),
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
        if let Some(&idx) = self.index.get(&key) {
            let old_bytes;
            let prev_val;
            {
                let slot = self.slots[idx].as_mut().expect("indexed LRU slot exists");
                old_bytes = slot.bytes;
                slot.bytes = bytes;
                prev_val = std::mem::replace(&mut slot.value, value);
            }
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(bytes);
            evicted.push(prev_val);
            self.move_to_front(idx);
        } else {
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

        while self.index.len() > self.max_items
            || (self.total_bytes > self.max_bytes && self.index.len() > 1)
        {
            let Some(victim_idx) = self.select_eviction_victim() else {
                break;
            };
            let removed = self.remove_slot(victim_idx);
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
            let slot = self.slots[idx].as_ref().expect("live LRU slot");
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
        let (prev, next) = {
            let slot = self.slots[idx].as_mut().expect("live LRU slot");
            (slot.prev.take(), slot.next.take())
        };
        match prev {
            Some(p) => {
                if let Some(ps) = self.slots[p].as_mut() {
                    ps.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(ns) = self.slots[n].as_mut() {
                    ns.prev = prev;
                }
            }
            None => self.tail = prev,
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let slot = self.slots[idx].as_mut().expect("live LRU slot");
            slot.prev = None;
            slot.next = old_head;
        }
        match old_head {
            Some(h) => {
                if let Some(hs) = self.slots[h].as_mut() {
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

    fn remove_slot(&mut self, idx: usize) -> LruSlot<V> {
        self.unlink(idx);
        let slot = self.slots[idx].take().expect("live LRU slot");
        self.index.remove(&slot.key);
        self.free_list.push(idx);
        slot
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

type InFlightMap = HashMap<String, broadcast::Sender<Result<Arc<RenderImage>, ThumbFetchError>>>;

/// `Leader` Future が途中キャンセル（drop / abort）されても `in_flight` から
/// 確実にキーを除去するための RAII ガード。
struct InFlightGuard {
    map: Arc<Mutex<InFlightMap>>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&self.key);
        }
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
    /// HTTP ダウンロード専用セマフォ（デコード前に即解放して I/O パイプラインを詰まらせない）。
    http_semaphore: Arc<Semaphore>,
    /// CPU ラスタデコード専用セマフォ（同時デコードによるスレッド枯渇・フレーム遅延を抑止）。
    decode_semaphore: Arc<Semaphore>,
}

impl ImageCache {
    pub fn new(http: reqwest::Client, config: ImageCacheConfig) -> Self {
        let http_limit = config.max_concurrent_fetches.max(1);
        let decode_limit = http_limit.clamp(1, MAX_CONCURRENT_DECODES);
        Self {
            store: Arc::new(Mutex::new(LruStore::new(
                config.max_bytes,
                config.max_items,
            ))),
            evicted_gpu: Arc::new(Mutex::new(Vec::new())),
            gpu_flush_scheduled: Arc::new(AtomicBool::new(false)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            http_semaphore: Arc::new(Semaphore::new(http_limit)),
            decode_semaphore: Arc::new(Semaphore::new(decode_limit)),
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
        let (render_img, decoded_bytes) = decode_to_render_image(bytes, decoder)?;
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
            if let Some(tx) = map.get(&url) {
                FlightRole::Follower(tx.subscribe())
            } else {
                let (tx, _rx) = broadcast::channel(4);
                map.insert(url.clone(), tx.clone());
                FlightRole::Leader {
                    tx,
                    guard: InFlightGuard {
                        map: Arc::clone(&self.in_flight),
                        key: url.clone(),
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

        let (render_img, decoded_bytes) =
            tokio::task::spawn_blocking(move || decode_to_render_image(bytes, &decoder))
                .await
                .map_err(|e| {
                    if e.is_cancelled() {
                        ThumbFetchError::Cancelled
                    } else {
                        ThumbFetchError::Failed(format!("image decode task join error: {e}"))
                    }
                })?
                .map_err(ThumbFetchError::Failed)?;

        self.store_decoded(url.to_string(), render_img.clone(), decoded_bytes);
        Ok(render_img)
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

    /// キャッシュを全消去し、保持していた画像を GPU 解放キューへ移す。
    pub fn clear(&self) {
        let evicted = match self.store.lock() {
            Ok(mut store) => store.clear(),
            Err(_) => Vec::new(),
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
    bytes: Vec<u8>,
    decoder: &ImageDecoder,
) -> Result<(Arc<RenderImage>, usize), String> {
    let format = detect_image_format(&bytes)
        .ok_or_else(|| "unsupported or unrecognized image format".to_string())?;
    let encoded_len = bytes.len();
    let img = Image::from_bytes(format, bytes);
    let render_img = decoder(&img)?;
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
        let decoder: ImageDecoder = Arc::new(|_| Err("unused".to_string()));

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
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_image);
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
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_image);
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
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_image);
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
        let decoder: ImageDecoder = Arc::new(decode_thumbnail_image);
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
}
