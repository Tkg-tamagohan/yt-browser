use std::path::Path;
use std::time::SystemTime;

use gpui::{Image, ImageFormat};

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
    let retry_res = tokio::time::timeout(Duration::from_secs(2), cache.fetch_or_get(url, decoder))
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
    let (c3, next3) =
        scheduled_cache.flush_evicted_gpu_with(|img| dropped_ptrs.push(Arc::as_ptr(&img) as usize));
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
