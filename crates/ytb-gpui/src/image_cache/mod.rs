//! 二重有界（バイト上限＋枚数上限）LRU 画像キャッシュとバックグラウンド取得・デコード。
//!
//! - `HttpClients::no_redirect` の `reqwest::Client` を共用する
//! - 同時フェッチ上限（`Semaphore`）・in-flight 重複排除・1 枚サイズ上限・タイムアウトを強制する
//! - 外部ラスタ画像デコーダ（`decode_thumbnail_image` 等）は `ImageReader::limits` でソース寸法上限
//!   （`MAX_THUMB_SOURCE_DIM`）と最大割当バイト上限（`MAX_THUMB_DECODE_ALLOC_BYTES`）を設定して解凍爆弾
//!   （CWE-400）を遮断し、`DynamicImage::crop_imm` による中間フル複製ではなく `image::imageops::crop_imm` ビューを使う
//! - LRU エビクションまたはクリア時に追い出された `Arc<RenderImage>` を保持し、
//!   UI スレッドの `flush_evicted_gpu()` で `cx.drop_image()` により GPU テクスチャを解放する

mod decode;
mod disk;
mod lru;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{App, RenderImage, Window};
use tokio::sync::{broadcast, Semaphore};

#[cfg(test)]
use decode::decode_thumbnail_bytes;
#[cfg(test)]
pub use decode::{
    compute_16_9_center_crop, decode_thumbnail_image, generate_solid_bmp,
    swap_rgba_to_bgra_in_place, MAX_THUMB_SOURCE_DIM, THUMB_TARGET_HEIGHT, THUMB_TARGET_WIDTH,
};
pub use decode::{detect_image_format, make_thumbnail_decoder, ImageDecoder};
use disk::DiskThumbCache;
#[cfg(test)]
use disk::{is_cache_img_name, is_orphan_tmp_name, sha256_hex};
pub use lru::LruStore;

/// 1 フレームあたりの GPU テクスチャ解放上限（コマ落ち抑止用チャンクサイズ）。
pub const MAX_EVICTED_GPU_FLUSH_PER_FRAME: usize = 32;
/// L2 ディスクサムネイルキャッシュの既定最大バイト数（64 MiB）。
pub const DEFAULT_DISK_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// L2 ディスクサムネイルキャッシュの既定最大枚数（2,000 枚）。
pub const DEFAULT_DISK_CACHE_MAX_ITEMS: usize = 2_000;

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
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCacheStats {
    pub items: usize,
    pub max_items: usize,
    pub bytes: usize,
    pub max_bytes: usize,
    pub evictions: u64,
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
    #[allow(dead_code)]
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
    #[cfg(test)]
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
    #[cfg(test)]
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

    #[cfg(test)]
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
