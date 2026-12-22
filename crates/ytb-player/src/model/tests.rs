use std::collections::BTreeMap;

use super::*;

#[test]
fn validate_rejects_zero_dimensions() {
    for (width, height) in [(0, 1), (1, 0), (0, 0)] {
        let frame = Yuv420Frame::new_planar(width, height, 8, 1, 1, false, vec![], vec![], vec![]);
        assert!(frame.validate().is_err());
    }
}

#[test]
fn p9d_frame_001_clone_shares_plane_buffers_without_copying() {
    let frame = Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![1, 2, 3, 4], vec![5], vec![6]);
    let cloned = frame.clone();
    assert_eq!(frame.y.as_ptr(), cloned.y.as_ptr());
    assert_eq!(frame.u.as_ptr(), cloned.u.as_ptr());
    assert_eq!(frame.v.as_ptr(), cloned.v.as_ptr());
    assert_eq!(cloned.frame_id, frame.frame_id);
}

#[test]
fn p9d_frame_002_timed_clone_shares_peak_measurement_cache() {
    let frame = TimedYuv420Frame::new(
        0.0,
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0], vec![0]),
    );
    let cloned = frame.clone();
    frame.set_measured_peak_nits(Some(123.0));
    assert_eq!(cloned.measured_peak_nits(), Some(123.0));
}

#[test]
fn p8_hw_011_zero_copy_experimental_value_roundtrips() {
    let mode = HwDecodeMode::parse("zero-copy-experimental").unwrap();
    assert_eq!(mode, HwDecodeMode::ZeroCopyExperimental);
    assert_eq!(mode.as_mpv_name(), "zero-copy-experimental");
}

#[test]
fn p9_hw_001_auto_safe_value_roundtrips() {
    let mode = HwDecodeMode::parse("auto-safe").unwrap();
    assert_eq!(mode, HwDecodeMode::AutoSafe);
    assert_eq!(mode.as_mpv_name(), "auto-safe");
}

#[test]
fn validate_rejects_huge_dimensions() {
    let frame = Yuv420Frame::new_planar(u32::MAX, 2, 8, 1, 1, false, vec![], vec![], vec![]);
    assert!(frame.validate().is_err());
}

#[test]
fn p3_http_001_headers_are_encoded_as_ffmpeg_crlf_payload() {
    let headers = BTreeMap::from([
        ("User-Agent".to_string(), "UA".to_string()),
        ("X-Test".to_string(), "v".to_string()),
    ]);
    let input = MediaInput::remote(
        "https://example.invalid/media".to_string(),
        headers.clone(),
        BTreeMap::from([("timeout".to_string(), "5000000".to_string())]),
    );
    assert_eq!(
        input.ffmpeg_headers_payload().unwrap(),
        "User-Agent: UA\r\nX-Test: v\r\n"
    );
    assert_eq!(input.lavf_options["timeout"], "5000000");
}

#[test]
fn p3_demux_001_streaming_pcm_buffer_applies_backpressure_accounting() {
    let spec = AudioSpec {
        sample_rate: 48_000,
        channels: 2,
    };
    let buffer = StreamingPcmBuffer::new(spec, 1.0);
    let samples = vec![0.25_f32; 960];
    buffer.push_samples(&samples, || false).unwrap();
    assert_eq!(buffer.produced_frames(), 480);
    let mut written = Vec::new();
    assert_eq!(
        buffer.pop_frames(200, |_, sample| written.push(sample)),
        200
    );
    assert_eq!(written.len(), 400);
    assert_eq!(buffer.consumed_frames(), 200);
    assert_eq!(buffer.buffered_frames(), 280);
    buffer.clear();
    assert_eq!(buffer.produced_frames(), 0);
    assert_eq!(buffer.buffered_frames(), 0);
}
#[test]
fn p3_http_003_crlf_header_entries_are_not_forwarded() {
    let mut headers = BTreeMap::new();
    headers.insert("X-Bad".to_string(), "ok\r\nInjected: yes".to_string());
    headers.insert("X-Good".to_string(), "ok".to_string());
    let input = MediaInput {
        location: "https://example.test/media".to_string(),
        headers,
        lavf_options: BTreeMap::new(),
    };
    let payload = input.ffmpeg_headers_payload().unwrap();
    assert!(!payload.contains("Injected"));
    assert!(payload.contains("X-Good: ok"));
}

#[test]
fn p9f_hwdec_001_vaapi_copy_names_round_trip() {
    assert_eq!(HwDecodeMode::parse("vaapi"), Some(HwDecodeMode::VaapiCopy));
    assert_eq!(
        HwDecodeMode::parse("vaapi-copy"),
        Some(HwDecodeMode::VaapiCopy)
    );
    assert_eq!(HwDecodeMode::VaapiCopy.as_mpv_name(), "vaapi-copy");
}

#[test]
fn d3d12va_01_hwdec_names_round_trip_and_skip_d3d11_zero_copy() {
    assert_eq!(HwDecodeMode::parse("d3d12va"), Some(HwDecodeMode::D3d12va));
    assert_eq!(
        HwDecodeMode::parse("d3d12va-copy"),
        Some(HwDecodeMode::D3d12vaCopy)
    );
    assert_eq!(HwDecodeMode::D3d12va.as_mpv_name(), "d3d12va");
    assert_eq!(HwDecodeMode::D3d12vaCopy.as_mpv_name(), "d3d12va-copy");
    assert!(!HwDecodeMode::D3d12va.prefers_d3d11_zero_copy());
    assert!(!HwDecodeMode::D3d12vaCopy.prefers_d3d11_zero_copy());
    assert!(HwDecodeMode::D3d12va.prefers_d3d12_zero_copy());
    assert!(!HwDecodeMode::D3d12vaCopy.prefers_d3d12_zero_copy());
    assert!(!HwDecodeMode::AutoSafe.prefers_d3d12_zero_copy());
    assert!(HwDecodeMode::AutoSafe.prefers_d3d11_zero_copy());
    assert!(HwDecodeMode::D3d11va.prefers_d3d11_zero_copy());
}

#[test]
fn v42_pace_001_select_due_frame_keeps_front_until_next_frame_reaches_master() {
    let make = |pts: f64| {
        TimedYuv420Frame::new(
            pts,
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![128; 1], vec![128; 1]),
        )
    };
    let interval = 1.0 / 60.0;
    // 先頭フレーム (8.5333s) が 8.7ms 遅れていても、後続フレーム (8.5500s) は
    // まだ master (8.5420s) より未来にあるため、先頭を破棄せずそのまま選択すること。
    let mut queue = std::collections::VecDeque::from([make(8.533333), make(8.550000)]);
    let selected = select_due_frame(&mut queue, 8.5420, interval).expect("front frame");
    assert!((selected.frame.pts_seconds - 8.533333).abs() < 1e-6);
    assert_eq!(selected.dropped_before_present, 0);
    assert_eq!(queue.len(), 1);
    assert!((queue.front().unwrap().pts_seconds - 8.550000).abs() < 1e-6);

    // 後続フレーム (8.5500s) が実際に master (8.5510s) へ到達済みのときは、
    // 古い先頭 (8.5333s) を 1 枚ドロップして 8.5500s を選択すること。
    let mut late_queue =
        std::collections::VecDeque::from([make(8.533333), make(8.550000), make(8.566667)]);
    let late = select_due_frame(&mut late_queue, 8.5510, interval).expect("catch-up frame");
    assert!((late.frame.pts_seconds - 8.550000).abs() < 1e-6);
    assert_eq!(late.dropped_before_present, 1);
    assert_eq!(late_queue.len(), 1);

    // 前進コマ送り (target=0.6, interval=0.1) は目標近傍が未到着ならキューを消費せず None を返し、
    // 目標フレーム到着済みなら現在フレーム (0.5) を飛び越えて 0.6 を返すこと。
    let mut incomplete = std::collections::VecDeque::from([make(0.4), make(0.5)]);
    assert!(select_forward_step_frame(&mut incomplete, 0.6, 0.1).is_none());
    assert_eq!(incomplete.len(), 2);
    incomplete.push_back(make(0.6));
    let stepped =
        select_forward_step_frame(&mut incomplete, 0.6, 0.1).expect("forward step target");
    assert!((stepped.frame.pts_seconds - 0.6).abs() < 1e-6);
}

#[test]
fn i474_p1_01_streaming_pcm_buffer_preserves_first_failure_stage_and_message() {
    let buffer = StreamingPcmBuffer::new(
        AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        1.0,
    );
    assert!(buffer.failure().is_none());
    assert!(buffer.error().is_none());

    assert!(buffer.set_error("demux disconnected".to_string()));
    assert!(!buffer.set_decode_error("secondary decode error".to_string()));
    assert_eq!(
        buffer.failure(),
        Some(StreamFailure {
            stage: StreamErrorStage::Demux,
            message: "demux disconnected".to_string(),
        })
    );
    assert_eq!(buffer.error().as_deref(), Some("demux disconnected"));

    buffer.clear();
    assert!(buffer.failure().is_none());

    assert!(buffer.set_decode_error("primary decode error".to_string()));
    assert!(!buffer.set_error("secondary demux error".to_string()));
    assert_eq!(
        buffer.failure(),
        Some(StreamFailure {
            stage: StreamErrorStage::Decode,
            message: "primary decode error".to_string(),
        })
    );
    assert_eq!(StreamErrorStage::Demux.as_str(), "demux");
    assert_eq!(StreamErrorStage::Decode.as_str(), "decode");
}
