use crate::common::{generate_10bit_input, wait_until};
use crate::GPU_TEST_LOCK;
use ytb_player::ffmpeg::{decode_first_yuv420_frame, VideoPlaybackHandle};
use ytb_player::model::{HwDecodeMode, MediaInput};

#[test]
fn p8_hw_001_copy_path_preserves_10bit_plane_depth() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq10.mkv");
    generate_10bit_input(&input);
    let frame = decode_first_yuv420_frame(&input).unwrap();
    assert_eq!(frame.bit_depth, 10);
    assert_eq!(frame.y.len(), 64 * 48 * 2);
    assert_eq!(frame.u.len(), 32 * 24 * 2);
    assert!(frame.max_normalized_sample(&frame.y).unwrap() > 0.0);
    frame.validate().unwrap();
}

#[test]
fn p8_hw_002_hw_init_failure_falls_back_to_software_decode() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq10.mkv");
    generate_10bit_input(&input);
    let playback =
        VideoPlaybackHandle::start_input(MediaInput::local(&input), 0.0, HwDecodeMode::AutoCopy)
            .unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() > 0 || shared.error().is_some(),
        "hwdec-copy 指定時も最初のフレームを取得できること",
    );
    assert_eq!(shared.error(), None);
    let first_frame = shared
        .take_due_frame(0.0)
        .expect("最初の表示フレームを取得できること");
    assert_eq!(first_frame.frame.bit_depth, 10);
}
