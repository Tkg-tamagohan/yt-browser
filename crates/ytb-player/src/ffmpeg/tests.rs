use super::*;
use crate::model::select_due_frame;

fn test_yuv_frame() -> Yuv420Frame {
    Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![128; 1], vec![128; 1])
}

fn test_timed_frame(pts_seconds: f64) -> TimedYuv420Frame {
    TimedYuv420Frame::new(pts_seconds, test_yuv_frame())
}

#[test]
fn copy_plane_removes_stride_padding() {
    let mut frame = Video::new(Pixel::YUV420P, 4, 2);
    assert!(frame.stride(0) >= 4);
    let stride = frame.stride(0);
    let mut padded = vec![0_u8; stride * 2];
    padded[..4].copy_from_slice(&[1, 2, 3, 4]);
    padded[stride..stride + 4].copy_from_slice(&[5, 6, 7, 8]);
    frame.data_mut(0)[..padded.len()].copy_from_slice(&padded);
    assert_eq!(
        copy_plane(&frame, 0, 4, 2, 8, 1),
        vec![1, 2, 3, 4, 5, 6, 7, 8]
    );
}

#[test]
fn p9d_hidden_001_latest_due_frame_collapses_step_and_queue() {
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
        1024,
    );
    shared.present_step_frame(test_timed_frame(0.05));
    shared.push_frame(test_timed_frame(0.0));
    shared.push_frame(test_timed_frame(0.1));

    let frame = shared
        .take_latest_due_frame(0.2)
        .expect("step と期限到来 queue から最新フレームを取得できる");
    assert_eq!(frame.pts_seconds, 0.1);
    assert!(!shared.has_step_frame());
    assert_eq!(shared.queue_len(), 0);
}

#[test]
fn p9d_hidden_002_latest_due_frame_keeps_step_when_queue_is_not_due() {
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
        1024,
    );
    shared.present_step_frame(test_timed_frame(0.05));
    shared.push_frame(test_timed_frame(1.0));

    let frame = shared
        .take_latest_due_frame(0.2)
        .expect("期限未到達 queue だけのときは step フレームを取得できる");
    assert_eq!(frame.pts_seconds, 0.05);
    assert_eq!(shared.queue_len(), 1);
}

#[test]
fn due_frame_selection_drops_only_undisplayed_old_frames() {
    let make = test_timed_frame;
    let mut queue = VecDeque::from([make(0.0), make(0.1), make(0.2), make(1.0)]);
    let selected = select_due_frame(&mut queue, 0.21, 0.1).expect("due frame");
    assert_eq!(selected.frame.pts_seconds, 0.2);
    assert_eq!(selected.dropped_before_present, 2);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.front().unwrap().pts_seconds, 1.0);
}

#[test]
fn separated_stream_pts_offsets_align_to_virtual_clock() {
    let time_base = ffmpeg::Rational(1, 1000);
    let video_pts = normalized_pts_seconds(12_340, time_base, 12.0);
    let audio_clock_seconds = 0.34;
    assert!((video_pts - audio_clock_seconds).abs() < 0.000_001);
}

#[test]
fn due_frame_selection_keeps_future_frame() {
    let make = test_timed_frame;
    let mut queue = VecDeque::from([make(1.0)]);
    assert!(select_due_frame(&mut queue, 0.2, 0.1).is_none());
    assert_eq!(queue.len(), 1);
}
#[test]
fn p5_shot_001_evicted_current_frame_is_recovered_from_last_presented() {
    let make = test_timed_frame;
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
        30,
    );
    let first = make(0.0);
    shared.present_step_frame(first.clone());
    assert_eq!(shared.take_due_frame(0.0).unwrap().pts_seconds, 0.0);
    for index in 1..=8 {
        shared.push_frame(make(index as f64 / 10.0));
    }
    assert!(shared.cache_len() <= 5);
    assert_eq!(shared.frame_for_screenshot(0.0).unwrap().pts_seconds, 0.0);
}

#[test]
fn p5_shot_002_end_of_stream_and_long_frame_interval_remain_visible() {
    let make = test_timed_frame;
    let params = VideoParams {
        width: 2,
        height: 2,
        fps: 10.0,
        sar_num: 1,
        sar_den: 1,
    };
    let eof_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
    eof_video.push_frame(make(1.1));
    eof_video.set_eof();
    assert_eq!(
        eof_video.frame_for_screenshot(1.2).unwrap().pts_seconds,
        1.1
    );

    let long_frame_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
    long_frame_video.push_frame(make(10.0));
    long_frame_video.push_frame(make(12.0));
    assert_eq!(
        long_frame_video
            .frame_for_screenshot(10.5)
            .unwrap()
            .pts_seconds,
        10.0
    );
}

#[test]
fn measured_peak_stays_attached_to_each_frame() {
    let make = |pts_seconds, measured_peak_nits| {
        TimedYuv420Frame::with_measured_peak(pts_seconds, test_yuv_frame(), measured_peak_nits)
    };
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
        1024,
    );
    shared.push_frame(make(0.0, 100.0));
    shared.push_frame(make(0.1, 4000.0));

    assert_eq!(
        shared
            .frame_for_screenshot(0.0)
            .unwrap()
            .measured_peak_nits(),
        Some(100.0)
    );
    assert_eq!(
        shared
            .frame_for_screenshot(0.1)
            .unwrap()
            .measured_peak_nits(),
        Some(4000.0)
    );
    assert_eq!(
        shared.take_due_frame(0.1).unwrap().measured_peak_nits(),
        Some(4000.0)
    );
    assert_eq!(shared.measured_peak_nits(), Some(4000.0));
}

#[test]
fn p8_hw_009_stale_decode_generation_cannot_write_shared_state() {
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
        1024,
    );
    let frame = test_timed_frame(0.0);
    let stale_generation = shared.decode_generation();
    shared.block_decode_generation();

    shared.push_frame_for_generation(frame.clone(), stale_generation);
    shared.cache_only_frame_for_generation(frame.clone(), stale_generation);
    shared.update_color_metadata_for_generation(
        VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            ..VideoColorMetadata::default()
        },
        stale_generation,
    );
    shared.set_eof_for_generation(stale_generation);
    shared.set_error_for_generation("stale decoder error".into(), stale_generation);

    assert_eq!(shared.queue_len(), 0);
    assert_eq!(shared.cache_len(), 0);
    assert_eq!(shared.color_metadata().color_space, YuvColorSpace::Bt601);
    assert!(!shared.is_eof());
    assert_eq!(shared.error(), None);

    let current_generation = shared.decode_generation();
    shared.push_frame_for_generation(frame, current_generation);
    assert_eq!(shared.queue_len(), 1);
}

#[test]
fn p8_hw_006_format_negotiation_falls_back_to_software_format() {
    ffmpeg::init().expect("ffmpeg を初期化できること");
    unsafe {
        let codec = ffmpeg::ffi::avcodec_find_decoder(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264);
        assert!(!codec.is_null());
        let mut context = ffmpeg::ffi::avcodec_alloc_context3(codec);
        assert!(!context.is_null());
        let desired = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
        (*context).opaque = (desired as i32 as usize + 1) as *mut std::ffi::c_void;
        let formats = [
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        let selected = hardware_get_format(context, formats.as_ptr());
        ffmpeg::ffi::avcodec_free_context(&mut context);
        assert_ne!(selected, ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        assert!(
            formats[..2].contains(&selected),
            "候補内のソフトウェア format へ退避すること: {selected:?}"
        );
    }
}

#[test]
fn p8_hw_007_av1_decoder_search_finds_hw_configured_implementation() {
    ffmpeg::init().expect("ffmpeg を初期化できること");
    let implementations = [
        HardwareCopyBackend::D3d11va,
        HardwareCopyBackend::Nvdec,
        HardwareCopyBackend::Vulkan,
    ]
    .into_iter()
    .filter_map(|backend| {
        find_hardware_decoder(ffmpeg::codec::Id::AV1, backend.device_type())
            .map(|(codec, _)| format!("{}:{}", backend.name(), codec.name()))
    })
    .collect::<Vec<_>>();
    assert!(
        !implementations.is_empty(),
        "AV1 decoder 列挙から hwaccel 対応実装を見つけられること"
    );
}

#[test]
fn p8_hw_003_decoder_join_is_bounded_for_driver_hang() {
    let cancel = Arc::new(AtomicBool::new(false));
    let (release_sender, release_receiver) = mpsc::channel();
    let (finish_sender, finished) = mpsc::sync_channel(1);
    let join = thread::spawn(move || {
        let _finish_notifier = FinishNotifier(finish_sender);
        let _ = release_receiver.recv();
    });
    let started = Instant::now();
    join_decode_task_with_timeout(
        DecodeTask {
            cancel,
            join,
            finished,
            hardware_copy: true,
        },
        Duration::from_millis(50),
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "ドライバ内で停止した decode thread を待ち続けないこと"
    );
    release_sender
        .send(())
        .expect("疑似停止 thread を解放できること");
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn p3_seek_002_stream_start_time_offsets_avformat_seek_timestamp() {
    let timestamp = seek_timestamp_seconds(5.0, ffmpeg::Rational(1, 1000), 2_000);
    assert_eq!(timestamp, 7_000_000);
    assert_eq!(
        seek_timestamp_seconds(0.0, ffmpeg::Rational(1, 1000), ffmpeg::ffi::AV_NOPTS_VALUE),
        0
    );
}

#[test]
fn p9d_hdr_001_enabling_compute_peak_measures_currently_presented_frame() {
    let shared = VideoPlaybackShared::with_cache_capacity(
        VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        },
        1024,
    );
    shared.push_frame(test_timed_frame(0.0));
    assert!(shared.take_due_frame(0.0).is_some());
    assert_eq!(shared.measured_peak_nits(), None);
    shared.set_hdr_compute_peak(true);
    assert!(shared.measured_peak_nits().is_some());
}

#[test]
fn p9f_thread_001_software_decoder_threading_uses_frame_and_slice_bits() {
    let expected = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(2)
        .clamp(2, 8);
    assert_eq!(software_decoder_thread_count(), expected);
    let mut context = ffmpeg::codec::context::Context::new();
    configure_software_decoder_threading(&mut context);
    unsafe {
        assert_eq!((*context.as_ptr()).thread_count as usize, expected);
        assert_eq!(
            (*context.as_ptr()).thread_type,
            ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE
        );
    }
}

#[derive(Debug)]
struct DummyGpuZeroCopyHandle;

impl crate::model::GpuVideoFrameHandle for DummyGpuZeroCopyHandle {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_10bit(&self) -> bool {
        true
    }
}

#[test]
fn v42_zc_006_gpu_zero_copy_frame_does_not_cache_none_before_gpu_peak_measurement() {
    let shared = VideoPlaybackShared::new(
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        },
    );
    shared.set_hdr_compute_peak(true);
    let gpu_frame =
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle));
    shared.push_frame(TimedYuv420Frame::new(0.0, gpu_frame));
    let due = shared
        .take_due_frame(0.0)
        .expect("GPU ゼロコピーフレームを取得できること");
    // prepare_display_frame / ensure_measured_peak_nits は CPU 計測で None をキャッシュしないこと
    assert_eq!(shared.measured_peak_nits(), None);
    // 窓描画側の GPU cs_5_0 計測がキャッシュを埋められること
    let computed = due.measured_peak_nits_or_compute(|| Some(777.5));
    assert_eq!(computed, Some(777.5));
    assert_eq!(shared.measured_peak_nits(), Some(777.5));
}

#[test]
fn v42_zc_007_reused_transfer_scalar_props_does_not_accumulate_side_data() {
    ffmpeg::init().expect("ffmpeg init");
    let mut src = Video::new(Pixel::NV12, 16, 16);
    let mut dst = Video::new(Pixel::NV12, 16, 16);
    unsafe {
        let src_ptr = src.as_mut_ptr();
        let dst_ptr = dst.as_mut_ptr();
        (*src_ptr).sample_aspect_ratio = ffmpeg::ffi::AVRational { num: 4, den: 3 };
        ffmpeg::ffi::av_frame_new_side_data(
            src_ptr,
            ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
            16,
        );
        // 既に dst に古い side_data が残っていたとしても除去され、蓄積しないこと
        ffmpeg::ffi::av_frame_new_side_data(
            dst_ptr,
            ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
            16,
        );
        for _ in 0..8 {
            copy_reused_transfer_scalar_props(dst_ptr, src_ptr);
            assert_eq!((*dst_ptr).nb_side_data, 0);
            assert_eq!((*dst_ptr).sample_aspect_ratio.num, 4);
            assert_eq!((*dst_ptr).sample_aspect_ratio.den, 3);
        }
    }
}

#[test]
fn v42_zc_008_frame_cache_rejects_gpu_zero_copy_frames() {
    let mut cache = crate::model::FrameCache::new(1024 * 1024);
    let handle = Arc::new(DummyGpuZeroCopyHandle);
    for i in 0..8 {
        let gpu_frame = Yuv420Frame::new_gpu(
            64,
            64,
            8,
            1,
            1,
            false,
            Arc::clone(&handle) as Arc<dyn crate::model::GpuVideoFrameHandle>,
        );
        cache.push(TimedYuv420Frame::new(f64::from(i) * 0.016, gpu_frame));
    }
    assert!(cache.is_empty());
    assert_eq!(Arc::strong_count(&handle), 1);
}

#[test]
fn v42_zc_010_skipped_seek_frame_propagates_hdr_metadata_to_shared() {
    ffmpeg::init().expect("ffmpeg init");
    let initial_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Pq,
        bt2020_primaries: true,
        ..VideoColorMetadata::default()
    };
    let shared = VideoPlaybackShared::new(
        VideoParams {
            width: 64,
            height: 64,
            fps: 30.0,
            sar_num: 1,
            sar_den: 1,
        },
        initial_meta,
    );
    let current_gen = shared.decode_generation();

    // シーク先行フレーム（表示時刻より前）のみに MaxCLL=4000 / MaxFALL=1000 が付いている場合
    let mut leading = Video::new(Pixel::YUV420P, 64, 64);
    unsafe {
        let sd = ffmpeg::ffi::av_frame_new_side_data(
            leading.as_mut_ptr(),
            ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
            8,
        );
        assert!(!sd.is_null());
        let bytes = std::slice::from_raw_parts_mut((*sd).data, 8);
        bytes[0..4].copy_from_slice(&4000_u32.to_ne_bytes());
        bytes[4..8].copy_from_slice(&1000_u32.to_ne_bytes());
    }
    let prior_meta = shared.color_metadata();
    let mut leading_meta = color_metadata_from_frame(&leading, prior_meta);
    let (mastering, max_cll, max_fall) = frame_hdr_side_data(&leading);
    leading_meta.merge_side_data(mastering, max_cll, max_fall);
    assert_eq!(leading_meta.max_cll, Some(4000));
    assert_eq!(leading_meta.max_fall, Some(1000));

    // 旧世代からのスキップフレームは共有状態を上書きしないこと
    let mut stale_edge = SeekEdgeFrame::default();
    let stale_frame = Video::new(Pixel::YUV420P, 64, 64);
    record_skipped_seek_frame(
        &shared,
        &mut stale_edge,
        prior_meta,
        leading_meta,
        0.1,
        stale_frame,
        current_gen.wrapping_add(1),
    );
    assert_eq!(shared.color_metadata().max_cll, None);

    // 現行世代のスキップフレームは共有状態へ HDR メタデータを反映すること
    let mut seek_edge = SeekEdgeFrame::default();
    record_skipped_seek_frame(
        &shared,
        &mut seek_edge,
        prior_meta,
        leading_meta,
        0.2,
        leading,
        current_gen,
    );
    assert_eq!(shared.color_metadata().max_cll, Some(4000));
    assert_eq!(shared.color_metadata().max_fall, Some(1000));

    // 後続の表示フレームに MaxCLL が無くても先行フレームの 4000 nit を引き継ぐこと
    let display_frame = Video::new(Pixel::YUV420P, 64, 64);
    let mut display_meta = color_metadata_from_frame(&display_frame, shared.color_metadata());
    let (m2, cll2, fall2) = frame_hdr_side_data(&display_frame);
    display_meta.merge_side_data(m2, cll2, fall2);
    assert_eq!(display_meta.max_cll, Some(4000));
    assert_eq!(display_meta.max_fall, Some(1000));
}

#[test]
fn v42_zc_011_continuous_gpu_zero_copy_playback_reports_async_peak_and_clears_on_seek() {
    let shared = VideoPlaybackShared::new(
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        },
    );
    shared.set_hdr_compute_peak(true);
    let gen0 = shared.decode_generation();
    let epoch0 = shared.transfer_epoch();

    // 毎フレーム frame_id が進む連続再生を模擬（exact_for_frame が None のまま推移）
    let frame1 = TimedYuv420Frame::new(
        0.0,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    );
    let frame2 = TimedYuv420Frame::new(
        0.016,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    );
    assert_ne!(frame1.frame_id(), frame2.frame_id());
    shared.push_frame(frame1);
    let due1 = shared.take_due_frame(0.0).expect("frame1");
    // 未計測時は None
    assert_eq!(shared.measured_peak_nits(), None);

    // 旧世代の非同期計測値は無視されること
    shared.record_gpu_async_peak_nits(gen0.wrapping_add(99), epoch0, 999.0);
    assert_eq!(shared.measured_peak_nits(), None);

    // 現行世代の非同期計測値（display_peak_nits）を記録すると IPC 参照で返り、
    // かつフレーム個別キャッシュは汚染されないこと（PRG-004 維持）
    shared.record_gpu_async_peak_nits(gen0, epoch0, 712.5);
    assert_eq!(due1.measured_peak_nits(), None);
    assert_eq!(shared.measured_peak_nits(), Some(712.5));

    // 次フレームへ進んでも個別キャッシュ未確定のまま連続再生ピークが返ること
    shared.push_frame(frame2);
    let due2 = shared.take_due_frame(0.016).expect("frame2");
    assert_eq!(due2.measured_peak_nits(), None);
    assert_eq!(shared.measured_peak_nits(), Some(712.5));

    // フレーム自身に exact_for_frame が確定すれば個別値が優先されること
    due2.set_measured_peak_nits(Some(888.0));
    assert_eq!(shared.measured_peak_nits(), Some(888.0));

    // clear() / シーク世代更新で旧シーンの非同期ピーク値が消去されること
    let next_gen = gen0 + 1;
    shared.clear();
    shared.set_decode_generation(next_gen);
    let frame3 = TimedYuv420Frame::new(
        10.0,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    );
    shared.push_frame(frame3);
    let _due3 = shared.take_due_frame(10.0).expect("frame3");
    assert_eq!(shared.measured_peak_nits(), None);

    // clear_queue_keep_cache() でも非同期ピーク値が消去されること
    shared.record_gpu_async_peak_nits(next_gen, epoch0, 450.0);
    assert_eq!(shared.measured_peak_nits(), Some(450.0));
    shared.clear_queue_keep_cache();
    let frame4 = TimedYuv420Frame::new(
        10.016,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    );
    shared.push_frame(frame4);
    let _due4 = shared.take_due_frame(10.016).expect("frame4");
    assert_eq!(shared.measured_peak_nits(), None);
}

#[test]
fn v42_zc_012_transfer_switch_hdr_to_sdr_to_hdr_invalidates_async_gpu_peak() {
    let hdr_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Pq,
        ..VideoColorMetadata::default()
    };
    let hlg_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Hlg,
        ..VideoColorMetadata::default()
    };
    let sdr_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt709,
        transfer: HdrTransfer::Sdr,
        ..VideoColorMetadata::default()
    };
    let shared = VideoPlaybackShared::new(
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        hdr_meta,
    );
    shared.set_hdr_compute_peak(true);
    let gen0 = shared.decode_generation();
    let epoch0 = shared.transfer_epoch();

    // PQ 区間で非同期ピーク 700.0 nit を記録
    shared.push_frame(TimedYuv420Frame::new(
        0.0,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    ));
    let _due1 = shared.take_due_frame(0.0).expect("hdr frame");
    shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
    assert_eq!(shared.measured_peak_nits(), Some(700.0));

    // シークなし（同一デコード世代）で SDR 区間へ切り替わると transfer_epoch が進みピーク値が失効すること
    shared.update_color_metadata_for_generation(sdr_meta, gen0);
    let epoch_sdr = shared.transfer_epoch();
    assert_eq!(epoch_sdr, epoch0 + 1);
    assert_eq!(shared.measured_peak_nits(), None);
    // SDR 区間中に遅延到着した記録も無視されること
    shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
    shared.record_gpu_async_peak_nits(gen0, epoch_sdr, 700.0);
    assert_eq!(shared.measured_peak_nits(), None);

    // 再度 HDR 区間へ戻っても旧 HDR 区間の 700.0 nit が復活しないこと（旧エポック記録も拒否）
    shared.update_color_metadata_for_generation(hdr_meta, gen0);
    let epoch_hdr2 = shared.transfer_epoch();
    assert_eq!(epoch_hdr2, epoch_sdr + 1);
    assert_eq!(shared.measured_peak_nits(), None);
    shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
    assert_eq!(shared.measured_peak_nits(), None);

    // 新しい HDR 区間で再計測された値のみが返ること
    shared.push_frame(
        TimedYuv420Frame::new(
            1.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        )
        .with_transfer_epoch(epoch_hdr2),
    );
    let _due2 = shared.take_due_frame(1.0).expect("hdr2 frame");
    shared.record_gpu_async_peak_nits(gen0, epoch_hdr2, 420.0);
    assert_eq!(shared.measured_peak_nits(), Some(420.0));

    // PQ -> HLG 直接切替でも transfer_epoch が進み旧 PQ ピーク値が失効すること
    shared.update_color_metadata_for_generation(hlg_meta, gen0);
    assert_eq!(shared.transfer_epoch(), epoch_hdr2 + 1);
    assert_eq!(shared.measured_peak_nits(), None);
}

#[test]
fn v42_zc_013_queued_pq_frame_keeps_epoch_and_peak_when_decoder_advances_to_hlg() {
    let pq_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Pq,
        ..VideoColorMetadata::default()
    };
    let hlg_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Hlg,
        ..VideoColorMetadata::default()
    };
    let shared = VideoPlaybackShared::new(
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        pq_meta,
    );
    shared.set_hdr_compute_peak(true);
    let gen0 = shared.decode_generation();

    // デコーダが PQ フレーム 1・2 を先行投入
    let ep_pq1 = shared
        .assign_decode_frame_metadata_for_generation(pq_meta, gen0)
        .expect("pq1 epoch");
    let pq1 = TimedYuv420Frame::new(
        0.0,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    )
    .with_transfer_epoch(ep_pq1);
    shared.push_frame_with_metadata_for_generation(pq1, pq_meta, gen0);

    let ep_pq2 = shared
        .assign_decode_frame_metadata_for_generation(pq_meta, gen0)
        .expect("pq2 epoch");
    assert_eq!(ep_pq1, ep_pq2);
    let pq2 = TimedYuv420Frame::new(
        0.016,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    )
    .with_transfer_epoch(ep_pq2);
    shared.push_frame_with_metadata_for_generation(pq2, pq_meta, gen0);

    // 表示側が PQ1 を提示し、PQ 区間のピーク 700.0 nit を記録
    let due_pq1 = shared.take_due_frame(0.0).expect("due pq1");
    assert_eq!(due_pq1.transfer_epoch(), ep_pq1);
    assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
    shared.record_gpu_async_peak_nits(gen0, due_pq1.transfer_epoch(), 700.0);
    assert_eq!(shared.measured_peak_nits(), Some(700.0));

    // デコーダが先行して HLG フレーム 3 をデコード・投入しても、
    // キューに PQ2 が残っている間は表示側のメタデータ・エポック・PQ ピークが維持されること
    let ep_hlg = shared
        .assign_decode_frame_metadata_for_generation(hlg_meta, gen0)
        .expect("hlg epoch");
    assert_eq!(ep_hlg, ep_pq1 + 1);
    let hlg3 = TimedYuv420Frame::new(
        0.033,
        Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
    )
    .with_transfer_epoch(ep_hlg);
    shared.push_frame_with_metadata_for_generation(hlg3, hlg_meta, gen0);

    // 最後の PQ フレーム（PQ2）の描画までは PQ メタデータ・PQ エポック・700.0 nit が維持されること
    let due_pq2 = shared.take_due_frame(0.016).expect("due pq2");
    assert_eq!(due_pq2.transfer_epoch(), ep_pq1);
    assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
    assert_eq!(shared.transfer_epoch(), ep_pq1);
    assert_eq!(shared.measured_peak_nits(), Some(700.0));

    // 最初の HLG フレーム（HLG3）の描画に切り替わった時点で初めて HLG メタデータ・新エポックへ移行し、
    // PQ 区間の 700.0 nit が引き継がれず、PQ エポックからの遅延記録も拒否されること
    let due_hlg3 = shared.take_due_frame(0.033).expect("due hlg3");
    assert_eq!(due_hlg3.transfer_epoch(), ep_hlg);
    assert_eq!(shared.color_metadata().transfer, HdrTransfer::Hlg);
    assert_eq!(shared.transfer_epoch(), ep_hlg);
    assert_eq!(shared.measured_peak_nits(), None);
    shared.record_gpu_async_peak_nits(gen0, due_pq2.transfer_epoch(), 700.0);
    assert_eq!(shared.measured_peak_nits(), None);

    // HLG エポック自身の計測値のみが受理されること
    shared.record_gpu_async_peak_nits(gen0, due_hlg3.transfer_epoch(), 180.0);
    assert_eq!(shared.measured_peak_nits(), Some(180.0));
}

#[test]
fn v42_zc_014_concurrent_measured_peak_nits_and_empty_queue_push_never_deadlocks() {
    let pq_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Pq,
        ..VideoColorMetadata::default()
    };
    let shared = Arc::new(VideoPlaybackShared::new(
        VideoParams {
            width: 1920,
            height: 1080,
            fps: 60.0,
            sar_num: 1,
            sar_den: 1,
        },
        pq_meta,
    ));
    shared.set_hdr_compute_peak(true);
    let gen0 = shared.decode_generation();
    let epoch0 = shared.transfer_epoch();
    // last_presented に未計測の GPU ゼロコピーフレームを 1 枚提示し、
    // measured_peak_nits() が decode_generation() を呼ぶ経路を活性化させる。
    shared.push_frame_with_metadata_for_generation(
        TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        )
        .with_transfer_epoch(epoch0),
        pq_meta,
        gen0,
    );
    let _initial = shared.take_due_frame(0.0).expect("initial frame");
    shared.record_gpu_async_peak_nits(gen0, epoch0, 600.0);

    let done = Arc::new(AtomicBool::new(false));
    let reader_shared = Arc::clone(&shared);
    let reader_done = Arc::clone(&done);
    let reader = std::thread::spawn(move || {
        for _ in 0..2000 {
            let peak = reader_shared.measured_peak_nits();
            assert_eq!(peak, Some(600.0));
        }
        reader_done.store(true, Ordering::Release);
    });

    let writer_shared = Arc::clone(&shared);
    let writer = std::thread::spawn(move || {
        for i in 1_u32..=2000 {
            let pts = f64::from(i) * 0.016;
            // 空キューへの補充（decode_write 保持中に last_presented 参照）と
            // 消費を反復し、reader との AB-BA デッドロックが起きないことを検証する。
            writer_shared.push_frame_with_metadata_for_generation(
                TimedYuv420Frame::new(
                    pts,
                    Yuv420Frame::new_gpu(
                        1920,
                        1080,
                        10,
                        1,
                        1,
                        true,
                        Arc::new(DummyGpuZeroCopyHandle),
                    ),
                )
                .with_transfer_epoch(epoch0),
                pq_meta,
                gen0,
            );
            let _ = writer_shared.take_due_frame(pts);
        }
    });

    reader
        .join()
        .expect("reader thread should finish without deadlock");
    writer
        .join()
        .expect("writer thread should finish without deadlock");
    assert!(done.load(Ordering::Acquire));
}

#[test]
fn resolve_video_fps_prefers_fps_hint_over_time_base_fallback_under_fpsprobesize_zero() {
    // DefaultDuration なし WebM (time_base = 1/1000) + fpsprobesize=0:
    // avg_frame_rate = 0/0, r_frame_rate = 1000/1
    let fps_webm = resolve_video_fps(
        ffmpeg::Rational::new(0, 1),
        ffmpeg::Rational::new(1000, 1),
        ffmpeg::Rational::new(1, 1000),
        Some(60.0),
    );
    assert_eq!(fps_webm, 60.0);

    // fps_hint なしでも 1000.0 の異常値は採用せず 30.0 へフォールバックする
    let fps_webm_no_hint = resolve_video_fps(
        ffmpeg::Rational::new(0, 1),
        ffmpeg::Rational::new(1000, 1),
        ffmpeg::Rational::new(1, 1000),
        None,
    );
    assert_eq!(fps_webm_no_hint, 30.0);

    // fMP4 (time_base = 1/15360) で r_frame_rate = 15360/1 が残る場合
    let fps_fmp4 = resolve_video_fps(
        ffmpeg::Rational::new(0, 0),
        ffmpeg::Rational::new(15360, 1),
        ffmpeg::Rational::new(1, 15360),
        Some(29.97),
    );
    assert!((fps_fmp4 - 29.97).abs() < 1e-6);

    // time_base = 1/120 で r_frame_rate = 120/1 (1/time_base 仮値) かつ fps_hint = 60.0 なら fps_hint を優先する
    let fps_tb_120 = resolve_video_fps(
        ffmpeg::Rational::new(0, 1),
        ffmpeg::Rational::new(120, 1),
        ffmpeg::Rational::new(1, 120),
        Some(60.0),
    );
    assert_eq!(fps_tb_120, 60.0);

    // 正常な avg_frame_rate がある場合はコンテナの avg_frame_rate を最優先する
    let fps_avg = resolve_video_fps(
        ffmpeg::Rational::new(24000, 1001),
        ffmpeg::Rational::new(1000, 1),
        ffmpeg::Rational::new(1, 1000),
        Some(60.0),
    );
    assert!((fps_avg - (24000.0 / 1001.0)).abs() < 1e-6);
}

#[test]
fn live_pts_resync_tracker_drops_transient_spikes_without_blocking_fifo_and_reanchors_on_sustained_jump(
) {
    use super::decoder::{LivePtsDecision, LivePtsResyncTracker};
    use crate::demux::LivePtsAnchor;

    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let mut tracker = LivePtsResyncTracker::new(Arc::clone(&anchor));
    let params = VideoParams {
        width: 16,
        height: 16,
        fps: 30.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::with_frame_capacities(
        params,
        VideoColorMetadata::default(),
        1024 * 1024,
        8,
    )
    .with_live_pts_anchor(Some(Arc::clone(&anchor)));

    // 非有限 PTS は DropOutlier として破棄し、アンカーを汚染しない
    assert_eq!(
        tracker.normalize_and_check_resync(f64::NAN),
        LivePtsDecision::DropOutlier
    );

    // 初回パケット（raw PTS = 7200.0s）を 0.0s にアンカー
    assert_eq!(
        tracker.normalize_and_check_resync(7200.0),
        LivePtsDecision::Accept {
            pts_seconds: 0.0,
            flush_queue: false,
        }
    );

    // 正常再生（master = 20.0s 付近）
    anchor.update_master_seconds(20.0);
    assert!(matches!(
        tracker.normalize_and_check_resync(7220.2),
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: false,
        } if (pts_seconds - 20.2).abs() < 1e-6
    ));

    // 一時的な 1〜2 フレームの前方 PTS スパイク（100.0s）は DropOutlier でキューへ積まない
    assert_eq!(
        tracker.normalize_and_check_resync(7300.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(
        tracker.normalize_and_check_resync(7300.033),
        LivePtsDecision::DropOutlier
    );
    // 後続の正常フレーム（20.3s）がキュー先頭を塞がれずそのまま提示できる
    let normal_decision = tracker.normalize_and_check_resync(7220.3);
    let normal_pts = match normal_decision {
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: false,
        } => pts_seconds,
        other => panic!("正常フレームが採用されること: {other:?}"),
    };
    assert!((normal_pts - 20.3).abs() < 1e-6);
    shared.push_frame_for_generation(test_timed_frame(normal_pts), 0);
    let presented = shared
        .take_due_frame(20.35)
        .expect("単発スパイク後の正常フレームが FIFO ブロックされず提示されること");
    assert!((presented.pts_seconds - 20.3).abs() < 1e-6);

    // 持続的な PTS 不連続（3 フレーム連続で 5 秒超乖離）で現在の master_seconds へ再アンカーし
    // 古い待機フレームのフラッシュを指示する
    assert_eq!(
        tracker.normalize_and_check_resync(100.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(
        tracker.normalize_and_check_resync(100.033),
        LivePtsDecision::DropOutlier
    );
    assert!(matches!(
        tracker.normalize_and_check_resync(100.066),
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: true,
        } if (pts_seconds - 20.35).abs() < 1e-6
    ));
    assert_eq!(anchor.epoch(), 1);

    // インバンド再接続（DemuxEvent::Reconnect { None } 相当）:
    // キュー内旧パケットを消費し終えてから begin_resync() を呼ぶことで、
    // 再接続後の新タイムライン初回パケットが現在の master_seconds へ正確に紐付く
    anchor.update_master_seconds(35.0);
    tracker.begin_resync();
    assert_eq!(anchor.epoch(), 2);
    assert!(matches!(
        tracker.normalize_and_check_resync(500.0),
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: false,
        } if (pts_seconds - 35.0).abs() < 1e-6
    ));
}

#[test]
fn flush_pending_queue_for_generation_respects_generation_and_preserves_error_and_last_presented() {
    let params = VideoParams {
        width: 16,
        height: 16,
        fps: 30.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::with_frame_capacities(
        params,
        VideoColorMetadata::default(),
        1024 * 1024,
        8,
    );

    // 世代 0 でフレームを 1 枚提示し、さらに待機フレームを 1 枚積む
    shared.push_frame_for_generation(test_timed_frame(1.0), 0);
    let _ = shared.take_due_frame(1.0).expect("1 枚目を提示");
    shared.push_frame_for_generation(test_timed_frame(2.0), 0);
    assert_eq!(shared.queue_len(), 1);

    // 現行世代 0 でフラッシュすると待機キューだけクリアされ、last_presented は保持される
    shared.flush_pending_queue_for_generation(0);
    assert_eq!(shared.queue_len(), 0);
    assert_eq!(shared.presented_pts_seconds(), Some(1.0));

    // セッション側で世代ブロック + エラー記録後に旧世代 0 からフラッシュを呼んでも
    // error と last_presented（および新世代キュー）は一切消去されない
    shared.block_decode_generation();
    shared.set_error("session error".to_string());
    shared.set_decode_generation(1);
    shared.push_frame_for_generation(test_timed_frame(3.0), 1);
    shared.flush_pending_queue_for_generation(0);
    assert_eq!(shared.error().as_deref(), Some("session error"));
    assert_eq!(shared.presented_pts_seconds(), Some(1.0));
    assert_eq!(shared.queue_len(), 1);
}

#[test]
fn video_playback_shared_take_due_frame_updates_live_pts_anchor_master_seconds() {
    use crate::demux::LivePtsAnchor;

    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let params = VideoParams {
        width: 16,
        height: 16,
        fps: 30.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::with_frame_capacities(
        params,
        VideoColorMetadata::default(),
        1024 * 1024,
        4,
    )
    .with_live_pts_anchor(Some(Arc::clone(&anchor)));

    assert!(shared.take_due_frame(12.75).is_none());
    assert!((anchor.master_seconds() - 12.75).abs() < 1e-6);
}

#[test]
fn jtl_03_clear_for_live_jump_discards_queue_and_step_frame_while_preserving_last_presented() {
    let params = VideoParams {
        width: 16,
        height: 16,
        fps: 30.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::new(params, VideoColorMetadata::default());
    shared.push_frame(test_timed_frame(1.0));
    shared.push_frame(test_timed_frame(2.0));
    shared.push_frame(test_timed_frame(3.0));

    // 1.0 秒フレームを提示して last_presented を確定させ、さらに step_frame / eof / error を立てる
    let presented = shared.take_due_frame(1.0).expect("presented frame");
    assert!((presented.pts_seconds - 1.0).abs() < 1e-6);
    assert_eq!(shared.queue_len(), 2);
    assert!(shared.cache_len() >= 1);
    shared.present_step_frame(test_timed_frame(2.0));
    assert!(shared.has_step_frame());
    assert_eq!(shared.presented_pts_seconds(), Some(2.0));
    shared.set_frame_cache_enabled(true);
    assert!(shared.is_frame_cache_enabled());
    shared.set_eof();
    shared.set_error("transient error".to_string());

    shared.clear_for_live_jump();

    assert_eq!(shared.queue_len(), 0, "待機キューは空になること");
    assert_eq!(shared.cache_len(), 0, "フレームキャッシュは空になること");
    assert!(
        !shared.is_frame_cache_enabled(),
        "D3D11VA ゼロコピー復帰のため frame_cache_enabled が false へ戻ること"
    );
    assert!(!shared.has_step_frame(), "step_frame がクリアされること");
    assert!(!shared.is_eof(), "eof_reached がリセットされること");
    assert!(shared.error().is_none(), "error がリセットされること");
    // step_frame がクリアされ、last_presented (pts=1.0) が保持されていること
    assert_eq!(shared.presented_pts_seconds(), Some(1.0));
    let retained = shared
        .frame_for_screenshot(99.0)
        .expect("暗転回避のため last_presented が保持されること");
    assert!((retained.pts_seconds - 1.0).abs() < 1e-6);
}

#[test]
fn i474_p2_01_video_playback_shared_preserves_first_failure_stage_and_message() {
    let params = VideoParams {
        width: 16,
        height: 16,
        fps: 30.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::new(params, VideoColorMetadata::default());
    shared.set_decode_generation(3);

    // 世代不一致のエラーは無視される
    assert!(!shared.set_decode_error_for_generation("stale decode".to_string(), 2));
    assert!(shared.failure().is_none());

    // 先勝ち: Demux のあとに Decode を書き込んでも一次原因 Demux が保持され、2 回目は false を返す
    assert!(shared.set_error_for_generation("demux broken pipe".to_string(), 3));
    assert!(!shared.set_decode_error_for_generation("secondary decode fail".to_string(), 3));
    assert_eq!(
        shared.failure(),
        Some(crate::model::StreamFailure {
            stage: crate::model::StreamErrorStage::Demux,
            message: "demux broken pipe".to_string(),
        })
    );

    // clear 後は再び登録でき、Decode 先勝ちも維持される
    shared.clear();
    assert!(shared.failure().is_none());
    assert!(shared.set_decode_error_for_generation("primary decode fail".to_string(), 3));
    assert!(!shared.set_error_for_generation("secondary demux fail".to_string(), 3));
    assert_eq!(
        shared.failure(),
        Some(crate::model::StreamFailure {
            stage: crate::model::StreamErrorStage::Decode,
            message: "primary decode fail".to_string(),
        })
    );
}

#[test]
fn i474_p2_02_format_video_decode_error_uses_colon_notation_and_redacts_secrets() {
    let secret = ["SIG", "SECRET", "98765"].concat();
    let formatted = super::decoder::format_video_decode_error(
        "d3d11va-zero-copy",
        crate::model::HwDecodeMode::D3d11va,
        true,
        &format!(
            "decoder failed for https://rr1.googlevideo.com/videoplayback?expire=1&sig={secret}"
        ),
    );
    assert!(
        formatted
            .starts_with("[backend: d3d11va-zero-copy, hwdec: d3d11va, output_started: true] "),
        "unexpected prefix: {formatted}"
    );
    assert!(
        !formatted.contains("backend=")
            && !formatted.contains("hwdec=")
            && !formatted.contains("output_started="),
        "must not contain '=' metadata keys: {formatted}"
    );
    assert!(formatted.contains("https://rr1.googlevideo.com/videoplayback?<redacted>"));
    assert!(!formatted.contains(&secret));
}
