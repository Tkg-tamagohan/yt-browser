#[cfg(windows)]
use std::sync::Mutex;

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
    // SAFETY: テスト用 `AVCodecContext` を確保・非 null 検証し、`AV_PIX_FMT_NONE` 終端配列を
    // `hardware_get_format` へ渡したうえで直後に `avcodec_free_context` で解放する。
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
        HardwareCopyBackend::D3d12va,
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
fn d3d12va_03_candidates_and_device_type() {
    use crate::model::HwDecodeMode;

    ffmpeg::init().expect("ffmpeg を初期化できること");
    assert_eq!(
        HardwareCopyBackend::D3d12va.device_type(),
        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA
    );
    assert_eq!(HardwareCopyBackend::D3d12va.name(), "d3d12va-copy");
    assert_eq!(
        hardware_candidates(HwDecodeMode::D3d12va),
        vec![HardwareCopyBackend::D3d12va]
    );
    assert_eq!(
        hardware_candidates(HwDecodeMode::D3d12vaCopy),
        vec![HardwareCopyBackend::D3d12va]
    );
    for mode in [
        HwDecodeMode::Auto,
        HwDecodeMode::AutoCopy,
        HwDecodeMode::AutoSafe,
    ] {
        #[cfg(target_os = "linux")]
        assert_eq!(
            hardware_candidates(mode),
            vec![
                HardwareCopyBackend::Vaapi,
                HardwareCopyBackend::Vulkan,
                HardwareCopyBackend::Nvdec,
            ]
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            hardware_candidates(mode),
            vec![
                HardwareCopyBackend::D3d11va,
                HardwareCopyBackend::D3d12va,
                HardwareCopyBackend::Nvdec,
                HardwareCopyBackend::Vulkan,
            ]
        );
    }
    #[cfg(windows)]
    {
        let found = find_hardware_decoder(
            ffmpeg::codec::Id::AV1,
            HardwareCopyBackend::D3d12va.device_type(),
        );
        assert!(
            found.is_some(),
            "Windows 同梱 FFmpeg の AV1 decoder が AV_HWDEVICE_TYPE_D3D12VA に対応していること"
        );
    }
}

#[test]
fn d3d12va_04_is_hardware_video_frame_detects_raw_d3d12_format() {
    let mut frame = Video::new(Pixel::YUV420P, 4, 2);
    assert!(!is_hardware_video_frame(&frame));
    let nv12 = Video::new(Pixel::NV12, 4, 2);
    assert!(!is_hardware_video_frame(&nv12));

    // SAFETY: テスト専用の `AVFrame` のスカラー `format` フィールドを一時的に差し替えて判定を検証し、
    // 破棄前に元のフォーマットへ戻す（`buf[]` は変更しない）。
    unsafe {
        let ptr = frame.as_mut_ptr();
        let original = (*ptr).format;
        for hw_fmt in [
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VULKAN,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11VA_VLD,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_QSV,
        ] {
            (*ptr).format = hw_fmt as i32;
            assert!(
                is_hardware_video_frame(&frame),
                "{hw_fmt:?} は HW フレームとして判定されるべき"
            );
        }
        (*ptr).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
        assert!(!is_hardware_video_frame(&frame));
        (*ptr).format = original;
    }
}

#[test]
fn d3d12va_07_reused_transfer_resets_when_hw_frame_shape_changes() {
    let make_src_with_hw_shape = |display_w: u32,
                                  display_h: u32,
                                  coded_w: i32,
                                  coded_h: i32,
                                  sw_format: ffmpeg::ffi::AVPixelFormat|
     -> Video {
        let mut src = Video::new(Pixel::NV12, display_w, display_h);
        // SAFETY: `av_buffer_allocz` でゼロ初期化した `AVHWFramesContext` を `src.hw_frames_ctx` へ
        // 移譲するため、`Video::drop`（`av_frame_free`）で確実に解放される。
        unsafe {
            let buf_ref = ffmpeg::ffi::av_buffer_allocz(std::mem::size_of::<
                ffmpeg::ffi::AVHWFramesContext,
            >());
            assert!(!buf_ref.is_null());
            let frames_ctx = (*buf_ref).data as *mut ffmpeg::ffi::AVHWFramesContext;
            (*frames_ctx).width = coded_w;
            (*frames_ctx).height = coded_h;
            (*frames_ctx).sw_format = sw_format;
            (*src.as_mut_ptr()).hw_frames_ctx = buf_ref;
        }
        src
    };

    let init_shape = HwFrameShape {
        width: 1920,
        height: 1088,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
    };

    // 1. 表示寸法も AVHWFramesContext 形状も一致する定常フレームではバッファを再利用する。
    let mut dst = HwTransferScratch::empty();
    *dst.frame_mut() = Video::new(Pixel::NV12, 16, 16);
    dst.set_allocated_hw_shape_for_test(Some(init_shape));
    let same_src = make_src_with_hw_shape(
        16,
        16,
        1920,
        1088,
        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
    );
    // SAFETY: `dst` と `same_src` は互いに独立した有効な `Video` を保持する。
    let (had_buf, released, shape) =
        unsafe { prepare_reused_transfer_buffer(&mut dst, same_src.as_ptr()) };
    assert!(had_buf);
    assert!(!released, "形状一致時は既存バッファを再利用すること");
    assert_eq!(shape, Some(init_shape));
    assert_eq!(dst.allocated_hw_shape(), Some(init_shape));
    // SAFETY: `dst.frame().as_ptr()` は有効な `AVFrame*`。
    assert!(unsafe { !(*dst.frame().as_ptr()).buf[0].is_null() });

    // 2. 表示寸法 16x16 が不変のまま符号化高さ・幅または sw_format が変化したときは事前解放する。
    for (coded_w, coded_h, sw_fmt, label) in [
        (
            1920,
            1104,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            "coded_height拡大",
        ),
        (
            1936,
            1088,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            "coded_width拡大",
        ),
        (
            1920,
            1088,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
            "sw_format変化",
        ),
    ] {
        let mut dst = HwTransferScratch::empty();
        *dst.frame_mut() = Video::new(Pixel::NV12, 16, 16);
        dst.set_allocated_hw_shape_for_test(Some(init_shape));
        let changed_src = make_src_with_hw_shape(16, 16, coded_w, coded_h, sw_fmt);
        // SAFETY: `dst` と `changed_src` は互いに独立した有効な `Video` を保持する。
        let (had_buf, released, src_shape) =
            unsafe { prepare_reused_transfer_buffer(&mut dst, changed_src.as_ptr()) };
        assert!(had_buf, "{label}");
        assert!(released, "{label}: 事前解放されること");
        assert_eq!(
            src_shape,
            Some(HwFrameShape {
                width: coded_w,
                height: coded_h,
                sw_format: sw_fmt as i32,
            }),
            "{label}"
        );
        assert_eq!(dst.allocated_hw_shape(), None, "{label}");
        // SAFETY: `dst.frame().as_ptr()` は有効な `AVFrame*`。
        let buf_is_null = unsafe { (*dst.frame().as_ptr()).buf[0].is_null() };
        assert!(buf_is_null, "{label}: av_frame_unref 済みであること");
    }

    // 3. 転送元または確保時の hw_frames_ctx 形状が不明な場合も fail-closed で事前解放する。
    let mut dst_unknown_alloc = HwTransferScratch::empty();
    *dst_unknown_alloc.frame_mut() = Video::new(Pixel::NV12, 16, 16);
    // SAFETY: `dst_unknown_alloc` と `same_src` は互いに独立した有効な `Video`。
    let (had_buf, released, _) =
        unsafe { prepare_reused_transfer_buffer(&mut dst_unknown_alloc, same_src.as_ptr()) };
    assert!(had_buf);
    assert!(released, "確保時形状不明時は fail-closed で解放すること");
    assert_eq!(dst_unknown_alloc.allocated_hw_shape(), None);

    let mut dst_unknown_src = HwTransferScratch::empty();
    *dst_unknown_src.frame_mut() = Video::new(Pixel::NV12, 16, 16);
    dst_unknown_src.set_allocated_hw_shape_for_test(Some(init_shape));
    let no_ctx_src = Video::new(Pixel::NV12, 16, 16);
    // SAFETY: `dst_unknown_src` と `no_ctx_src` は互いに独立した有効な `Video`。
    let (had_buf, released, src_shape) =
        unsafe { prepare_reused_transfer_buffer(&mut dst_unknown_src, no_ctx_src.as_ptr()) };
    assert!(had_buf);
    assert!(released, "転送元形状不明時は fail-closed で解放すること");
    assert_eq!(src_shape, None);
    assert_eq!(dst_unknown_src.allocated_hw_shape(), None);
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
    // SAFETY: `context` はローカル所有の有効な `AVCodecContext` であり、スカラー設定値の読み取りのみ行う。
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
    // SAFETY: `src`・`dst` はローカル独占所有の有効かつ非エイリアスな `AVFrame` であり、
    // side_data 追加および `copy_reused_transfer_scalar_props` の `# Safety` 前提を満たす。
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
    // SAFETY: `leading` はローカル独占所有の有効な `AVFrame`。`av_frame_new_side_data(..., 8)` が
    // 返した非 null `AVFrameSideData` の `data` は 8 バイト確保済みのため `from_raw_parts_mut` は境界内。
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
fn lpts_01_monotonic_decode_lag_suppresses_resync_and_true_backward_jump_reanchors() {
    use super::decoder::{LivePtsDecision, LivePtsResyncTracker};
    use crate::demux::LivePtsAnchor;

    let anchor = Arc::new(LivePtsAnchor::new(0.0));
    let mut tracker = LivePtsResyncTracker::new(Arc::clone(&anchor));

    // 初回フレーム: raw = 7200.0 -> normalized = 0.0
    assert_eq!(
        tracker.normalize_and_check_resync(7200.0),
        LivePtsDecision::Accept {
            pts_seconds: 0.0,
            flush_queue: false,
        }
    );

    // master が 12 秒先へ進んだ状態（デコード遅延）でも、raw PTS が単調増加中なら
    // resync_if_epoch を呼ばず Track 1 追いつき制御へ委譲する。
    anchor.update_master_seconds(12.0);
    for (idx, raw) in [7200.033, 7200.066, 7200.100, 7200.133, 7200.166]
        .into_iter()
        .enumerate()
    {
        let expected = raw - 7200.0;
        let decision = tracker.normalize_and_check_resync(raw);
        assert!(
            matches!(
                decision,
                LivePtsDecision::Accept {
                    pts_seconds,
                    flush_queue: false,
                } if (pts_seconds - expected).abs() < 1e-6
            ),
            "単調増加中の遅延フレーム {idx} が誤って再同期された: {decision:?}"
        );
    }
    assert_eq!(anchor.epoch(), 0);

    // B フレーム程度の小幅逆行（-0.1s）も単調増加扱いで再同期しない。
    let bframe_decision = tracker.normalize_and_check_resync(7200.066);
    assert!(matches!(
        bframe_decision,
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: false,
        } if (pts_seconds - 0.066).abs() < 1e-6
    ));
    assert_eq!(anchor.epoch(), 0);

    // 乱高下する負方向異常値（100.0 -> 500.0 -> 200.0）は安定しないため再同期しない。
    assert_eq!(
        tracker.normalize_and_check_resync(100.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(
        tracker.normalize_and_check_resync(500.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(
        tracker.normalize_and_check_resync(200.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(anchor.epoch(), 0);

    // 真の不連続逆行（raw - last_raw < -1.0 の後に 3 フレーム安定）で初めて再アンカーする。
    assert_eq!(
        tracker.normalize_and_check_resync(10.0),
        LivePtsDecision::DropOutlier
    );
    assert_eq!(
        tracker.normalize_and_check_resync(10.033),
        LivePtsDecision::DropOutlier
    );
    assert!(matches!(
        tracker.normalize_and_check_resync(10.066),
        LivePtsDecision::Accept {
            pts_seconds,
            flush_queue: true,
        } if (pts_seconds - 12.0).abs() < 1e-6
    ));
    assert_eq!(anchor.epoch(), 1);
}

#[test]
fn slot_02_has_due_frame_checks_tolerance_nan_and_step_without_consuming() {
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
    );
    assert!(!shared.has_due_frame(1.0));
    shared.push_frame_for_generation(test_timed_frame(1.0), 0);
    // 30fps の tolerance は 1/60s ≒ 0.0167s
    assert!(!shared.has_due_frame(0.95));
    assert!(!shared.has_due_frame(f64::NAN));
    assert!(shared.has_due_frame(0.99));
    // 非破壊であること
    assert!(shared.take_due_frame(1.0).is_some());
    assert!(!shared.has_due_frame(1.0));

    shared.present_step_frame(test_timed_frame(5.0));
    assert!(shared.has_due_frame(0.0));
    assert!(shared.take_due_frame(0.0).is_some());
}

#[test]
fn catchup_01_stage_transitions_hysteresis_and_skip_budget() {
    use super::decoder::{
        CatchupGuard, CatchupStage, VideoCatchupController, CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS,
    };
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut ctrl = VideoCatchupController::new();
    let active = CatchupGuard {
        hardware_output_started: true,
        ..CatchupGuard::default()
    };

    // 閾値以下は Stage 0 のまま（浮動小数点誤差を避けるため基準 PTS = 0.0 で境界値検証）
    let d = ctrl.observe_frame(t0, 0.15, 0.0, active);
    assert_eq!(d.stage, CatchupStage::Normal);
    assert!(!d.skip_transfer_and_push);
    assert!(!d.set_discard_nonref);

    // lag > 0.15s で Stage 1 へ入り、連続スキップ上限で 1 フレーム強制投入する
    let mut forced = false;
    for i in 0..=CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS {
        let d = ctrl.observe_frame(
            t0 + Duration::from_millis(u64::from(i) * 16),
            0.20,
            0.0,
            active,
        );
        assert_eq!(d.stage, CatchupStage::SkipOutput);
        assert!(!d.set_discard_nonref);
        if !d.skip_transfer_and_push {
            assert_eq!(i, CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS);
            forced = true;
        }
    }
    assert!(
        forced,
        "最大連続スキップ上限で 1 フレーム強制投入されること"
    );

    // 0.05 < lag <= 0.15 ではヒステリシスにより Stage 1 を維持
    assert_eq!(
        ctrl.observe_frame(t0 + Duration::from_secs(1), 0.08, 0.0, active)
            .stage,
        CatchupStage::SkipOutput
    );
    // lag <= 0.05 で Stage 0 へ復帰
    let recovered = ctrl.observe_frame(t0 + Duration::from_secs(1), 0.05, 0.0, active);
    assert_eq!(recovered.stage, CatchupStage::Normal);
    assert!(!recovered.skip_transfer_and_push);

    // lag > 0.45s で Stage 2（AVDISCARD_NONREF）へ入り、0.10s 以下で解除される
    let s2 = ctrl.observe_frame(t0 + Duration::from_secs(2), 0.50, 0.0, active);
    assert_eq!(s2.stage, CatchupStage::DiscardNonRef);
    assert!(s2.set_discard_nonref);
    let s2_hold = ctrl.observe_frame(t0 + Duration::from_secs(2), 0.20, 0.0, active);
    assert_eq!(s2_hold.stage, CatchupStage::DiscardNonRef);
    assert!(s2_hold.set_discard_nonref);
    let s2_exit = ctrl.observe_frame(t0 + Duration::from_secs(2), 0.10, 0.0, active);
    assert_eq!(s2_exit.stage, CatchupStage::SkipOutput);
    assert!(!s2_exit.set_discard_nonref);
}

#[test]
fn catchup_02_stage3_requires_streak_cooldown_and_resumes_or_demotes() {
    use super::decoder::{
        CatchupGuard, CatchupPacketDecision, CatchupStage, VideoCatchupController,
        CATCHUP_STAGE3_COOLDOWN, CATCHUP_STAGE3_MAX_PACKET_SKIPS,
    };
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut ctrl = VideoCatchupController::new();
    let active = CatchupGuard {
        hardware_output_started: true,
        ..CatchupGuard::default()
    };

    // lag > 1.50s が連続 2 回ではまだ Stage 2
    assert!(!ctrl.observe_frame(t0, 12.0, 10.0, active).enter_stage3);
    assert!(!ctrl.observe_frame(t0, 12.0, 10.0, active).enter_stage3);
    assert_eq!(ctrl.stage(), CatchupStage::DiscardNonRef);
    // 3 回目で Stage 3 へ進入
    let enter = ctrl.observe_frame(t0, 12.0, 10.0, active);
    assert_eq!(enter.stage, CatchupStage::SkipToKeyframe);
    assert!(enter.enter_stage3);

    // 非キーフレームや古すぎるキーフレームはスキップ
    assert_eq!(
        ctrl.on_packet(t0, false, Some(11.8), 12.0, active),
        CatchupPacketDecision::SkipPacket
    );
    assert_eq!(
        ctrl.on_packet(t0, true, Some(11.0), 12.0, active),
        CatchupPacketDecision::SkipPacket
    );
    // master - 0.50s 以上の新キーフレームで flush + Stage 0 復帰
    assert_eq!(
        ctrl.on_packet(t0, true, Some(11.5), 12.0, active),
        CatchupPacketDecision::DecodeNormal {
            flush_before_decode: true,
            set_discard_nonref: false,
            await_keyframe: false,
        }
    );
    assert_eq!(ctrl.stage(), CatchupStage::Normal);

    // クールダウン 1.5s 未満では 3 連続でも Stage 3 へ再進入しない
    for _ in 0..3 {
        assert!(
            !ctrl
                .observe_frame(t0 + Duration::from_millis(1400), 15.0, 10.0, active)
                .enter_stage3
        );
    }
    assert_eq!(ctrl.stage(), CatchupStage::DiscardNonRef);

    // クールダウン経過後は再進入でき、360 パケット超過でも非キーフレームでは再開しない
    let t1 = t0 + CATCHUP_STAGE3_COOLDOWN;
    assert!(!ctrl.observe_frame(t1, 15.0, 10.0, active).enter_stage3);
    assert!(!ctrl.observe_frame(t1, 15.0, 10.0, active).enter_stage3);
    assert!(ctrl.observe_frame(t1, 15.0, 10.0, active).enter_stage3);
    assert_eq!(CATCHUP_STAGE3_MAX_PACKET_SKIPS, 360);
    for _ in 0..=CATCHUP_STAGE3_MAX_PACKET_SKIPS {
        assert_eq!(
            ctrl.on_packet(t1, false, Some(14.0), 15.0, active),
            CatchupPacketDecision::SkipPacket
        );
    }
    // タイムアウト緩和後は古いキーフレーム（pts < master - 0.50）で flush して Stage 2 へ降格する
    assert_eq!(
        ctrl.on_packet(t1, true, Some(12.0), 15.0, active),
        CatchupPacketDecision::DecodeNormal {
            flush_before_decode: true,
            set_discard_nonref: true,
            await_keyframe: false,
        }
    );
    assert_eq!(ctrl.stage(), CatchupStage::DiscardNonRef);

    // Stage 3 途中でガード（一時停止など）により復帰する場合も、非キーフレームなら flush + await_keyframe とする
    let t2 = t1 + CATCHUP_STAGE3_COOLDOWN;
    assert!(!ctrl.observe_frame(t2, 20.0, 10.0, active).enter_stage3);
    assert!(!ctrl.observe_frame(t2, 20.0, 10.0, active).enter_stage3);
    assert!(ctrl.observe_frame(t2, 20.0, 10.0, active).enter_stage3);
    assert_eq!(
        ctrl.on_packet(
            t2,
            false,
            Some(19.0),
            20.0,
            CatchupGuard {
                paused: true,
                ..active
            },
        ),
        CatchupPacketDecision::DecodeNormal {
            flush_before_decode: true,
            set_discard_nonref: false,
            await_keyframe: true,
        }
    );
    assert_eq!(ctrl.stage(), CatchupStage::Normal);
}

#[test]
fn lpts_02_pending_audio_forward_gap_prevents_double_resync_on_shared_anchor() {
    use super::decoder::{LivePtsDecision, LivePtsResyncTracker};
    use crate::demux::LivePtsAnchor;
    use crate::model::{AudioSpec, StreamingPcmBuffer};

    let anchor = Arc::new(LivePtsAnchor::new(100.0));
    let buffer = StreamingPcmBuffer::new(
        AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        },
        2.0,
    );
    anchor.attach_pending_audio_jump_ns(buffer.pending_clock_jump_ns_handle());
    let mut tracker = LivePtsResyncTracker::new(Arc::clone(&anchor));

    // 初期アンカー: raw = 7300.0 -> norm = 100.0
    assert_eq!(
        tracker.normalize_and_check_resync(7300.0),
        LivePtsDecision::Accept {
            pts_seconds: 100.0,
            flush_queue: false,
        }
    );
    // 音声デコーダが +8.0s 前方スキップを SpscClockJumpQueue へ予約済み（未消費）
    assert!(buffer.push_clock_jump(0, 8_000_000_000));
    assert!((anchor.pending_audio_jump_seconds() - 8.0).abs() < 1e-6);

    // 音声消費完了前（master = 100.05s）に映像がスキップ後 3 フレームを受信しても二重再同期しない
    anchor.update_master_seconds(100.05);
    for raw in [7308.0, 7308.033, 7308.066] {
        let decision = tracker.normalize_and_check_resync(raw);
        assert!(
            matches!(
                decision,
                LivePtsDecision::Accept {
                    flush_queue: false,
                    ..
                }
            ),
            "音声前方ギャップ予約中に二重再同期が発生した: {decision:?}"
        );
    }
    assert_eq!(anchor.epoch(), 0);

    // 境界サンプル消費直後にライブ時計が進み、定期 update_master_seconds() が未到達でも
    // 残高解放とのタイミング差で二重再同期しないことを検証する。
    let live_clock_bits = Arc::new(std::sync::atomic::AtomicU64::new(100.05_f64.to_bits()));
    let reader_bits = Arc::clone(&live_clock_bits);
    anchor.attach_master_clock_reader(Arc::new(move || {
        f64::from_bits(reader_bits.load(Ordering::Acquire))
    }));
    let (delta, epoch) = buffer.take_clock_jump_offset_with_epoch(1);
    assert_eq!(delta, 8_000_000_000);
    // AudioClock::advance_with_offset -> release_pending_clock_jump_ns と同順
    live_clock_bits.store(108.05_f64.to_bits(), Ordering::Release);
    buffer.release_pending_clock_jump_ns(delta, epoch);
    assert_eq!(anchor.pending_audio_jump_seconds(), 0.0);
    assert!((anchor.master_seconds() - 108.05).abs() < 1e-6);

    for raw in [7308.100, 7308.133, 7308.166] {
        let decision = tracker.normalize_and_check_resync(raw);
        assert!(
            matches!(
                decision,
                LivePtsDecision::Accept {
                    flush_queue: false,
                    ..
                }
            ),
            "消費直後・定期更新未到達の窓で二重再同期が発生した: {decision:?}"
        );
    }
    assert_eq!(anchor.epoch(), 0);
}

#[test]
fn catchup_03_guards_and_nan_clock_always_force_stage0() {
    use super::decoder::{CatchupGuard, CatchupStage, VideoCatchupController};
    use std::time::Instant;

    let t0 = Instant::now();
    let active = CatchupGuard {
        hardware_output_started: true,
        ..CatchupGuard::default()
    };
    let guards = [
        (f64::NAN, active),
        (
            12.0,
            CatchupGuard {
                paused: true,
                ..active
            },
        ),
        (
            12.0,
            CatchupGuard {
                cache_leading_frames: true,
                ..active
            },
        ),
        (
            12.0,
            CatchupGuard {
                hardware_output_started: false,
                ..active
            },
        ),
        (
            12.0,
            CatchupGuard {
                draining_eof: true,
                ..active
            },
        ),
        (
            12.0,
            CatchupGuard {
                step_pending: true,
                ..active
            },
        ),
    ];
    for (master, guard) in guards {
        let mut ctrl = VideoCatchupController::new();
        assert_eq!(
            ctrl.observe_frame(t0, 11.0, 10.0, active).stage,
            CatchupStage::DiscardNonRef
        );
        let d = ctrl.observe_frame(t0, master, 10.0, guard);
        assert_eq!(d.stage, CatchupStage::Normal);
        assert!(!d.skip_transfer_and_push);
        assert!(!d.set_discard_nonref);
        assert!(!d.enter_stage3);
    }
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
    assert!(matches!(
        shared.presented_pts_and_time(),
        Some((pts, Some(_))) if (pts - 1.0).abs() < 1e-6
    ));
    shared.present_step_frame(test_timed_frame(2.0));
    assert!(shared.has_step_frame());
    assert_eq!(shared.presented_pts_and_time(), Some((2.0, None)));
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
    // step_frame がクリアされ、last_presented (pts=1.0) は保持しつつ presented_at は None へ戻ること
    assert_eq!(shared.presented_pts_and_time(), Some((1.0, None)));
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

fn generate_vp9_keyframe_packets(
    tag: &str,
) -> (
    ffmpeg::codec::Parameters,
    ffmpeg::Rational,
    Vec<ffmpeg::Packet>,
) {
    use std::process::Command;

    ffmpeg::init().expect("ffmpeg init");
    let path = std::env::temp_dir().join(format!("ytb-i482-{tag}-{}.mkv", std::process::id()));
    let status = Command::new(crate::demux::ffmpeg_executable_for_test())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64:r=10:d=1.0",
            "-c:v",
            "libvpx-vp9",
            "-g",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "VP9 テストクリップ生成に失敗しました");

    let mut ictx = ffmpeg::format::input(&path).expect("open generated vp9");
    let stream = ictx
        .streams()
        .best(Type::Video)
        .expect("video stream exists");
    let video_index = stream.index();
    let parameters = stream.parameters();
    let time_base = stream.time_base();
    let mut packets = Vec::new();
    for (s, pkt) in ictx.packets() {
        if s.index() == video_index {
            packets.push(pkt);
        }
    }
    drop(ictx);
    let _ = std::fs::remove_file(&path);
    assert!(
        packets.iter().any(|p| p.is_key()),
        "少なくとも 1 つのキーフレームパケットが存在すること"
    );
    (parameters, time_base, packets)
}

fn make_corrupt_packet(is_key: bool, pts: i64) -> ffmpeg::Packet {
    let mut pkt = ffmpeg::Packet::copy(&[0xFF, 0x00, 0xFE, 0x01, 0xAA, 0x55, 0x13, 0x37]);
    pkt.set_pts(Some(pts));
    pkt.set_dts(Some(pts));
    if is_key {
        pkt.set_flags(ffmpeg::packet::Flags::KEY);
    } else {
        pkt.set_flags(ffmpeg::packet::Flags::empty());
    }
    pkt
}

fn clone_packet_with_key_and_pts(src: &ffmpeg::Packet, is_key: bool, pts: i64) -> ffmpeg::Packet {
    let mut pkt = src.clone();
    pkt.set_pts(Some(pts));
    pkt.set_dts(Some(pts));
    if is_key {
        pkt.set_flags(ffmpeg::packet::Flags::KEY);
    } else {
        pkt.set_flags(ffmpeg::packet::Flags::empty());
    }
    pkt
}

fn make_test_video_shared() -> Arc<VideoPlaybackShared> {
    Arc::new(VideoPlaybackShared::new(
        VideoParams {
            width: 64,
            height: 64,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        },
        VideoColorMetadata::default(),
    ))
}

#[test]
fn i482_vid_01_reconnect_skips_non_keyframes_and_caps_skip_count() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid01");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();

    // (a) Reconnect 後の非キーフレーム（破損含む）を破棄し、次のキーフレームから正常再開すること
    {
        let (decoder, hardware_copy) =
            super::hwdec::open_video_decoder(parameters.clone(), crate::model::HwDecodeMode::No)
                .expect("open sw vp9");
        let prepared = super::decoder::PreparedVideoDecoder {
            decoder: Some(decoder),
            hardware_copy,
            hwdec_mode: crate::model::HwDecodeMode::No,
            #[cfg(windows)]
            zero_copy: None,
            #[cfg(windows)]
            device_provider: None,
            #[cfg(windows)]
            zero_copy_device_lock: Arc::new(Mutex::new(None)),
            parameters: parameters.clone(),
            time_base,
            pts_origin_seconds: 0.0,
            live_pts_anchor: None,
        };
        let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
        let shared = make_test_video_shared();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let stream = Arc::clone(&stream);
            let shared = Arc::clone(&shared);
            let cancel = Arc::clone(&cancel);
            move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
        });

        stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 0));
        stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
            discard_before_seconds: None,
        });
        // 上限超過数（20 個）の破損非キーフレームを送っても awaiting_keyframe で破棄されるため失敗しない
        for i in 1..=20 {
            stream.push_packet_for_test(make_corrupt_packet(false, i * 100));
        }
        stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 2500));
        stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.is_eof() && shared.failure().is_none() && Instant::now() < deadline {
            let _ = shared.take_due_frame(100.0);
            thread::yield_now();
        }
        cancel.store(true, Ordering::Release);
        stream.close();
        worker.join().expect("video worker join");

        assert!(
            shared.failure().is_none(),
            "Reconnect 後の非キーフレーム破棄でエラー終了してはならない: {:?}",
            shared.failure()
        );
        assert!(shared.is_eof(), "EOF まで正常完走すること");
    }

    // (b) is_key() が立たないパケット列でも MAX_KEYFRAME_SKIP_PACKETS で待機解除されデコードされること
    {
        let (decoder, hardware_copy) =
            super::hwdec::open_video_decoder(parameters.clone(), crate::model::HwDecodeMode::No)
                .expect("open sw vp9");
        let prepared = super::decoder::PreparedVideoDecoder {
            decoder: Some(decoder),
            hardware_copy,
            hwdec_mode: crate::model::HwDecodeMode::No,
            #[cfg(windows)]
            zero_copy: None,
            #[cfg(windows)]
            device_provider: None,
            #[cfg(windows)]
            zero_copy_device_lock: Arc::new(Mutex::new(None)),
            parameters,
            time_base,
            pts_origin_seconds: 0.0,
            live_pts_anchor: None,
        };
        let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
        let shared = make_test_video_shared();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let stream = Arc::clone(&stream);
            let shared = Arc::clone(&shared);
            let cancel = Arc::clone(&cancel);
            move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
        });

        stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
            discard_before_seconds: None,
        });
        for i in 0..super::decoder::MAX_KEYFRAME_SKIP_PACKETS {
            stream.push_packet_for_test(make_corrupt_packet(false, i64::from(i) * 10));
        }
        // 121 個目は KEY フラグなしの実 VP9 IDR フレーム: スキップ上限到達で待機解除されて復号される
        stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, false, 5000));
        stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

        let mut decoded_pts = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            while let Some(frame) = shared.take_due_frame(100.0) {
                decoded_pts.push(frame.pts_seconds);
            }
            if shared.is_eof() || shared.failure().is_some() {
                while let Some(frame) = shared.take_due_frame(100.0) {
                    decoded_pts.push(frame.pts_seconds);
                }
                break;
            }
            thread::yield_now();
        }
        cancel.store(true, Ordering::Release);
        stream.close();
        worker.join().expect("video worker join");

        assert!(shared.failure().is_none(), "{:?}", shared.failure());
        assert!(
            !decoded_pts.is_empty(),
            "MAX_KEYFRAME_SKIP_PACKETS 到達後に KEY フラグなしパケットが復号されること"
        );
    }
}

fn open_single_thread_test_decoder(
    parameters: &ffmpeg::codec::Parameters,
) -> ffmpeg::decoder::Video {
    let mut ctx = ffmpeg::codec::context::Context::from_parameters(parameters.clone())
        .expect("codec context from params");
    // SAFETY: `ctx` はローカル独占所有の未オープン `AVCodecContext` であり、`thread_count` のみ設定する。
    unsafe {
        (*ctx.as_mut_ptr()).thread_count = 1;
    }
    ctx.decoder().video().expect("single-thread video decoder")
}

#[test]
fn i482_vid_02_transient_invalid_data_recovers_resets_counter_and_latches_on_cap() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid02");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();
    // 境界値（連続 8 回回復・9 回目終端・1 フレーム出力でカウンタ 0 リセット）を厳密検証するため
    // 1 パケット単位で同期応答する単スレッドデコーダで実行する。
    let decoder = open_single_thread_test_decoder(&parameters);
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(decoder),
        hardware_copy: false,
        hwdec_mode: crate::model::HwDecodeMode::No,
        #[cfg(windows)]
        zero_copy: None,
        #[cfg(windows)]
        device_provider: None,
        #[cfg(windows)]
        zero_copy_device_lock: Arc::new(Mutex::new(None)),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };
    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    let wait_for_frame_at_or_after = |min_pts_sec: f64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(frame) = shared.take_due_frame(1000.0) {
                if frame.pts_seconds >= min_pts_sec {
                    return frame;
                }
            }
            assert!(
                shared.failure().is_none(),
                "上限未満の連続 InvalidData で失敗してはならない: {:?}",
                shared.failure()
            );
            thread::yield_now();
        }
        panic!("expected decoded frame at >= {min_pts_sec}s");
    };

    // 1. 初回正常キーフレーム出力
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 0));
    let _ = wait_for_frame_at_or_after(0.0);

    // 2. 連続 3 回の破損キーフレーム (< 8) -> 正常キーフレームで回復しカウンタ 0 リセット
    for i in 1..=3 {
        stream.push_packet_for_test(make_corrupt_packet(true, 1000 + i * 10));
    }
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 2000));
    let _ = wait_for_frame_at_or_after(2.0);

    // 3. 連続 MAX_CONSECUTIVE_INVALID_DATA (8 回ちょうど) -> まだ上限内なので正常キーフレームで回復できる
    for i in 1..=super::decoder::MAX_CONSECUTIVE_INVALID_DATA {
        stream.push_packet_for_test(make_corrupt_packet(true, 3000 + i64::from(i) * 10));
    }
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 4000));
    let _ = wait_for_frame_at_or_after(4.0);

    // 4. 連続 MAX_CONSECUTIVE_INVALID_DATA + 1 (9 回) で終端ラッチへ遷移し、
    //    後続パケットを pop_control_or_wait で保持すること
    for i in 0..=super::decoder::MAX_CONSECUTIVE_INVALID_DATA {
        stream.push_packet_for_test(make_corrupt_packet(true, 5000 + i64::from(i) * 10));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.failure().is_none() && Instant::now() < deadline {
        let _ = shared.take_due_frame(1000.0);
        thread::yield_now();
    }
    let failure = shared
        .failure()
        .expect("連続 InvalidData 上限超過で終端エラーになること");
    assert_eq!(failure.stage, crate::model::StreamErrorStage::Decode);

    // 終端ラッチ直後（キュー空）に Reconnect を投入し、実際に pop されても
    // decode_failed が解除されないこと、その後に積んだパケットが消費されず
    // バックプレッシャを保持することを確認する。
    let deadline = Instant::now() + Duration::from_secs(2);
    while stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
        thread::yield_now();
    }
    assert_eq!(
        stream.queued_events_len_for_test(),
        0,
        "ラッチ確定時点で破損パケットキューが消費済みであること"
    );
    stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
        discard_before_seconds: None,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
        thread::yield_now();
    }
    assert_eq!(
        stream.queued_events_len_for_test(),
        0,
        "decode_failed 中でも制御イベント Reconnect は pop されて処理されること"
    );
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 90_000));
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 90_100));
    thread::sleep(Duration::from_millis(30));
    assert!(
        stream.queued_events_len_for_test() >= 2,
        "decode_failed 中の Reconnect 後もラッチが維持されパケットが消費されてはならない"
    );

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[test]
fn i482_vid_03_midstream_hw_failure_falls_back_once_to_sw_then_latches_on_second_failure() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid03");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();
    // 物理 GPU 不要で再生途中 HW→SW フォールバック経路を実検証するため、
    // HW デコーダ相当の単スレッドデコーダに hardware_copy=true を設定して模擬する。
    let decoder = open_single_thread_test_decoder(&parameters);
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(decoder),
        hardware_copy: true,
        hwdec_mode: crate::model::HwDecodeMode::AutoCopy,
        #[cfg(windows)]
        zero_copy: None,
        #[cfg(windows)]
        device_provider: None,
        #[cfg(windows)]
        zero_copy_device_lock: Arc::new(Mutex::new(None)),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };
    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    let wait_for_frame_at_or_after = |min_pts_sec: f64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(frame) = shared.take_due_frame(1000.0) {
                if frame.pts_seconds >= min_pts_sec {
                    return frame;
                }
            }
            assert!(
                shared.failure().is_none(),
                "1 回目の再生途中 HW 失敗は SW へフォールバックしエラー終端しないこと: {:?}",
                shared.failure()
            );
            thread::yield_now();
        }
        panic!("expected decoded frame at >= {min_pts_sec}s");
    };

    // 1. 初回出力で hardware_output_started = true を確定させる
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 0));
    let _ = wait_for_frame_at_or_after(0.0);

    // 2. 連続 InvalidData 上限超過（9 回ちょうど）で 1 回だけ再生途中 SW フォールバック
    //    （open_video_decoder(..., HwDecodeMode::No)）が発動すること
    for i in 0..=super::decoder::MAX_CONSECUTIVE_INVALID_DATA {
        stream.push_packet_for_test(make_corrupt_packet(true, 1000 + i64::from(i) * 10));
    }
    // フォールバック直後は awaiting_keyframe=true のため非キーフレーム破損パケットは破棄され、
    // 続くキーフレーム群で SW デコーダ（FF_THREAD_FRAME 並列）のパイプラインを押し出して復帰する
    stream.push_packet_for_test(make_corrupt_packet(false, 4500));
    let sw_fill_count = software_decoder_thread_count() + 4;
    for i in 0..sw_fill_count {
        stream.push_packet_for_test(clone_packet_with_key_and_pts(
            &keyframe,
            true,
            5000 + (i as i64) * 100,
        ));
    }
    let recovered = wait_for_frame_at_or_after(5.0);
    assert!(
        recovered.pts_seconds >= 5.0,
        "SW フォールバック後のキーフレームから描画が継続すること"
    );

    // 3. SW 切替後に再び連続上限超過すると終端ラッチへ落ちること（backend: software）
    let sw_burst_len = (super::decoder::MAX_CONSECUTIVE_INVALID_DATA as usize + 1)
        * (software_decoder_thread_count() + 1);
    for i in 0..sw_burst_len {
        stream.push_packet_for_test(make_corrupt_packet(true, 20_000 + (i as i64) * 10));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.failure().is_none() && Instant::now() < deadline {
        let _ = shared.take_due_frame(1000.0);
        thread::yield_now();
    }
    let failure = shared
        .failure()
        .expect("SW フォールバック後の再失敗は終端エラーになること");
    assert_eq!(failure.stage, crate::model::StreamErrorStage::Decode);
    assert!(
        failure.message.contains("backend: software"),
        "SW 切替済みであることを示す backend: software が記録されること: {}",
        failure.message
    );

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[test]
fn i482_vid_04_seek_resets_awaiting_keyframe_and_invalid_data_counter() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid04");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();
    let decoder = open_single_thread_test_decoder(&parameters);
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(decoder),
        hardware_copy: false,
        hwdec_mode: crate::model::HwDecodeMode::No,
        #[cfg(windows)]
        zero_copy: None,
        #[cfg(windows)]
        device_provider: None,
        #[cfg(windows)]
        zero_copy_device_lock: Arc::new(Mutex::new(None)),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };
    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    // 1. まず generation=0 で 7 回の連続 InvalidData (上限 8 の直前) を確実に処理させる。
    //    7 回目の後ろに非キーフレームのセンチネルを積み、キューが空になるまで待つことで
    //    7 回目の send_packet 完了（consecutive_invalid_data == 7, awaiting_keyframe == true）を
    //    generation 切替前に決定論的に同期する。
    for i in 1..=7 {
        stream.push_packet_for_test(make_corrupt_packet(true, i * 10));
    }
    stream.push_packet_for_test(make_corrupt_packet(false, 999));
    let deadline = Instant::now() + Duration::from_secs(5);
    while stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
        assert!(
            shared.failure().is_none(),
            "7 回の連続 InvalidData ではまだ失敗してはならない: {:?}",
            shared.failure()
        );
        thread::yield_now();
    }
    assert_eq!(
        stream.queued_events_len_for_test(),
        0,
        "Seek 前に 7 回分の破損パケットが処理済みであること"
    );

    // 2. Seek で consecutive_invalid_data=0 にリセットされることを、正常フレーム出力を挟まずに
    //    直後 7 回の破損パケット（未リセットなら 7+7=14 > 8 で即終端）で検証する。
    shared.set_decode_generation(1);
    stream.push_control_for_test(crate::demux::DemuxEvent::Seek {
        target_seconds: 0.0,
        generation: 1,
        cache_leading_frames: false,
    });
    for i in 1..=7 {
        stream.push_packet_for_test(make_corrupt_packet(true, 1000 + i * 10));
    }
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 2000));
    let mut saw_post_seek_frame = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_post_seek_frame && Instant::now() < deadline {
        if let Some(frame) = shared.take_due_frame(1000.0) {
            if frame.pts_seconds >= 2.0 {
                saw_post_seek_frame = true;
            }
        }
        assert!(
            shared.failure().is_none(),
            "Seek で consecutive_invalid_data が 0 リセットされるため 7+7 回で失敗してはならない: {:?}",
            shared.failure()
        );
        thread::yield_now();
    }
    assert!(
        saw_post_seek_frame,
        "Seek 後の 7 回破損に耐えて正常キーフレームが出力されること"
    );

    // 3. Reconnect で awaiting_keyframe=true にしたあと、Seek で awaiting_keyframe=false へ
    //    リセットされ KEY フラグなしの IDR パケットが即復号されることを検証する。
    stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
        discard_before_seconds: None,
    });
    stream.push_packet_for_test(make_corrupt_packet(false, 2500));
    let deadline = Instant::now() + Duration::from_secs(5);
    while stream.queued_events_len_for_test() > 0 && Instant::now() < deadline {
        thread::yield_now();
    }
    shared.set_decode_generation(2);
    stream.push_control_for_test(crate::demux::DemuxEvent::Seek {
        target_seconds: 0.0,
        generation: 2,
        cache_leading_frames: false,
    });
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, false, 3000));
    stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

    let mut saw_non_key_post_seek = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(frame) = shared.take_due_frame(1000.0) {
            if (frame.pts_seconds - 3.0).abs() < 0.05 {
                saw_non_key_post_seek = true;
            }
        }
        assert!(
            shared.failure().is_none(),
            "Seek 後の非 KEY フラグ IDR 復号で失敗してはならない: {:?}",
            shared.failure()
        );
        if shared.is_eof() && saw_non_key_post_seek {
            break;
        }
        thread::yield_now();
    }

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
    assert!(
        saw_non_key_post_seek,
        "Seek により awaiting_keyframe=false へ戻り KEY フラグなしパケットが即復号されること"
    );
    assert!(shared.is_eof());
}

#[test]
fn i482_vid_05_eof_drain_invalid_data_latches_without_transient_recovery() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid05");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();
    // 複数スレッド（FF_THREAD_FRAME）デコーダでは、破損パケットが send_packet 時に
    // 遅延キューへ入り、直後の DemuxEvent::Eof (decoder_eof=true) の send_eof / drain で
    // InvalidData が表面化する。このとき !decoder_eof ガードにより局所スキップへ入らず
    // 即座に終端ラッチへ遷移することを検証する。
    let mut ctx = ffmpeg::codec::context::Context::from_parameters(parameters.clone())
        .expect("codec context from params");
    // SAFETY: `ctx` はローカル独占所有の未オープン `AVCodecContext` であり、`thread_count` のみ設定する。
    unsafe {
        (*ctx.as_mut_ptr()).thread_count = 4;
    }
    let decoder = ctx.decoder().video().expect("multi-thread video decoder");
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(decoder),
        hardware_copy: false,
        hwdec_mode: crate::model::HwDecodeMode::No,
        #[cfg(windows)]
        zero_copy: None,
        #[cfg(windows)]
        device_provider: None,
        #[cfg(windows)]
        zero_copy_device_lock: Arc::new(Mutex::new(None)),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };
    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    // 正常フレーム出力を開始させたあと、単発の破損パケット直後に Eof を送る
    for i in 0..8 {
        stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, i * 100));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut started = false;
    while !started && Instant::now() < deadline {
        if shared.take_due_frame(1000.0).is_some() {
            started = true;
        }
        thread::yield_now();
    }
    assert!(started, "事前に正常フレームが出力されること");

    // 1 パケットだけ破損させて直後に Eof を投入
    // （単発なので !decoder_eof なら上限 8 未満でスキップされるはずだが、EOF ドレイン中なら終端確定）
    stream.push_packet_for_test(make_corrupt_packet(true, 5000));
    stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.failure().is_none() && !shared.is_eof() && Instant::now() < deadline {
        let _ = shared.take_due_frame(1000.0);
        thread::yield_now();
    }
    let failure = shared
        .failure()
        .expect("decoder_eof 中の InvalidData は局所スキップせず終端エラーになること");
    assert_eq!(failure.stage, crate::model::StreamErrorStage::Decode);
    assert!(
        !shared.is_eof(),
        "EOF ドレイン失敗時は正常 EOF として確定してはならない"
    );

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[test]
fn i482_vid_06_reconnect_preroll_resets_invalid_data_counter() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("vid06");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(open_single_thread_test_decoder(&parameters)),
        hardware_copy: false,
        hwdec_mode: crate::model::HwDecodeMode::No,
        #[cfg(windows)]
        zero_copy: None,
        #[cfg(windows)]
        device_provider: None,
        #[cfg(windows)]
        zero_copy_device_lock: Arc::new(Mutex::new(None)),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };
    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    // 1. まず破損パケット 7 回 (< 8) で consecutive_invalid_data = 7 にする
    for i in 0..7 {
        stream.push_packet_for_test(make_corrupt_packet(true, 100 + i * 10));
    }
    // 2. VOD 再接続相当の Reconnect (discard_before_seconds = Some(100.0)) と
    //    プリロール区間（pts < 100.0s、表示キューへは積まれない）の正常キーフレームを送る。
    //    drain_video_frames でプリロール復号成功時に produced_frame = true となり
    //    consecutive_invalid_data が 0 リセットされることを検証する。
    stream.push_control_for_test(crate::demux::DemuxEvent::Reconnect {
        discard_before_seconds: Some(100.0),
    });
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 10_000));
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 20_000));

    // 3. さらに破損パケット 7 回（プリロールでリセットされていなければ 7+7=14 > 8 で失敗する）
    for i in 0..7 {
        stream.push_packet_for_test(make_corrupt_packet(true, 30_000 + i * 10));
    }
    // 4. discard_before_seconds を超えた正常キーフレームが出力でき、エラーなしであること
    let target_pts = (105.0 / f64::from(time_base)) as i64;
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, target_pts));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut recovered = false;
    while !recovered && Instant::now() < deadline {
        assert!(
            shared.failure().is_none(),
            "プリロール復号成功でカウンタがリセットされていれば 7+7 回でも終端失敗してはならない: {:?}",
            shared.failure()
        );
        if shared.take_due_frame(200.0).is_some() {
            recovered = true;
        }
        thread::yield_now();
    }
    assert!(
        recovered,
        "プリロール復号リセット後の正常キーフレームが出力されること"
    );

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[test]
fn p9c_color_001_yuvj420p_bypass_forces_full_range_and_reuses_scaler_converted_buffer() {
    use ffmpeg::util::color::Range;

    // (1) Pixel::YUVJ420P かつ Range::Unspecified の場合でも、base が Limited であっても
    // color_metadata_from_frame が VideoColorRange::Full へ強制すること（黒潰れ・白飛び防止）。
    let base_limited = VideoColorMetadata {
        color_space: YuvColorSpace::Bt709,
        range: VideoColorRange::Limited,
        transfer: HdrTransfer::Sdr,
        ..VideoColorMetadata::default()
    };
    let mut yuvj_unspec = Video::new(Pixel::YUVJ420P, 16, 16);
    yuvj_unspec.set_color_range(Range::Unspecified);
    let meta_unspec = color_metadata_from_frame(&yuvj_unspec, base_limited);
    assert_eq!(
        meta_unspec.range,
        VideoColorRange::Full,
        "YUVJ420P + Unspecified は Full レンジへ強制されること"
    );

    // (2) Pixel::YUVJ420P かつ Range::JPEG でも Full レンジとなること。
    let mut yuvj_jpeg = Video::new(Pixel::YUVJ420P, 16, 16);
    yuvj_jpeg.set_color_range(Range::JPEG);
    let meta_jpeg = color_metadata_from_frame(&yuvj_jpeg, base_limited);
    assert_eq!(meta_jpeg.range, VideoColorRange::Full);

    // (3) Pixel::YUVJ420P は swscale をバイパスし、scaler_state を生成せずに
    // 0 / 255 のフルレンジ輝度値を丸めずそのままコピーすること。
    let y_stride = yuvj_unspec.stride(0);
    for row in 0..16 {
        let line = &mut yuvj_unspec.data_mut(0)[row * y_stride..row * y_stride + 16];
        line.fill(if row < 8 { 0 } else { 255 });
    }
    yuvj_unspec.data_mut(1).fill(128);
    yuvj_unspec.data_mut(2).fill(128);

    let mut scaler_state = None;
    let yuv = convert_frame_to_yuv420(&yuvj_unspec, &mut scaler_state, (1, 1), None)
        .expect("YUVJ420P を変換できること");
    assert!(
        scaler_state.is_none(),
        "YUVJ420P は swscale を起動せずバイパスすること"
    );
    assert_eq!(yuv.y[0], 0, "黒レベル 0 が Limited クランプされないこと");
    assert_eq!(
        yuv.y[8 * 16],
        255,
        "白レベル 255 が Limited クランプされないこと"
    );

    // (4) 非 4:2:0 (YUV422P) では scaler_state 内の converted バッファが複数フレームで再利用されること。
    let mut yuv422_a = Video::new(Pixel::YUV422P, 16, 16);
    yuv422_a.data_mut(0).fill(64);
    yuv422_a.data_mut(1).fill(128);
    yuv422_a.data_mut(2).fill(128);
    let out_a = convert_frame_to_yuv420(&yuv422_a, &mut scaler_state, (2, 1), None)
        .expect("1 回目の YUV422P 変換に成功すること");
    assert!(scaler_state.is_some());
    assert_eq!((out_a.sar_num, out_a.sar_den), (2, 1));
    assert_eq!(out_a.y[0], 64);

    let mut yuv422_b = Video::new(Pixel::YUV422P, 16, 16);
    yuv422_b.data_mut(0).fill(200);
    yuv422_b.data_mut(1).fill(128);
    yuv422_b.data_mut(2).fill(128);
    let out_b = convert_frame_to_yuv420(&yuv422_b, &mut scaler_state, (2, 1), None)
        .expect("2 回目の YUV422P 変換（converted 再利用）に成功すること");
    assert_eq!((out_b.sar_num, out_b.sar_den), (2, 1));
    assert_eq!(out_b.y[0], 200);
}

#[cfg(windows)]
#[test]
fn devlost_06_decoder_invalidated_device_falls_back_to_software_and_decodes_next_keyframe() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("devlost06");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();

    let old_renderer =
        crate::render::GpuYuvRenderer::new_headless_warp().expect("old warp renderer");
    let old_ctx = old_renderer.shared_device_context();
    let old_gen = old_ctx.device_generation();
    let old_lock = Arc::clone(old_ctx.device_lock());

    let seen_old_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let provider: crate::render::D3d11DeviceProvider = Arc::new({
        let seen = Arc::clone(&seen_old_gen);
        move |requested_old_gen, _cancel| {
            seen.store(requested_old_gen, Ordering::SeqCst);
            // 新デバイス取得不可（上限到達または復旧失敗）を模擬し SW フォールバックを検証する。
            None
        }
    });
    let device_lock_slot = Arc::new(Mutex::new(Some(old_lock)));
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(open_single_thread_test_decoder(&parameters)),
        hardware_copy: true,
        hwdec_mode: crate::model::HwDecodeMode::D3d11va,
        zero_copy: Some(super::hwdec::ZeroCopyState::D3d11(
            super::hwdec::D3d11ZeroCopyState::new(old_ctx),
        )),
        device_provider: Some(provider),
        zero_copy_device_lock: Arc::clone(&device_lock_slot),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };

    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    // デバイスロストを模擬して失効マークを立てた後、非キーフレーム→キーフレーム→EOF を投入する。
    old_renderer.invalidate_device();
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, false, 100));
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 200));
    stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut decoded_frame = None;
    while Instant::now() < deadline {
        assert!(
            shared.failure().is_none(),
            "SW フォールバック成功時はエラーにならないこと: {:?}",
            shared.failure()
        );
        if decoded_frame.is_none() {
            decoded_frame = shared.take_due_frame(10.0);
        }
        if decoded_frame.is_some() && shared.is_eof() {
            break;
        }
        thread::yield_now();
    }
    let frame = decoded_frame.expect("SW フォールバック後のキーフレームを復号できること");
    assert!(
        !frame.frame.is_gpu_zero_copy(),
        "SW フォールバック後は CPU フレームとして出力されること"
    );
    assert!(shared.is_eof(), "EOF まで正常完走すること");
    assert_eq!(
        seen_old_gen.load(Ordering::SeqCst),
        old_gen,
        "provider へ旧世代番号が渡されること"
    );
    assert!(
        device_lock_slot.lock().expect("device lock slot").is_none(),
        "SW フォールバック後は共有 zero_copy_device_lock が None へ更新されること"
    );

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[cfg(windows)]
#[test]
fn devlost_07_decoder_invalidated_device_reinitializes_with_newer_device_provider() {
    let (parameters, time_base, packets) = generate_vp9_keyframe_packets("devlost07");
    let keyframe = packets
        .iter()
        .find(|p| p.is_key())
        .expect("keyframe")
        .clone();

    let old_renderer =
        crate::render::GpuYuvRenderer::new_headless_warp().expect("old warp renderer");
    let old_ctx = old_renderer.shared_device_context();
    let old_gen = old_ctx.device_generation();

    let new_renderer =
        crate::render::GpuYuvRenderer::new_headless().expect("new headless renderer");
    let new_ctx = new_renderer.shared_device_context();
    let new_gen = new_ctx.device_generation();
    let new_supports_zc = new_ctx.supports_zero_copy();
    let new_lock_ptr = Arc::as_ptr(new_ctx.device_lock()) as usize;
    assert!(new_gen > old_gen);

    let provider_called = Arc::new(AtomicBool::new(false));
    let provider: crate::render::D3d11DeviceProvider = Arc::new({
        let called = Arc::clone(&provider_called);
        let ctx = new_ctx.clone();
        move |requested_old_gen, _cancel| {
            assert_eq!(requested_old_gen, old_gen);
            called.store(true, Ordering::SeqCst);
            Some(ctx.clone())
        }
    });
    let device_lock_slot = Arc::new(Mutex::new(Some(Arc::clone(old_ctx.device_lock()))));
    let prepared = super::decoder::PreparedVideoDecoder {
        decoder: Some(open_single_thread_test_decoder(&parameters)),
        hardware_copy: true,
        hwdec_mode: crate::model::HwDecodeMode::D3d11va,
        zero_copy: Some(super::hwdec::ZeroCopyState::D3d11(
            super::hwdec::D3d11ZeroCopyState::new(old_ctx),
        )),
        device_provider: Some(provider),
        zero_copy_device_lock: Arc::clone(&device_lock_slot),
        parameters,
        time_base,
        pts_origin_seconds: 0.0,
        live_pts_anchor: None,
    };

    let stream = crate::demux::DemuxPacketStream::new_for_test(4 * 1024 * 1024);
    let shared = make_test_video_shared();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let stream = Arc::clone(&stream);
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        move || super::decoder::run_video_decoder(prepared, 0.0, stream, shared, cancel, 0)
    });

    old_renderer.invalidate_device();
    stream.push_packet_for_test(clone_packet_with_key_and_pts(&keyframe, true, 100));
    stream.push_control_for_test(crate::demux::DemuxEvent::Eof);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut decoded_frame = None;
    while Instant::now() < deadline {
        assert!(
            shared.failure().is_none(),
            "新世代デバイス復旧後にエラーにならないこと: {:?}",
            shared.failure()
        );
        if decoded_frame.is_none() {
            decoded_frame = shared.take_due_frame(10.0);
        }
        if decoded_frame.is_some() && shared.is_eof() {
            break;
        }
        thread::yield_now();
    }
    let frame = decoded_frame.expect("再初期化後のキーフレームを復号できること");
    assert!(provider_called.load(Ordering::SeqCst));
    assert!(shared.is_eof());
    if new_supports_zc && frame.frame.is_gpu_zero_copy() {
        assert!(
            new_renderer.is_frame_compatible(&frame.frame),
            "D3D11VA 再初期化で生成されたフレームは新世代レンダラと互換であること"
        );
        assert!(
            !old_renderer.is_frame_compatible(&frame.frame),
            "新世代フレームは旧世代レンダラと非互換であること"
        );
        let current_lock_ptr = device_lock_slot
            .lock()
            .expect("device lock slot")
            .as_ref()
            .map(|lock| Arc::as_ptr(lock) as usize);
        assert_eq!(
            current_lock_ptr,
            Some(new_lock_ptr),
            "共有 zero_copy_device_lock が新デバイスのロックへ追従すること"
        );
    }

    cancel.store(true, Ordering::Release);
    stream.close();
    worker.join().expect("video worker join");
}

#[test]
fn devlost_10_evict_gpu_frames_on_device_lost_preserves_eof_and_error() {
    let shared = make_test_video_shared();
    shared.push_frame_for_generation(test_timed_frame(0.5), 0);
    shared.push_frame_for_generation(test_timed_frame(1.0), 0);
    // CPU フレームの step_frame は保持され、キュー内フレームは解放される。
    shared.present_step_frame(test_timed_frame(0.25));
    shared.set_eof_for_generation(0);
    shared.set_decode_error_for_generation("primary decode error".to_string(), 0);

    assert!(shared.is_eof());
    assert!(shared.failure().is_some());
    assert!(shared.front_pts_seconds().is_some());

    shared.evict_gpu_frames_on_device_lost();

    assert!(
        shared.front_pts_seconds().is_none(),
        "待機キュー内のフレームが破棄されること"
    );
    assert!(
        shared.is_eof(),
        "デバイスロスト破棄で eof_reached が巻き戻されないこと"
    );
    assert_eq!(
        shared.failure().map(|f| f.message),
        Some("primary decode error".to_string()),
        "デバイスロスト破棄で一次デコードエラーが消去されないこと"
    );
    assert!(
        shared.has_step_frame(),
        "CPU step_frame は誤破棄されず保持されること"
    );

    // GPU ゼロコピーフレームが step_frame に乗っている場合は確実に解放されること。
    #[cfg(windows)]
    {
        let renderer = crate::render::GpuYuvRenderer::new_headless_warp().expect("warp renderer");
        let ctx = renderer.shared_device_context();
        let mut ring = crate::render::D3d11ZeroCopyRing::new(ctx.clone());
        let desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
            MipLevels: 1,
            ArraySize: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
            BindFlags: windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: `ctx.device()` は有効な D3D11 デバイス COM 参照、`desc` は有効な NV12 記述子であり、
        // 生成された COM テクスチャ所有権は `Option<ID3D11Texture2D>` へ受け取り Drop で解放される。
        unsafe { ctx.device().CreateTexture2D(&desc, None, Some(&mut tex)) }
            .expect("create nv12 tex");
        let tex = tex.expect("nv12 tex");
        let cancel = AtomicBool::new(false);
        let gpu = ring
            .copy_from_array_slice(&tex, 0, 16, 16, false, &cancel)
            .expect("ring copy")
            .expect("gpu frame");
        let gpu_timed =
            TimedYuv420Frame::new(1.5, Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, gpu));
        shared.present_step_frame(gpu_timed);
        assert!(shared.has_step_frame());
        shared.evict_gpu_frames_on_device_lost();
        assert!(
            !shared.has_step_frame(),
            "GPU step_frame はデバイスロスト時に確実に破棄されること"
        );
        assert!(shared.is_eof());
        assert!(shared.failure().is_some());
    }
}

#[test]
fn i601_should_reset_reused_transfer_buffer_matrix() {
    let shape_a = HwFrameShape {
        width: 128,
        height: 72,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
    };
    let shape_b = HwFrameShape {
        width: 128,
        height: 72,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32,
    };
    assert!(!should_reset_reused_transfer_buffer(
        false, false, false, None, None
    ));
    assert!(!should_reset_reused_transfer_buffer(
        true,
        true,
        true,
        Some(shape_a),
        Some(shape_a)
    ));
    assert!(should_reset_reused_transfer_buffer(
        true,
        false,
        true,
        Some(shape_a),
        Some(shape_a)
    ));
    assert!(should_reset_reused_transfer_buffer(
        true,
        true,
        false,
        Some(shape_a),
        Some(shape_a)
    ));
    assert!(should_reset_reused_transfer_buffer(
        true,
        true,
        true,
        Some(shape_a),
        Some(shape_b)
    ));
    assert!(should_reset_reused_transfer_buffer(
        true,
        true,
        true,
        Some(shape_a),
        None
    ));
}

#[test]
fn i601_copy_plane_pooled_rejects_negative_linesize_and_bounds_errors() {
    let mut frame = Video::new(Pixel::YUV420P, 4, 2);
    // stride < row_len（行バイト幅 8 > 実 stride または 4 バイト要求で 2 バイト不足）
    assert!(copy_plane_pooled(&frame, 0, 1024, 2, 8, 1, None).is_err());
    // 確保データ不足（height が実プレーン高さを超過）
    assert!(copy_plane_pooled(&frame, 0, 4, 8, 8, 1, None).is_err());
    // 無効プレーン番号
    assert!(copy_plane_pooled(&frame, 99, 4, 2, 8, 1, None).is_err());

    // SAFETY: 一時的に `linesize[0]` を負値へ書き換えて境界拒否を検証し、Drop 前に元値へ戻す。
    unsafe {
        let ptr = frame.as_mut_ptr();
        let saved = (*ptr).linesize[0];
        (*ptr).linesize[0] = -saved.abs().max(1);
        let err = copy_plane_pooled(&frame, 0, 4, 2, 8, 1, None);
        (*ptr).linesize[0] = saved;
        assert!(err.is_err(), "負の linesize はパニックせず Err を返すこと");
    }
    // 先行プレーン linesize[0] == 0 のまま plane=1 を要求しても ffmpeg-next Video::data 内でパニックしないこと。
    // SAFETY: 一時的に `linesize[0]` を 0 にし、Drop 前に元値へ戻す。
    unsafe {
        let ptr = frame.as_mut_ptr();
        let saved = (*ptr).linesize[0];
        (*ptr).linesize[0] = 0;
        let err = copy_plane_pooled(&frame, 1, 2, 1, 8, 1, None);
        (*ptr).linesize[0] = saved;
        assert!(
            err.is_err(),
            "linesize[0]==0 時の plane=1 はパニックせず Err を返すこと"
        );
    }
}

#[test]
fn i601_convert_frame_handles_nv12_p010le_and_p012_p016_paths() {
    let mut scaler_state = None;

    // NV12 直接バイパス経路
    let mut nv12 = Video::new(Pixel::NV12, 4, 4);
    let y_stride = nv12.stride(0);
    for row in 0..4 {
        nv12.data_mut(0)[row * y_stride..row * y_stride + 4].fill(160);
    }
    let uv_stride = nv12.stride(1);
    for row in 0..2 {
        nv12.data_mut(1)[row * uv_stride..row * uv_stride + 4]
            .copy_from_slice(&[100, 200, 100, 200]);
    }
    let out_nv12 = convert_frame_to_yuv420(&nv12, &mut scaler_state, (1, 1), None).unwrap();
    assert_eq!(out_nv12.bit_depth, 8);
    assert_eq!(
        out_nv12.plane_layout,
        crate::model::Yuv420PlaneLayout::SemiPlanar2
    );
    assert_eq!(out_nv12.y.as_slice(), &[160; 16]);
    assert_eq!(
        out_nv12.uv.as_slice(),
        &[100, 200, 100, 200, 100, 200, 100, 200]
    );

    // P010LE 直接バイパス経路
    let mut p010 = Video::new(Pixel::P010LE, 4, 4);
    let y10_sample = (512_u16 << 6).to_le_bytes();
    let y10_stride = p010.stride(0);
    for row in 0..4 {
        for x in 0..4 {
            p010.data_mut(0)[row * y10_stride + x * 2..row * y10_stride + x * 2 + 2]
                .copy_from_slice(&y10_sample);
        }
    }
    let uv10_stride = p010.stride(1);
    let uv10_sample = (400_u16 << 6).to_le_bytes();
    for row in 0..2 {
        for x in 0..4 {
            p010.data_mut(1)[row * uv10_stride + x * 2..row * uv10_stride + x * 2 + 2]
                .copy_from_slice(&uv10_sample);
        }
    }
    let out_p010 = convert_frame_to_yuv420(&p010, &mut scaler_state, (1, 1), None).unwrap();
    assert_eq!(out_p010.bit_depth, 10);
    assert_eq!(
        out_p010.plane_layout,
        crate::model::Yuv420PlaneLayout::SemiPlanar2
    );
    assert!(out_p010.high_bit_upper_aligned);
    assert_eq!(out_p010.y.as_slice(), y10_sample.repeat(16).as_slice());
    assert_eq!(out_p010.uv.as_slice(), uv10_sample.repeat(8).as_slice());

    // P012LE / P016LE は非バイパス swscale 経路へ入り 8bit YUV420P へ変換される
    for pix in [Pixel::P012LE, Pixel::P016LE] {
        let mut hi = Video::new(pix, 4, 4);
        let ys = hi.stride(0);
        for row in 0..4 {
            hi.data_mut(0)[row * ys..row * ys + 8].fill(0x80);
        }
        let uvs = hi.stride(1);
        for row in 0..2 {
            hi.data_mut(1)[row * uvs..row * uvs + 8].fill(0x80);
        }
        let out = convert_frame_to_yuv420(&hi, &mut scaler_state, (1, 1), None)
            .unwrap_or_else(|e| panic!("{pix:?} の swscale 変換に失敗: {e}"));
        assert_eq!(out.width, 4);
        assert_eq!(out.height, 4);
        assert_eq!(out.bit_depth, 8);
        assert_eq!(out.plane_layout, crate::model::Yuv420PlaneLayout::Planar3);
    }
}

#[cfg(windows)]
#[test]
fn d3d12va_zero_copy_is_d3d12_video_frame_matches_only_raw_d3d12() {
    let mut frame = Video::new(Pixel::YUV420P, 4, 2);
    assert!(!super::hwdec::is_d3d12_video_frame(&frame));
    // SAFETY: テスト用 `AVFrame` のスカラー `format` のみ一時的に差し替えて戻す。
    unsafe {
        let ptr = frame.as_mut_ptr();
        let original = (*ptr).format;
        (*ptr).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32;
        assert!(super::hwdec::is_d3d12_video_frame(&frame));
        (*ptr).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32;
        assert!(!super::hwdec::is_d3d12_video_frame(&frame));
        (*ptr).format = original;
    }
}

#[test]
fn d3d12va_zero_copy_frame_cache_exclusion_and_device_lost_eviction() {
    #[derive(Debug)]
    struct DummyD3d12Handle;
    impl crate::model::GpuVideoFrameHandle for DummyD3d12Handle {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn is_10bit(&self) -> bool {
            false
        }
    }

    let gpu_frame = Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, Arc::new(DummyD3d12Handle));
    assert!(gpu_frame.is_gpu_zero_copy());
    let timed_gpu = TimedYuv420Frame::new(1.0, gpu_frame);
    let cpu_frame = TimedYuv420Frame::new(
        2.0,
        Yuv420Frame::new_planar(
            16,
            16,
            8,
            1,
            1,
            false,
            vec![16; 256],
            vec![128; 64],
            vec![128; 64],
        ),
    );

    // FrameCache は GPU ゼロコピーフレーム（D3D12VA 共有スロット含む）を格納しないこと。
    let mut cache = crate::model::FrameCache::new(1024 * 1024);
    cache.push(timed_gpu.clone());
    assert!(cache.is_empty());
    cache.push(cpu_frame.clone());
    assert_eq!(cache.len(), 1);

    // evict_gpu_frames_on_device_lost() は queue / step_frame / last_presented から
    // GPU フレームのみを退去させ、CPU フレーム・eof_reached・error を保持すること。
    let params = crate::model::VideoParams {
        width: 16,
        height: 16,
        fps: 60.0,
        sar_num: 1,
        sar_den: 1,
    };
    let shared = VideoPlaybackShared::with_frame_capacities(
        params,
        VideoColorMetadata::default(),
        1024 * 1024,
        4,
    );
    let gen = shared.decode_generation();
    // まず last_presented に GPU フレームを確定させる。
    shared.push_frame_for_generation(timed_gpu.clone(), gen);
    let presented = shared.take_due_frame(1.0);
    assert!(presented.is_some());
    assert_eq!(shared.presented_pts_seconds(), Some(1.0));
    // さらに queue と step_frame にも GPU フレームを入れ、queue に CPU フレームも混在させる。
    shared.push_frame_for_generation(timed_gpu.clone(), gen);
    shared.push_frame_for_generation(cpu_frame.clone(), gen);
    shared.present_step_frame(timed_gpu);
    assert!(shared.has_step_frame());
    shared.set_eof_for_generation(gen);
    shared.set_decode_error_for_generation("synthetic decode error".to_string(), gen);

    shared.evict_gpu_frames_on_device_lost();

    assert_eq!(
        shared.queue_len(),
        0,
        "evict_gpu_frames_on_device_lost は queue 全体をクリアすること"
    );
    assert!(
        !shared.has_step_frame(),
        "step_frame の GPU フレームが退去されること"
    );
    assert_eq!(
        shared.presented_pts_seconds(),
        None,
        "last_presented の GPU フレームが退去されること"
    );
    assert!(shared.is_eof());
    assert_eq!(shared.error().as_deref(), Some("synthetic decode error"));

    // 非 GPU (CPU) の step_frame / last_presented は保持されること。
    shared.push_frame_for_generation(cpu_frame.clone(), gen);
    let cpu_presented = shared.take_due_frame(2.0);
    assert!(cpu_presented.is_some());
    shared.present_step_frame(cpu_frame);
    shared.evict_gpu_frames_on_device_lost();
    assert!(shared.has_step_frame());
    assert_eq!(shared.presented_pts_seconds(), Some(2.0));
}

#[cfg(windows)]
#[test]
fn d3d12va_zero_copy_retire_on_flush_and_drop_marks_aborted() {
    use std::time::{Duration, Instant};

    let renderer = crate::render::GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!(
            "skip d3d12va_zero_copy_retire_on_flush_and_drop_marks_aborted: hardware zero-copy unavailable"
        );
        return;
    }
    let Ok(d3d12_ctx) = crate::render::D3d12CrossApiContext::create_for_d3d11(
        shared_ctx.adapter_luid(),
        shared_ctx.device(),
    ) else {
        eprintln!(
            "skip d3d12va_zero_copy_retire_on_flush_and_drop_marks_aborted: D3D12 cross-API init unavailable"
        );
        return;
    };

    let mut state = super::hwdec::D3d12ZeroCopyState::new(shared_ctx.clone(), d3d12_ctx);
    let aborted = state.aborted_flag_for_test();
    assert!(!aborted.load(Ordering::Acquire));

    // 完了済み (copy_fence_value=0) と未完了 (copy_fence_value=u64::MAX-1) を投入。
    state.push_in_flight_for_test(0, ffmpeg::frame::Video::empty());
    state.push_in_flight_for_test(u64::MAX - 1, ffmpeg::frame::Video::empty());
    assert_eq!(state.in_flight_len_for_test(), 2);

    // flush 時の回収はブロックせず完了済みのみポップし、未完了は保持すること。
    let started_flush = Instant::now();
    state.retire_sources_on_flush();
    assert!(
        started_flush.elapsed() < Duration::from_millis(500),
        "retire_sources_on_flush がブロックしないこと: {:?}",
        started_flush.elapsed()
    );
    assert_eq!(state.in_flight_len_for_test(), 1);
    assert!(
        !aborted.load(Ordering::Acquire),
        "通常時の flush 回収では aborted を立てないこと"
    );

    // invalidated 状態で未完了ソースが残ったまま Drop すると、待機スキップしつつ aborted=true を記録すること。
    shared_ctx.mark_invalidated();
    let started_drop = Instant::now();
    drop(state);
    assert!(
        started_drop.elapsed() < Duration::from_millis(500),
        "invalidated 時の Drop が未シグナルフェンスを待機しないこと: {:?}",
        started_drop.elapsed()
    );
    assert!(
        aborted.load(Ordering::Acquire),
        "未完了ソースが残る Drop の待機スキップ時に aborted=true を記録すること"
    );

    let (empty_fence, empty_val) =
        super::hwdec::extract_d3d12_sync_fence(&ffmpeg::frame::Video::empty());
    assert!(
        empty_fence.is_none() && empty_val.is_none(),
        "非 D3D12 / 空フレームでは sync_fence を参照しないこと"
    );
}

#[cfg(windows)]
#[test]
fn d3d12_readback_hw_transfer_01_format_classification_and_fallback() {
    use crate::render::D3d12ReadbackFormat;

    assert_eq!(
        d3d12_readback_format_from_sw_format(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32),
        Some(D3d12ReadbackFormat::Nv12)
    );
    assert_eq!(
        d3d12_readback_format_from_sw_format(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32),
        Some(D3d12ReadbackFormat::P010)
    );
    assert_eq!(
        d3d12_readback_format_from_sw_format(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32),
        None
    );
    assert_eq!(
        d3d12_readback_format_from_sw_format(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010BE as i32),
        None
    );
    assert_eq!(d3d12_readback_format_from_sw_format(-1), None);

    let mut dst = HwTransferScratch::empty();
    let nv12_shape = HwFrameShape {
        width: 1920,
        height: 1088,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
    };

    // 1. 非 D3D12 フォーマットは FallbackToFfmpeg。
    let sw_src = Video::new(Pixel::NV12, 16, 16);
    // SAFETY: `sw_src` は有効な `Video`。
    let outcome = unsafe { try_transfer_d3d12_direct(&mut dst, sw_src.as_ptr(), Some(nv12_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::FallbackToFfmpeg));

    // 2. sw_format 非対応（YUV420P 等）の D3D12 フレームのみ FallbackToFfmpeg。
    let mut d3d12_src = Video::empty();
    // SAFETY: 有効な `AVFrame*` へ最小フィールドを設定し、data[0] は null のまま扱う。
    unsafe {
        let ptr = d3d12_src.as_mut_ptr();
        (*ptr).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32;
        (*ptr).width = 1920;
        (*ptr).height = 1080;
    }
    let unsupported_shape = HwFrameShape {
        width: 1920,
        height: 1088,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32,
    };
    // SAFETY: `d3d12_src` は有効な `Video`（非対応 `sw_format` のため即 FallbackToFfmpeg）。
    let outcome =
        unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), Some(unsupported_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::FallbackToFfmpeg));

    // 3. AV_PIX_FMT_D3D12 で hw_frames_ctx 形状が None の場合は Fatal（transfer_hardware_frame_reused 経由も Err）。
    // SAFETY: `d3d12_src` は有効な `Video`（形状 None のため data[0] は参照されない）。
    let outcome = unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), None) };
    assert!(matches!(outcome, D3d12DirectOutcome::Fatal(_)));
    dst.set_allocated_hw_shape_for_test(Some(nv12_shape));
    assert!(
        transfer_hardware_frame_reused(&d3d12_src, &mut dst).is_err(),
        "形状欠落の D3D12 フレームは FFmpeg へ落とさず Err で返ること"
    );
    assert_eq!(dst.allocated_hw_shape(), None);

    // 4. 表示寸法が 0 以下の AV_PIX_FMT_D3D12 フレームも Fatal。
    // SAFETY: `d3d12_src` は有効な `Video`。
    unsafe {
        (*d3d12_src.as_mut_ptr()).width = 0;
    }
    // SAFETY: 寸法 0 で data[0] 参照前に Fatal を返す。
    let outcome =
        unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), Some(nv12_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::Fatal(_)));
    // SAFETY: 元の寸法へ戻す。
    unsafe {
        (*d3d12_src.as_mut_ptr()).width = 1920;
    }

    // 5. AVD3D12VAFrame ポインタ null の場合は Fatal（transfer_hardware_frame_reused でもクラッシュせず Err）。
    // SAFETY: `d3d12_src` は有効な `Video` で `data[0]` は null。
    let outcome =
        unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), Some(nv12_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::Fatal(_)));
    assert!(
        transfer_hardware_frame_reused(&d3d12_src, &mut dst).is_err(),
        "data[0]==null の D3D12 フレームは FFmpeg の NULL 逆参照へ落とさず Err で返ること"
    );

    // 6. texture null / subresource_index 負値の AVD3D12VAFrame も Fatal。
    // SAFETY: `AVD3D12VAFrame` は C 構造体で全ビット 0 初期化が有効。
    let mut raw_frame: ffmpeg::ffi::AVD3D12VAFrame = unsafe { std::mem::zeroed() };
    raw_frame.subresource_index = 0;
    // SAFETY: `d3d12_src` 生存中かつ関数末尾で `data[0]` を null へ戻すため安全。
    unsafe {
        (*d3d12_src.as_mut_ptr()).data[0] =
            (&mut raw_frame as *mut ffmpeg::ffi::AVD3D12VAFrame).cast();
    }
    // SAFETY: `raw_frame.texture` は null のため参照されない。
    let outcome =
        unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), Some(nv12_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::Fatal(_)));
    assert!(transfer_hardware_frame_reused(&d3d12_src, &mut dst).is_err());

    // SAFETY: `AVD3D12VAFrame` は C 構造体で全ビット 0 初期化が有効。
    let mut neg_frame: ffmpeg::ffi::AVD3D12VAFrame = unsafe { std::mem::zeroed() };
    neg_frame.texture = 0x1000 as *mut _;
    neg_frame.subresource_index = -1;
    // SAFETY: `d3d12_src` 生存中かつ関数末尾で `data[0]` を null へ戻すため安全。
    unsafe {
        (*d3d12_src.as_mut_ptr()).data[0] =
            (&mut neg_frame as *mut ffmpeg::ffi::AVD3D12VAFrame).cast();
    }
    // SAFETY: `subresource_index < 0` で `texture` を逆参照する前に Fatal を返す。
    let outcome =
        unsafe { try_transfer_d3d12_direct(&mut dst, d3d12_src.as_ptr(), Some(nv12_shape)) };
    assert!(matches!(outcome, D3d12DirectOutcome::Fatal(_)));
    assert!(transfer_hardware_frame_reused(&d3d12_src, &mut dst).is_err());

    // SAFETY: Drop 時にスタックポインタが残らないようクリアする。
    unsafe {
        (*d3d12_src.as_mut_ptr()).data[0] = std::ptr::null_mut();
    }
}

#[cfg(windows)]
#[test]
fn d3d12_readback_hw_transfer_03_direct_display_buffer_released_before_fallback() {
    let mut dst = HwTransferScratch::empty();
    let coded_shape = HwFrameShape {
        width: 896,
        height: 512,
        sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
    };
    *dst.frame_mut() = Video::new(Pixel::NV12, 854, 480);
    dst.set_allocated_hw_shape_for_test(Some(coded_shape));
    dst.set_direct_display_allocated_for_test(true);

    // SAFETY: `dst` は独占所有する有効な `HwTransferScratch`。
    unsafe { release_direct_display_buffer_if_needed(&mut dst) };
    assert_eq!(dst.allocated_hw_shape(), None);
    assert!(!dst.direct_display_allocated());
    // SAFETY: `dst.frame()` は有効な `AVFrame`。
    assert!(unsafe { (*dst.frame().as_ptr()).buf[0].is_null() });
}

#[cfg(windows)]
#[test]
fn d3d12_readback_hw_transfer_02_e2e_reuse_and_fatal_format_mismatch() {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12CreateDevice, ID3D12Device, ID3D12Resource, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON,
        D3D12_TEXTURE_LAYOUT_UNKNOWN,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE,
    };

    // ハードウェアアダプタでテスト用 D3D12 NV12 テクスチャを作成（未取得環境ではスキップ）。
    // SAFETY: DXGI ファクトリの生成はスレッド安全で COM 所有権を返す。
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }) else {
        eprintln!("skip d3d12_readback_hw_transfer_02: DXGIFactory4 unavailable");
        return;
    };
    let mut hw_adapter: Option<IDXGIAdapter1> = None;
    for idx in 0.. {
        // SAFETY: インデックス範囲外でエラーが返るまで列挙する。
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        // SAFETY: 読み取り専用のアダプタ記述子取得。
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0 && desc.VendorId != 0x1414 {
            hw_adapter = Some(adapter);
            break;
        }
    }
    let Some(adapter) = hw_adapter else {
        eprintln!("skip d3d12_readback_hw_transfer_02: hardware adapter unavailable");
        return;
    };
    let mut device_opt: Option<ID3D12Device> = None;
    // SAFETY: 有効なハードウェアアダプタからテスト用 `ID3D12Device` を生成する。
    if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device_opt) }.is_err() {
        eprintln!("skip d3d12_readback_hw_transfer_02: D3D12CreateDevice failed");
        return;
    }
    let Some(device) = device_opt else {
        return;
    };
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let tex_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: 256,
        Height: 128,
        DepthOrArraySize: 2,
        MipLevels: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut tex_opt: Option<ID3D12Resource> = None;
    // SAFETY: 有効な `device` 上に 256x128 NV12 テクスチャ配列を作成し `Option` が所有する。
    unsafe {
        device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &tex_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut tex_opt,
            )
            .expect("create NV12 D3D12 texture");
    }
    let tex = tex_opt.expect("NV12 texture");

    let make_src = |sw_format: ffmpeg::ffi::AVPixelFormat,
                    raw_frame: &mut ffmpeg::ffi::AVD3D12VAFrame|
     -> Video {
        let mut src = Video::empty();
        // SAFETY: `av_buffer_allocz` は `src.hw_frames_ctx` が所有して `Drop` 時に解放する。
        unsafe {
            let buf_ref = ffmpeg::ffi::av_buffer_allocz(std::mem::size_of::<
                ffmpeg::ffi::AVHWFramesContext,
            >());
            assert!(!buf_ref.is_null());
            let frames_ctx = (*buf_ref).data as *mut ffmpeg::ffi::AVHWFramesContext;
            (*frames_ctx).width = 256;
            (*frames_ctx).height = 128;
            (*frames_ctx).sw_format = sw_format;
            let ptr = src.as_mut_ptr();
            (*ptr).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32;
            (*ptr).width = 256;
            (*ptr).height = 120;
            (*ptr).hw_frames_ctx = buf_ref;
            (*ptr).data[0] = (raw_frame as *mut ffmpeg::ffi::AVD3D12VAFrame).cast();
            (*ptr).color_range = ffmpeg::ffi::AVColorRange::AVCOL_RANGE_MPEG;
            (*ptr).colorspace = ffmpeg::ffi::AVColorSpace::AVCOL_SPC_BT709;
        }
        src
    };

    // SAFETY: `AVD3D12VAFrame` は C 構造体で全ビット 0 初期化が有効。
    let mut raw_frame: ffmpeg::ffi::AVD3D12VAFrame = unsafe { std::mem::zeroed() };
    raw_frame.texture = tex.as_raw().cast();
    raw_frame.subresource_index = 1;

    let mut dst = HwTransferScratch::empty();
    let mut nv12_src = make_src(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12, &mut raw_frame);
    transfer_hardware_frame_reused(&nv12_src, &mut dst)
        .expect("NV12 D3D12 フレームの直接読み戻し転送が成功すること");
    // SAFETY: `dst.frame()` は有効な `AVFrame` を保持する。
    let first_y_ptr = unsafe { (*dst.frame().as_ptr()).data[0] };
    assert!(!first_y_ptr.is_null());
    assert_eq!(
        // SAFETY: `dst.frame()` は有効な `AVFrame` を保持する。
        unsafe { (*dst.frame().as_ptr()).format },
        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32
    );
    assert_eq!(
        dst.allocated_hw_shape(),
        Some(HwFrameShape {
            width: 256,
            height: 128,
            sw_format: ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
        })
    );
    assert!(
        dst.direct_display_allocated(),
        "直接読み戻し成功時は direct_display_allocated が true になること"
    );
    assert_eq!(
        // SAFETY: `dst.frame()` は有効な `AVFrame` を保持する。
        unsafe { (*dst.frame().as_ptr()).colorspace },
        ffmpeg::ffi::AVColorSpace::AVCOL_SPC_BT709
    );

    // 2 回目も同一形状なので転送先 AVFrame バッファが再利用される。
    transfer_hardware_frame_reused(&nv12_src, &mut dst)
        .expect("2 回目の NV12 読み戻しも成功すること");
    // SAFETY: 同上。
    let second_y_ptr = unsafe { (*dst.frame().as_ptr()).data[0] };
    assert_eq!(
        first_y_ptr, second_y_ptr,
        "定常フレームでは dst バッファが再利用されること"
    );

    // 実際の DXGI_FORMAT_NV12 に対して sw_format=P010LE を申告すると、
    // av_hwframe_transfer_data へフォールスルーせず Fatal(Err) となり形状がクリアされる。
    let mut mismatch_src = make_src(
        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
        &mut raw_frame,
    );
    let err = transfer_hardware_frame_reused(&mismatch_src, &mut dst);
    assert!(
        err.is_err(),
        "DXGI フォーマット不一致時は Fatal エラーで返ること"
    );
    assert_eq!(
        dst.allocated_hw_shape(),
        None,
        "Fatal 後は allocated_hw_shape がクリアされること"
    );
    assert!(
        !dst.direct_display_allocated(),
        "Fatal 後は direct_display_allocated が false に戻ること"
    );

    // SAFETY: Drop 前にスタック上の `raw_frame` 参照を外す。
    unsafe {
        (*nv12_src.as_mut_ptr()).data[0] = std::ptr::null_mut();
        (*mismatch_src.as_mut_ptr()).data[0] = std::ptr::null_mut();
    }
    dst.reset();
    assert_eq!(dst.allocated_hw_shape(), None);
    // SAFETY: 同上。
    assert!(unsafe { (*dst.frame().as_ptr()).buf[0].is_null() });
}
