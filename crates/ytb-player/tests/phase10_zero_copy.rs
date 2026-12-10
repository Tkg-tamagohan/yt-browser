//! Step 3 D3D11VA 単一デバイスゼロコピー回帰テスト（v42_zc_001〜v42_zc_004）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ytb_player::ffmpeg::VideoPlaybackHandle;
use ytb_player::hdr::{HdrTransfer, ToneMapping, VideoColorMetadata, VideoColorRange, YuvColorSpace};
use ytb_player::model::{HwDecodeMode, PlaneBuffer, PlaneBufferPool, Yuv420Frame};
use ytb_player::render::{GpuYuvRenderer, RenderColorOptions};
use ytb_player::window::WindowPlaybackLink;

fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.ffmpeg-cache")
                .join(if cfg!(windows) { "windows" } else { "linux" })
                .join("ffmpeg")
        });
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

fn generate_vp9_clip(path: &Path, width: u32, height: u32) {
    let status = Command::new(ffmpeg_executable())
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=red:s={width}x{height}:r=30:d=0.4"),
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "10",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg を実行できること");
    assert!(status.success(), "テスト VP9 クリップ生成に失敗");
}

#[test]
fn v42_zc_001_single_device_zero_copy_or_multistage_fallback_decodes_first_keyframe() {
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("red.webm");
    generate_vp9_clip(&clip, 320, 180);

    let renderer = Arc::new(GpuYuvRenderer::new_headless().unwrap());
    let opened = ytb_player::demux::SharedPacketDemuxer::open_with_selection(
        ytb_player::model::MediaInput::local(&clip),
        None,
        ytb_player::demux::DEFAULT_DEMUXER_MAX_BYTES,
        true,
        false,
    )
    .unwrap();
    let stream = opened.video.expect("video stream");

    #[cfg(windows)]
    let playback = VideoPlaybackHandle::start_shared_with_d3d11(
        opened.demuxer,
        stream,
        0.0,
        HwDecodeMode::D3d11va,
        ytb_player::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
        ytb_player::demux::DEFAULT_DEMUXER_MAX_BYTES,
        None,
        Some(renderer.shared_device_context()),
    )
    .unwrap();

    #[cfg(not(windows))]
    let playback = VideoPlaybackHandle::start_shared(
        opened.demuxer,
        stream,
        0.0,
        HwDecodeMode::D3d11va,
        ytb_player::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
        ytb_player::demux::DEFAULT_DEMUXER_MAX_BYTES,
        None,
    )
    .unwrap();

    let shared = playback.shared();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut first_frame = None;
    while Instant::now() < deadline {
        if let Some(frame) = shared.take_due_frame(0.0) {
            first_frame = Some(frame);
            break;
        }
        assert_eq!(shared.error(), None, "デコードエラーが発生してはならない");
        std::thread::sleep(Duration::from_millis(5));
    }
    let frame = first_frame.expect("ゼロコピーまたは多段退避で先頭キーフレームが復号されること");
    let rgba = renderer.render_offscreen(&frame.frame).unwrap();
    assert_eq!(rgba.width, 320);
    assert_eq!(rgba.height, 180);
    // 赤単色クリップなので R > 180, G < 60, B < 60 を満たす（黒画面ではない）。
    let center = ((90 * 320) + 160) * 4;
    assert!(
        rgba.pixels[center] > 180 && rgba.pixels[center + 1] < 60 && rgba.pixels[center + 2] < 60,
        "先頭フレームが黒画面にならず赤を描画すること: {:?}",
        &rgba.pixels[center..center + 4]
    );
    playback.stop();
}

#[cfg(windows)]
#[test]
fn v42_zc_002_ring_slot_never_overwrites_in_use_slot_and_unblocks_within_100ms_on_cancel() {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use ytb_player::render::D3d11ZeroCopyRing;

    let renderer = GpuYuvRenderer::new_headless().unwrap();
    let shared_ctx = renderer.shared_device_context();

    let desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        MipLevels: 1,
        ArraySize: 2,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut src_tex = None;
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&desc, None, Some(&mut src_tex))
    }
    .unwrap();
    let src_tex = src_tex.unwrap();

    let mut ring = D3d11ZeroCopyRing::new(shared_ctx);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut held = Vec::new();
    for _ in 0..4 {
        let frame = ring
            .copy_from_array_slice(&src_tex, 0, 64, 64, false, &cancel)
            .unwrap()
            .expect("K=4 スロットすべて取得できること");
        held.push(frame);
    }

    // 5 枚目は全スロット使用中のためブロックし、cancel=true で 100ms 以内に解除されること。
    let cancel_trigger = Arc::clone(&cancel);
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        cancel_trigger.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let fifth = ring
        .copy_from_array_slice(&src_tex, 0, 64, 64, false, &cancel)
        .unwrap();
    let elapsed = started.elapsed();
    trigger.join().unwrap();
    assert!(fifth.is_none(), "キャンセル時はスロット上書きせず None で抜けること");
    assert!(
        elapsed < Duration::from_millis(100),
        "停止有界性 100ms 以内を満たすこと: elapsed={elapsed:?}"
    );

    // 1 スロット返却後は再取得できること。
    cancel.store(false, Ordering::Release);
    held.pop();
    let reused = ring
        .copy_from_array_slice(&src_tex, 0, 64, 64, false, &cancel)
        .unwrap();
    assert!(reused.is_some(), "解放されたスロットを再利用できること");
}

#[test]
fn v42_zc_003_color_parity_nv12_p010_and_all_9_tone_mappers_within_1_lsb() {
    let renderer = GpuYuvRenderer::new_headless().unwrap();

    // 1. 8bit NV12 vs YUV420P (BT.709)
    let planar8 = Yuv420Frame::new_planar(4, 4, 8, 1, 1, false, vec![160; 16], vec![100; 4], vec![200; 4]);
    let semi8 = Yuv420Frame::new_semi_planar(
        4,
        4,
        8,
        1,
        1,
        false,
        vec![160; 16],
        [100_u8, 200_u8].repeat(4),
    );
    let bt709 = RenderColorOptions {
        metadata: VideoColorMetadata {
            color_space: YuvColorSpace::Bt709,
            range: VideoColorRange::Limited,
            transfer: HdrTransfer::Sdr,
            ..VideoColorMetadata::default()
        },
        ..RenderColorOptions::default()
    };
    let out_p8 = renderer.render_offscreen_with_options(&planar8, &bt709).unwrap();
    let out_s8 = renderer.render_offscreen_with_options(&semi8, &bt709).unwrap();
    let mean_diff_8 = mean_rgb_diff(&out_p8.pixels, &out_s8.pixels);
    assert!(mean_diff_8 < 1.0, "NV12/Planar8 平均 RGB 差が 1.0/255 未満: {mean_diff_8}");

    // 2. 10bit P010 vs 10bit planar across all 9 HDR tone-mapping modes
    let y10 = (700_u16 << 6).to_le_bytes().repeat(16);
    let u10 = (420_u16 << 6).to_le_bytes().repeat(4);
    let v10 = (620_u16 << 6).to_le_bytes().repeat(4);
    let mut uv10 = Vec::with_capacity(16);
    for _ in 0..4 {
        uv10.extend_from_slice(&(420_u16 << 6).to_le_bytes());
        uv10.extend_from_slice(&(620_u16 << 6).to_le_bytes());
    }
    let planar10 = Yuv420Frame::new_planar(4, 4, 10, 1, 1, true, y10.clone(), u10, v10);
    let semi10 = Yuv420Frame::new_semi_planar(4, 4, 10, 1, 1, true, y10, uv10);

    for tone_mapping in ToneMapping::ALL {
        let opts = RenderColorOptions {
            metadata: VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                range: VideoColorRange::Limited,
                transfer: HdrTransfer::Pq,
                bt2020_primaries: true,
                mastering_max_luminance: Some(1000.0),
                max_cll: Some(1000),
                max_fall: Some(400),
            },
            tone_mapping,
            ..RenderColorOptions::default()
        };
        let a = renderer.render_offscreen_with_options(&planar10, &opts).unwrap();
        let b = renderer.render_offscreen_with_options(&semi10, &opts).unwrap();
        let diff = mean_rgb_diff(&a.pixels, &b.pixels);
        assert!(
            diff < 1.0,
            "tone_mapping={tone_mapping:?} の P010/Planar10 差が 1.0/255 未満: {diff}"
        );
    }
}

#[test]
fn v42_zc_004_20_resolution_switches_plane_pool_bounded_and_startup_barrier() {
    // 1. 20 回の解像度・ビット深度切替で PlaneBufferPool と描画キャッシュが有界であること。
    let renderer = GpuYuvRenderer::new_headless().unwrap();
    let pool = Arc::new(PlaneBufferPool::new());
    for i in 0..20_u32 {
        let w = 16 + (i % 5) * 4;
        let h = 16 + (i % 4) * 4;
        let is_10bit = !i.is_multiple_of(2);
        let bps = if is_10bit { 2 } else { 1 };
        let y_len = (w * h) as usize * bps;
        let uv_len = (w.div_ceil(2) * h.div_ceil(2)) as usize * bps * 2;
        let mut y_buf = pool.acquire(y_len);
        y_buf.resize(y_len, 128);
        let mut uv_buf = pool.acquire(uv_len);
        uv_buf.resize(uv_len, 128);
        let frame = Yuv420Frame::new_semi_planar_buffers(
            w,
            h,
            if is_10bit { 10 } else { 8 },
            1,
            1,
            is_10bit,
            PlaneBuffer::from_pooled(y_buf, Arc::clone(&pool)),
            PlaneBuffer::from_pooled(uv_buf, Arc::clone(&pool)),
        );
        let rgba = renderer.render_offscreen(&frame).unwrap();
        assert_eq!(rgba.width, w);
        assert_eq!(rgba.height, h);
    }
    assert!(
        pool.pooled_count() <= 48,
        "PlaneBufferPool が有界上限内に収まること: {}",
        pool.pooled_count()
    );

    // 2. RendererReadyState 起動バリア: ヘッドレスは 0ms、窓モードは Ready 通知で即時起床。
    let headless_link = WindowPlaybackLink::new();
    let t0 = Instant::now();
    assert!(headless_link
        .wait_for_renderer(Duration::from_secs(2), None)
        .is_none());
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "ヘッドレス時の起動バリアは待機なしで通過すること"
    );

    let window_link = Arc::new(WindowPlaybackLink::new());
    window_link.set_window_mode(true);
    let link_for_thread = Arc::clone(&window_link);
    let shared_renderer = Arc::new(renderer);
    let renderer_for_thread = Arc::clone(&shared_renderer);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        link_for_thread.set_renderer_ready(renderer_for_thread);
    });
    let resolved = window_link
        .wait_for_renderer(Duration::from_secs(2), None)
        .expect("窓モード起動バリアが Ready を受け取ること");
    setter.join().unwrap();
    assert!(Arc::ptr_eq(&resolved, &shared_renderer));
}

fn mean_rgb_diff(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0.iter()) {
        for c in 0..3 {
            sum += (f64::from(pa[c]) - f64::from(pb[c])).abs();
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        sum / count as f64
    }
}
