use super::{FrameCache, TimedYuv420Frame, Yuv420Frame};

fn frame(pts: f64, width: u32, height: u32) -> TimedYuv420Frame {
    let y_size = (width * height) as usize;
    let chroma = y_size / 4;
    TimedYuv420Frame::new(
        pts,
        Yuv420Frame::new_planar(
            width,
            height,
            8,
            1,
            1,
            false,
            vec![0; y_size],
            vec![0; chroma],
            vec![0; chroma],
        ),
    )
}

#[test]
fn p4_cache_001_evicts_oldest_frames_within_byte_capacity() {
    // 64x48 yuv420p は 4608 バイト。2 枚分の容量へ 3 枚入れると最古が落ちる。
    let bytes = 4608;
    let mut cache = FrameCache::new(bytes * 2);
    cache.push(frame(0.0, 64, 48));
    cache.push(frame(0.1, 64, 48));
    cache.push(frame(0.2, 64, 48));
    assert_eq!(cache.len(), 2);
    assert!(cache.total_bytes() <= bytes * 2);
    assert!(
        cache.lookup(0.05, 0.01).is_none(),
        "最古フレームが eviction されていない"
    );
    assert!(cache.lookup(0.1, 0.01).is_some());
}

#[test]
fn p4_cache_002_oversized_single_frame_is_never_cached() {
    let mut cache = FrameCache::new(1024);
    cache.push(frame(0.0, 64, 48));
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.total_bytes(), 0);
}

#[test]
fn p4_cache_003_lookup_prefers_latest_frame_at_or_before_target() {
    let mut cache = FrameCache::new(1 << 20);
    cache.push(frame(0.0, 64, 48));
    cache.push(frame(0.1, 64, 48));
    cache.push(frame(0.2, 64, 48));
    let hit = cache
        .lookup(0.14, 0.05)
        .expect("0.1 のフレームに命中すること");
    assert!(
        (hit.pts_seconds - 0.1).abs() < 1e-9,
        "pts={}",
        hit.pts_seconds
    );
    assert!(
        cache
            .lookup(0.25, 0.05)
            .expect("0.2 のフレームに命中すること")
            .pts_seconds
            > 0.19
    );
    // target 以前で最も近いフレームを返すので、0.05 に対しては 0.0 が命中する。
    let hit = cache
        .lookup(0.05, 0.01)
        .expect("0.0 のフレームに命中すること");
    assert!((hit.pts_seconds - 0.0).abs() < 1e-9);
    assert!(
        cache.lookup(-0.5, 0.01).is_none(),
        "先頭より前では命中しないこと"
    );
}

#[test]
fn p4_cache_004_clear_resets_byte_accounting() {
    let mut cache = FrameCache::new(1 << 20);
    cache.push(frame(0.0, 64, 48));
    cache.clear();
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.total_bytes(), 0);
}

#[test]
fn p4_cache_005_duplicate_pts_push_is_skipped() {
    let mut cache = FrameCache::new(1024 * 1024);
    let frame = TimedYuv420Frame::new(
        0.5,
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0; 1], vec![0; 1]),
    );
    cache.push(frame.clone());
    cache.push(frame);
    assert_eq!(cache.len(), 1, "同一 pts の重複投入はスキップされるべき");
}
