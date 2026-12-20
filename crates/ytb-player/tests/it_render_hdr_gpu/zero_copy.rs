//! Step 3 D3D11VA 単一デバイスゼロコピー回帰テスト（v42_zc_001〜v42_zc_004）。

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::common::generate_vp9_clip;
use crate::GPU_TEST_LOCK;

use ytb_player::ffmpeg::VideoPlaybackHandle;
use ytb_player::hdr::{
    HdrTransfer, ToneMapping, VideoColorMetadata, VideoColorRange, YuvColorSpace,
};
use ytb_player::model::{HwDecodeMode, PlaneBuffer, PlaneBufferPool, Yuv420Frame};
use ytb_player::render::RenderColorOptions;
use ytb_player::window::WindowPlaybackLink;

#[test]
fn v42_zc_001_single_device_zero_copy_or_multistage_fallback_decodes_first_keyframe() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("red.webm");
    generate_vp9_clip(&clip, 320, 180);

    let renderer = Arc::new(crate::shared_headless_renderer().unwrap());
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
    #[cfg(windows)]
    if renderer.shared_device_context().supports_zero_copy() {
        assert!(
            frame.frame.is_gpu_zero_copy(),
            "ゼロコピー対応デバイスでは起動先頭フレームが GPU ゼロコピー経路で復号されること"
        );
    }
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
fn supports_planar_format(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> bool {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_FORMAT_SUPPORT_SHADER_SAMPLE, D3D11_FORMAT_SUPPORT_TEXTURE2D,
    };
    let required = (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 | D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0) as u32;
    // SAFETY: `device` は有効なテスト用 `ID3D11Device` COM 参照（読み取り照会のみ）。
    unsafe { device.CheckFormatSupport(format) }
        .map(|flags| (flags & required) == required)
        .unwrap_or(false)
}

#[cfg(windows)]
#[test]
fn v42_zc_002_ring_slot_never_overwrites_in_use_slot_and_unblocks_within_100ms_on_cancel() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use ytb_player::render::D3d11ZeroCopyRing;

    let renderer = crate::shared_headless_renderer().unwrap();
    let shared_ctx = renderer.shared_device_context();
    if !supports_planar_format(shared_ctx.device(), DXGI_FORMAT_NV12) {
        return;
    }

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
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`desc` は有効な NV12 配列記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&desc, None, Some(&mut src_tex))
    }
    .unwrap();
    let src_tex = src_tex.unwrap();

    let device_lock = Arc::clone(shared_ctx.device_lock());
    let mut ring = D3d11ZeroCopyRing::new(shared_ctx);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut held = Vec::new();
    for _ in 0..5 {
        let frame = ring
            .copy_from_array_slice(&src_tex, 0, 64, 64, false, &cancel)
            .unwrap()
            .expect("K=5 スロットすべて取得できること");
        held.push(frame);
    }

    // 6 枚目は全スロット使用中のためブロックし、cancel=true + wake_ring_waiters() で 100ms 以内に解除されること。
    let cancel_trigger = Arc::clone(&cancel);
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        cancel_trigger.store(true, Ordering::Release);
        device_lock.wake_ring_waiters();
    });
    let started = Instant::now();
    let fifth = ring
        .copy_from_array_slice(&src_tex, 0, 64, 64, false, &cancel)
        .unwrap();
    let elapsed = started.elapsed();
    trigger.join().unwrap();
    assert!(
        fifth.is_none(),
        "キャンセル時はスロット上書きせず None で抜けること"
    );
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
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let renderer = crate::shared_headless_renderer().unwrap();

    // 1. 8bit NV12 vs YUV420P (BT.709)
    let planar8 = Yuv420Frame::new_planar(
        4,
        4,
        8,
        1,
        1,
        false,
        vec![160; 16],
        vec![100; 4],
        vec![200; 4],
    );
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
    let out_p8 = renderer
        .render_offscreen_with_options(&planar8, &bt709)
        .unwrap();
    let out_s8 = renderer
        .render_offscreen_with_options(&semi8, &bt709)
        .unwrap();
    let mean_diff_8 = mean_rgb_diff(&out_p8.pixels, &out_s8.pixels);
    assert!(
        mean_diff_8 < 1.0,
        "NV12/Planar8 平均 RGB 差が 1.0/255 未満: {mean_diff_8}"
    );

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
        let a = renderer
            .render_offscreen_with_options(&planar10, &opts)
            .unwrap();
        let b = renderer
            .render_offscreen_with_options(&semi10, &opts)
            .unwrap();
        let diff = mean_rgb_diff(&a.pixels, &b.pixels);
        assert!(
            diff < 1.0,
            "tone_mapping={tone_mapping:?} の P010/Planar10 差が 1.0/255 未満: {diff}"
        );
    }
}

#[test]
fn v42_zc_004_20_resolution_switches_plane_pool_bounded_and_startup_barrier() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // 1. 20 回の解像度・ビット深度切替で PlaneBufferPool と描画キャッシュが有界であること。
    let renderer = crate::shared_headless_renderer().unwrap();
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

#[cfg(windows)]
#[test]
fn v42_zc_003_direct_array_slice_uv_max_prevents_padding_bleed_and_cs_peak_matches_cpu() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
    };
    use ytb_player::hdr::{normalized_luma, pq_eotf_nits};
    use ytb_player::render::{D3d11ZeroCopyFrame, D3d11ZeroCopyRing};

    let renderer = crate::shared_headless_renderer().unwrap();
    let shared_ctx = renderer.shared_device_context();

    // ゼロコピー対応ハードウェア GPU（RX 7800 XT 等）では複数スライス配列の array_slice=1 で
    // DirectArraySlice の UV ストライド整合と uv_max クランプを検証する。
    // CI のヘッドレス WARP / Hyper-V 仮想アダプタ（supports_zero_copy() == false）では
    // planar NV12 Texture2DArray の UV SRV が下半分で 0 返却となるドライバ制約があり本番でも
    // ゼロコピー無効のため、RingSlot (Texture2D) 側で uv_max クランプを検証し、
    // P010 の cs_5_0 ピーク計測は slice=0 で検証する。
    let test_slice = if shared_ctx.supports_zero_copy() {
        1_u32
    } else {
        0_u32
    };
    if !supports_planar_format(shared_ctx.device(), DXGI_FORMAT_NV12) {
        return;
    }
    // 1. Padded NV12 Texture2DArray (64x64 allocated, 64x60 visible; rows 60..64 are bright magenta).
    let tex_w = 64_u32;
    let tex_h = 64_u32;
    let vis_h = 60_u32;
    let nv12_desc = D3D11_TEXTURE2D_DESC {
        Width: tex_w,
        Height: tex_h,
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
    let mut nv12_tex = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`nv12_desc` は有効な NV12 記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
    }
    .unwrap();
    let nv12_tex = nv12_tex.unwrap();
    let staging_nv12_desc = D3D11_TEXTURE2D_DESC {
        ArraySize: 1,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..nv12_desc
    };
    let mut staging_nv12 = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`staging_nv12_desc` は有効な書き込み用ステージング記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&staging_nv12_desc, None, Some(&mut staging_nv12))
    }
    .unwrap();
    let staging_nv12 = staging_nv12.unwrap();
    // Fill staging NV12: visible rows 0..60 = black (Y=16, U=128, V=128),
    // padding rows 60..64 = bright magenta (Y=235, U=240, V=240).
    // SAFETY: `device_lock` 獲得下で `tex_w × tex_h` の NV12 ステージングテクスチャを `Map(WRITE)` し、
    // Y プレーン（`tex_h` 行）および UV プレーン（`tex_h / 2` 行）の境界内へ書き込んで `Unmap`・転送する。
    unsafe {
        let _lock = shared_ctx.device_lock().lock();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        shared_ctx
            .context()
            .Map(&staging_nv12, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .unwrap();
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *mut u8;
        for y in 0..tex_h as usize {
            let luma = if (y as u32) < vis_h { 16_u8 } else { 235_u8 };
            std::slice::from_raw_parts_mut(base.add(y * pitch), tex_w as usize).fill(luma);
        }
        let uv_base = base.add(tex_h as usize * pitch);
        for cy in 0..(tex_h as usize / 2) {
            let (u, v) = if (cy as u32) < (vis_h / 2) {
                (128_u8, 128_u8)
            } else {
                (240_u8, 240_u8)
            };
            let row = std::slice::from_raw_parts_mut(uv_base.add(cy * pitch), tex_w as usize);
            for cx in 0..(tex_w as usize / 2) {
                row[cx * 2] = u;
                row[cx * 2 + 1] = v;
            }
        }
        shared_ctx.context().Unmap(&staging_nv12, 0);
        shared_ctx.context().CopySubresourceRegion(
            &nv12_tex,
            test_slice,
            0,
            0,
            0,
            &staging_nv12,
            0,
            None,
        );
    }
    let mut nv12_ring = D3d11ZeroCopyRing::new(shared_ctx.clone());
    let nv12_cancel = AtomicBool::new(false);
    let ring_nv12 = nv12_ring
        .copy_from_array_slice(&nv12_tex, test_slice, tex_w, vis_h, false, &nv12_cancel)
        .unwrap()
        .expect("NV12 RingSlot を取得できること");
    let gpu_nv12_ring = Yuv420Frame::new_gpu(tex_w, vis_h, 8, 1, 1, false, ring_nv12);
    let rgba_ring = renderer.render_offscreen(&gpu_nv12_ring).unwrap();
    assert_eq!(rgba_ring.width, tex_w);
    assert_eq!(rgba_ring.height, vis_h);
    let bottom_row_start = ((vis_h - 1) * tex_w * 4) as usize;
    for x in 0..tex_w as usize {
        let px = &rgba_ring.pixels[bottom_row_start + x * 4..bottom_row_start + x * 4 + 4];
        assert!(
            px[0] <= 2 && px[1] <= 2 && px[2] <= 2,
            "RingSlot の uv_max クランプで端数パディング行のマゼンタ滲みを遮断すること (x={x}): {px:?}"
        );
    }
    if shared_ctx.supports_zero_copy() {
        let nv12_srvs = shared_ctx
            .create_direct_array_srvs(&nv12_tex, test_slice, false)
            .unwrap();
        let direct_nv12 = Arc::new(D3d11ZeroCopyFrame::from_direct_array_slice(
            &nv12_tex,
            nv12_srvs,
            false,
            Arc::new(()),
            shared_ctx.device_generation(),
        ));
        let gpu_nv12_frame = Yuv420Frame::new_gpu(tex_w, vis_h, 8, 1, 1, false, direct_nv12);
        let rgba = renderer.render_offscreen(&gpu_nv12_frame).unwrap();
        assert_eq!(rgba.width, tex_w);
        assert_eq!(rgba.height, vis_h);
        // Check bottom-most visible row (y = 59): must be black with zero magenta bleed from row 60..64.
        for x in 0..tex_w as usize {
            let px = &rgba.pixels[bottom_row_start + x * 4..bottom_row_start + x * 4 + 4];
            assert!(
                px[0] <= 2 && px[1] <= 2 && px[2] <= 2,
                "DirectArraySlice の uv_max クランプで端数パディング行のマゼンタ滲みを遮断すること (x={x}): {px:?}"
            );
        }
    }

    // 2. 10-bit P010 Texture2DArray: test cs_5_0 measure_gpu_peak_nits on DirectArraySlice and RingSlot.
    if !supports_planar_format(shared_ctx.device(), DXGI_FORMAT_P010) {
        return;
    }
    let visible_peak_code = 700_u16 << 6;
    let padding_bright_code = 940_u16 << 6;
    let base_code = 64_u16 << 6;
    let p010_desc = D3D11_TEXTURE2D_DESC {
        Format: DXGI_FORMAT_P010,
        ..nv12_desc
    };
    let mut p010_tex = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`p010_desc` は有効な P010 記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&p010_desc, None, Some(&mut p010_tex))
    }
    .unwrap();
    let p010_tex = p010_tex.unwrap();
    let staging_p010_desc = D3D11_TEXTURE2D_DESC {
        Format: DXGI_FORMAT_P010,
        ..staging_nv12_desc
    };
    let mut staging_p010 = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`staging_p010_desc` は有効なステージング記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&staging_p010_desc, None, Some(&mut staging_p010))
    }
    .unwrap();
    let staging_p010 = staging_p010.unwrap();
    // SAFETY: `device_lock` 獲得下で `tex_w × tex_h` の P010（16bit/サンプル）ステージングテクスチャを
    // `Map(WRITE)` し、Y・UV プレーン境界内へ書き込んで `Unmap`・`CopySubresourceRegion` する。
    unsafe {
        let _lock = shared_ctx.device_lock().lock();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        shared_ctx
            .context()
            .Map(&staging_p010, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .unwrap();
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *mut u8;
        for y in 0..tex_h as usize {
            let row =
                std::slice::from_raw_parts_mut(base.add(y * pitch) as *mut u16, tex_w as usize);
            for (x, slot) in row.iter_mut().enumerate() {
                *slot = if (y as u32) >= vis_h {
                    // Bright padding row that MUST be ignored by cs_peak_array_main (src_height = 60).
                    padding_bright_code
                } else if x < 16 && y < 16 {
                    visible_peak_code
                } else {
                    base_code
                };
            }
        }
        let uv_base = base.add(tex_h as usize * pitch);
        for cy in 0..(tex_h as usize / 2) {
            let row =
                std::slice::from_raw_parts_mut(uv_base.add(cy * pitch) as *mut u16, tex_w as usize);
            row.fill(512_u16 << 6);
        }
        shared_ctx.context().Unmap(&staging_p010, 0);
        shared_ctx.context().CopySubresourceRegion(
            &p010_tex,
            test_slice,
            0,
            0,
            0,
            &staging_p010,
            0,
            None,
        );
    }

    let hdr_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        range: VideoColorRange::Limited,
        transfer: HdrTransfer::Pq,
        bt2020_primaries: true,
        ..VideoColorMetadata::default()
    };
    let expected_nits = pq_eotf_nits(normalized_luma(
        f64::from(visible_peak_code) / 65535.0,
        VideoColorRange::Limited,
        10,
    ));

    // DirectArraySlice (cs_peak_array_main)
    let p010_srvs = shared_ctx
        .create_direct_array_srvs(&p010_tex, test_slice, true)
        .unwrap();
    let direct_p010 = Arc::new(D3d11ZeroCopyFrame::from_direct_array_slice(
        &p010_tex,
        p010_srvs,
        true,
        Arc::new(()),
        shared_ctx.device_generation(),
    ));
    let gpu_p010_direct = Yuv420Frame::new_gpu(tex_w, vis_h, 10, 1, 1, true, direct_p010);
    let direct_peak = renderer
        .measure_gpu_peak_nits(&gpu_p010_direct, &hdr_meta)
        .expect("DirectArraySlice で cs_5_0 ピーク輝度を計測できること");
    assert!(
        (direct_peak - expected_nits).abs() / expected_nits < 0.01,
        "DirectArraySlice ピーク輝度が期待値と一致しパディング行を無視すること: got={direct_peak}, expected={expected_nits}"
    );

    // RingSlot (cs_peak_main)
    let mut ring = D3d11ZeroCopyRing::new(shared_ctx);
    let cancel = AtomicBool::new(false);
    let ring_p010 = ring
        .copy_from_array_slice(&p010_tex, test_slice, tex_w, vis_h, true, &cancel)
        .unwrap()
        .expect("P010 RingSlot を取得できること");
    let gpu_p010_ring = Yuv420Frame::new_gpu(tex_w, vis_h, 10, 1, 1, true, ring_p010);
    let ring_peak = renderer
        .measure_gpu_peak_nits(&gpu_p010_ring, &hdr_meta)
        .expect("RingSlot で cs_5_0 ピーク輝度を計測できること");
    assert!(
        (ring_peak - expected_nits).abs() / expected_nits < 0.01,
        "RingSlot ピーク輝度が期待値と一致すること: got={ring_peak}, expected={expected_nits}"
    );

    // 2 スロットピンポン非ブロッキング計測（measure_gpu_peak_nits_async）が
    // 同一 frame_id・世代の完了済みスロットを exact_for_frame として回収すること。
    let gen0 = (1_u64, 1_u64, 0_u64);
    let bright_frame_id = 101_u64;
    let mut async_exact = None;
    for _ in 0..20 {
        let m = renderer.measure_gpu_peak_nits_async(
            &gpu_p010_ring,
            &hdr_meta,
            bright_frame_id,
            gen0,
            true,
        );
        if m.exact_for_frame.is_some() {
            async_exact = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let async_peak = async_exact
        .expect("measure_gpu_peak_nits_async が非ブロッキングで対象フレームの exact ピーク輝度を回収すること");
    assert!(
        (async_peak - expected_nits).abs() / expected_nits < 0.01,
        "非ブロッキング計測ピーク輝度が期待値と一致すること: got={async_peak}, expected={expected_nits}"
    );

    // 暗色（base_code のみ）の別テクスチャを test_slice へ用意し、WARP でも非 0 スライスを参照しないようにする。
    let mut p010_dim_tex = None;
    // SAFETY: `shared_for_dim` の有効なデバイス・コンテキストに対し `device_lock` 獲得下で
    // `CreateTexture2D`・`Map(WRITE)`（`tex_w × tex_h` の P010 Y プレーン境界内書込）・`Unmap`・転送を行う。
    unsafe {
        let shared_for_dim = renderer.shared_device_context();
        shared_for_dim
            .device()
            .CreateTexture2D(&p010_desc, None, Some(&mut p010_dim_tex))
            .unwrap();
        let p010_dim_tex = p010_dim_tex.as_ref().unwrap();
        let _lock = shared_for_dim.device_lock().lock();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        shared_for_dim
            .context()
            .Map(&staging_p010, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .unwrap();
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *mut u8;
        for y in 0..tex_h as usize {
            let row =
                std::slice::from_raw_parts_mut(base.add(y * pitch) as *mut u16, tex_w as usize);
            row.fill(base_code);
        }
        shared_for_dim.context().Unmap(&staging_p010, 0);
        shared_for_dim.context().CopySubresourceRegion(
            p010_dim_tex,
            test_slice,
            0,
            0,
            0,
            &staging_p010,
            0,
            None,
        );
    }
    let p010_dim_tex = p010_dim_tex.unwrap();
    let ring_p010_dim = ring
        .copy_from_array_slice(&p010_dim_tex, test_slice, tex_w, vis_h, true, &cancel)
        .unwrap()
        .expect("P010 dim RingSlot を取得できること");
    let gpu_p010_dim = Yuv420Frame::new_gpu(tex_w, vis_h, 10, 1, 1, true, ring_p010_dim);

    // (A) 同一世代で別フレーム（dim_frame_id）を描画した初回は、前の bright 値が
    // display_peak_nits（連続再生用 1 フレーム遅延近似）に返っても exact_for_frame には入らないこと。
    let dim_frame_id = 102_u64;
    let first_dim =
        renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &hdr_meta, dim_frame_id, gen0, true);
    assert_eq!(
        first_dim.exact_for_frame, None,
        "別フレームの完了済みピーク値が新フレームの exact_for_frame に混入しないこと"
    );
    assert!(
        first_dim
            .display_peak_nits
            .is_some_and(|n| (n - expected_nits).abs() / expected_nits < 0.01),
        "同一世代の連続再生近似値 display_peak_nits は直近完了値を維持すること: {first_dim:?}"
    );
    // 同じ dim フレームを再描画し続けると、自身の計測完了時に exact_for_frame が dim (< 1.0 nits) で確定すること。
    let mut dim_exact = None;
    for _ in 0..20 {
        let m = renderer.measure_gpu_peak_nits_async(
            &gpu_p010_dim,
            &hdr_meta,
            dim_frame_id,
            gen0,
            true,
        );
        if m.exact_for_frame.is_some() {
            dim_exact = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let dim_exact = dim_exact.expect("dim フレーム自身の exact_for_frame が回収されること");
    assert!(
        dim_exact < 1.0,
        "dim フレーム自身のピーク輝度が 1.0 nits 未満であること: got={dim_exact}"
    );

    // (B) シーク世代変更時（一時停止中の高輝度→暗部シーク想定）:
    // 旧世代の bright 完了値が残っていても、新世代の初回呼び出しでは display_peak_nits / exact_for_frame
    // の双方に旧世代値が持ち越されず、後続再描画で新世代の dim 値が exact_for_frame として回収されること。
    let mut bright_again = None;
    for _ in 0..20 {
        let m = renderer.measure_gpu_peak_nits_async(&gpu_p010_ring, &hdr_meta, 103, gen0, true);
        if m.exact_for_frame.is_some() {
            bright_again = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(bright_again.is_some_and(|n| n > 100.0));

    let gen1 = (1_u64, 2_u64, 0_u64);
    let after_seek =
        renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &hdr_meta, 201, gen1, true);
    assert_eq!(
        after_seek.exact_for_frame, None,
        "シーク直後の初回描画で旧世代値が exact_for_frame に入らないこと"
    );
    assert_eq!(
        after_seek.display_peak_nits, None,
        "シーク世代変更時は旧世代の display_peak_nits も持ち越さないこと"
    );
    let mut after_seek_exact = None;
    for _ in 0..20 {
        let m = renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &hdr_meta, 201, gen1, true);
        if m.exact_for_frame.is_some() {
            after_seek_exact = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let after_seek_exact = after_seek_exact
        .expect("シーク後の再描画で移動先フレームの exact_for_frame が回収されること");
    assert!(
        after_seek_exact < 1.0,
        "シーク先 dim フレームのピーク輝度が 1.0 nits 未満であること: got={after_seek_exact}"
    );

    // (C) 同一デコード世代での HDR(PQ) -> SDR -> HDR(PQ) および PQ -> HLG 切替時:
    // transfer_epoch の変化（および SDR 経由）により GpuYuvRenderer 側の非同期ピーク状態が失効し、
    // 再遷移初回描画の display_peak_nits に旧 HDR 区間の高輝度値が復活しないこと。
    let mut pq_again = None;
    for _ in 0..20 {
        let m = renderer.measure_gpu_peak_nits_async(&gpu_p010_ring, &hdr_meta, 301, gen1, true);
        if m.exact_for_frame.is_some() {
            pq_again = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(pq_again.is_some_and(|n| n > 100.0));

    let sdr_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt709,
        transfer: HdrTransfer::Sdr,
        ..VideoColorMetadata::default()
    };
    let gen1_sdr = (1_u64, 2_u64, 1_u64);
    let sdr_res =
        renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &sdr_meta, 302, gen1_sdr, true);
    assert_eq!(sdr_res.exact_for_frame, None);
    assert_eq!(sdr_res.display_peak_nits, None);

    // 最小化中に SDR を通過した場合も含め、transfer_epoch が進んだ再 HDR 区間の初回は None となること
    let gen1_pq2 = (1_u64, 2_u64, 2_u64);
    let after_sdr_to_pq =
        renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &hdr_meta, 303, gen1_pq2, true);
    assert_eq!(after_sdr_to_pq.exact_for_frame, None);
    assert_eq!(
        after_sdr_to_pq.display_peak_nits, None,
        "HDR->SDR->HDR 遷移直後に旧 HDR 区間の display_peak_nits が復活しないこと"
    );

    // PQ -> HLG 直接切替でも旧 PQ 区間の高輝度値が復活しないこと
    let mut pq2_bright = None;
    for _ in 0..20 {
        let m =
            renderer.measure_gpu_peak_nits_async(&gpu_p010_ring, &hdr_meta, 304, gen1_pq2, true);
        if m.exact_for_frame.is_some() {
            pq2_bright = m.exact_for_frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(pq2_bright.is_some_and(|n| n > 100.0));
    let hlg_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Hlg,
        ..VideoColorMetadata::default()
    };
    let gen1_hlg = (1_u64, 2_u64, 3_u64);
    let after_pq_to_hlg =
        renderer.measure_gpu_peak_nits_async(&gpu_p010_dim, &hlg_meta, 305, gen1_hlg, true);
    assert_eq!(after_pq_to_hlg.exact_for_frame, None);
    assert_eq!(
        after_pq_to_hlg.display_peak_nits, None,
        "PQ->HLG 切替直後に旧 PQ 区間の display_peak_nits が復活しないこと"
    );
}

#[cfg(windows)]
#[test]
fn w2b_2_cs_peak_tree_reduction_matches_cpu_reference_bit_exact() {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_P010, DXGI_SAMPLE_DESC};
    use ytb_player::hdr::{
        hlg_inverse_oetf, normalized_luma, pq_eotf_nits, HdrTransfer, VideoColorMetadata,
        VideoColorRange, YuvColorSpace,
    };
    use ytb_player::model::Yuv420Frame;
    use ytb_player::render::{D3d11ZeroCopyFrame, D3d11ZeroCopyRing};

    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let renderer = match crate::shared_headless_renderer() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("D3D11 デバイス作成不可のためスキップ: {err}");
            return;
        }
    };
    let shared_ctx = renderer.shared_device_context();
    if !supports_planar_format(shared_ctx.device(), DXGI_FORMAT_P010) {
        eprintln!("P010 SRV 未対応環境のためスキップ");
        return;
    }

    // 16x16 スレッドグループ × 4x4 ストライド = 64x64 単位に対し、端数グループ（範囲外スレッド）が
    // 必ず発生する非 64 倍数寸法（可視 140x100、テクスチャ 192x128）で検証する。
    let tex_w = 192_u32;
    let tex_h = 128_u32;
    let vis_w = 140_u32;
    let vis_h = 100_u32;
    let p010_desc = D3D11_TEXTURE2D_DESC {
        Width: tex_w,
        Height: tex_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_P010,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..p010_desc
    };
    let mut p010_tex = None;
    let mut staging_tex = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device`、`p010_desc` / `staging_desc` は有効な P010 記述子。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&p010_desc, None, Some(&mut p010_tex))
            .unwrap();
        shared_ctx
            .device()
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
            .unwrap();
    }
    let p010_tex = p010_tex.unwrap();
    let staging_tex = staging_tex.unwrap();

    // 各リダクション段 (s=128..1) と端数グループ境界を網羅するピーク座標ケース。
    // (peak_x, peak_y, peak_10bit_code, transfer)
    let cases = [
        (0_u32, 0_u32, 620_u16, HdrTransfer::Pq), // gidx = 0 (先頭レーン)
        (60, 28, 710, HdrTransfer::Pq),           // gidx = 127 (s=128 左半末尾)
        (0, 32, 745, HdrTransfer::Pq),            // gidx = 128 (s=128 右半先頭)
        (60, 60, 815, HdrTransfer::Pq),           // gidx = 255 (グループ最終スレッド)
        (136, 96, 890, HdrTransfer::Pq),          // 端数グループの最終有効サンプル
        (136, 96, 840, HdrTransfer::Hlg),         // HLG + 端数グループ最終有効サンプル
        (4, 4, 64, HdrTransfer::Pq), // 最小黒レベル (可視内均一、範囲外パディングに高輝度配置)
    ];

    let mut ring = D3d11ZeroCopyRing::new(shared_ctx.clone());
    let cancel = AtomicBool::new(false);

    for &(peak_x, peak_y, peak_10bit, transfer) in &cases {
        let mut y_plane = vec![64_u16 << 6; (tex_w * tex_h) as usize];
        // 可視領域内へ決定的なグラデーション背景を敷き、指定座標のみ最大値を置く。
        for y in 0..vis_h {
            for x in 0..vis_w {
                let bg_10bit = 64_u16 + (((x * 7 + y * 13) % 120) as u16);
                let code = bg_10bit.min(peak_10bit);
                y_plane[(y * tex_w + x) as usize] = code << 6;
            }
        }
        // 範囲外パディング領域には極大輝度を置き、範囲外スレッドの 0u 初期化が機能することを検証する。
        for y in 0..tex_h {
            for x in 0..tex_w {
                if x >= vis_w || y >= vis_h {
                    y_plane[(y * tex_w + x) as usize] = 1020_u16 << 6;
                }
            }
        }
        y_plane[(peak_y * tex_w + peak_x) as usize] = peak_10bit << 6;

        // SAFETY: `device_lock` 獲得下で `tex_w × tex_h` の P010 ステージングテクスチャを `Map(WRITE)` し、
        // Y・UV プレーン境界内へ書き込んで `Unmap`・`CopySubresourceRegion` する。
        unsafe {
            let _lock = shared_ctx.device_lock().lock();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            shared_ctx
                .context()
                .Map(&staging_tex, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .unwrap();
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *mut u8;
            for y in 0..tex_h as usize {
                let row =
                    std::slice::from_raw_parts_mut(base.add(y * pitch) as *mut u16, tex_w as usize);
                row.copy_from_slice(&y_plane[y * tex_w as usize..(y + 1) * tex_w as usize]);
            }
            let uv_base = base.add(tex_h as usize * pitch);
            for cy in 0..(tex_h as usize / 2) {
                let row = std::slice::from_raw_parts_mut(
                    uv_base.add(cy * pitch) as *mut u16,
                    tex_w as usize,
                );
                row.fill(512_u16 << 6);
            }
            shared_ctx.context().Unmap(&staging_tex, 0);
            shared_ctx.context().CopySubresourceRegion(
                &p010_tex,
                0,
                0,
                0,
                0,
                &staging_tex,
                0,
                None,
            );
        }

        let meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            range: VideoColorRange::Limited,
            transfer,
            bt2020_primaries: true,
            ..VideoColorMetadata::default()
        };

        // DirectArraySlice (cs_peak_array_main)
        let srvs = shared_ctx
            .create_direct_array_srvs(&p010_tex, 0, true)
            .unwrap();
        let direct = Arc::new(D3d11ZeroCopyFrame::from_direct_array_slice(
            &p010_tex,
            srvs,
            true,
            Arc::new(()),
            shared_ctx.device_generation(),
        ));
        let gpu_direct = Yuv420Frame::new_gpu(vis_w, vis_h, 10, 1, 1, true, direct);

        // CPU 参照実装（cs_peak と同一の 4x4 ストライド・R16_UNORM・量子化・EOTF）
        let sample_scale = gpu_direct.sample_scale();
        let mut cpu_max_quantized = 0_u32;
        for y in (0..vis_h).step_by(4) {
            for x in (0..vis_w).step_by(4) {
                let raw = y_plane[(y * tex_w + x) as usize];
                let luma = (f32::from(raw) / 65535.0_f32) * sample_scale;
                let q = (luma.clamp(0.0, 1.0) * 65535.0_f32 + 0.5_f32) as u32;
                cpu_max_quantized = cpu_max_quantized.max(q);
            }
        }
        let cpu_norm = (f64::from(cpu_max_quantized) / 65535.0).clamp(0.0, 1.0);
        let cpu_encoded = normalized_luma(cpu_norm, meta.range, 10);
        let cpu_expected = match transfer {
            HdrTransfer::Pq => pq_eotf_nits(cpu_encoded),
            HdrTransfer::Hlg => hlg_inverse_oetf(cpu_encoded) * 1000.0,
            HdrTransfer::Sdr => unreachable!(),
        };

        let gpu_direct_peak = renderer
            .measure_gpu_peak_nits(&gpu_direct, &meta)
            .expect("cs_peak_array_main の計測結果が得られること");
        assert_eq!(
            gpu_direct_peak.to_bits(),
            cpu_expected.to_bits(),
            "cs_peak_array_main が CPU 参照とビット完全一致すること (peak=({peak_x},{peak_y}) code={peak_10bit} transfer={transfer:?}): gpu={gpu_direct_peak}, cpu={cpu_expected}"
        );

        // RingSlot (cs_peak_main)
        let ring_frame = ring
            .copy_from_array_slice(&p010_tex, 0, vis_w, vis_h, true, &cancel)
            .unwrap()
            .expect("RingSlot を取得できること");
        let gpu_ring = Yuv420Frame::new_gpu(vis_w, vis_h, 10, 1, 1, true, ring_frame);
        let gpu_ring_peak = renderer
            .measure_gpu_peak_nits(&gpu_ring, &meta)
            .expect("cs_peak_main の計測結果が得られること");
        assert_eq!(
            gpu_ring_peak.to_bits(),
            cpu_expected.to_bits(),
            "cs_peak_main が CPU 参照とビット完全一致すること (peak=({peak_x},{peak_y}) code={peak_10bit} transfer={transfer:?}): gpu={gpu_ring_peak}, cpu={cpu_expected}"
        );
    }
}

#[cfg(windows)]
#[test]
fn i600_b1_ring_render_offscreen_drop_and_overwrite_with_distinct_color() {
    let _gpu_guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use ytb_player::render::D3d11ZeroCopyRing;

    let renderer = crate::shared_headless_renderer().unwrap();
    let shared_ctx = renderer.shared_device_context();
    if !supports_planar_format(shared_ctx.device(), DXGI_FORMAT_NV12) {
        return;
    }

    let (w, h) = (16_u32, 16_u32);
    let default_desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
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
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..default_desc
    };
    let mut src_tex = None;
    let mut staging_tex = None;
    // SAFETY: `shared_ctx.device()` は有効な `ID3D11Device` であり、両記述子は整合した NV12 寸法を持つ。
    unsafe {
        shared_ctx
            .device()
            .CreateTexture2D(&default_desc, None, Some(&mut src_tex))
            .unwrap();
        shared_ctx
            .device()
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
            .unwrap();
    }
    let src_tex = src_tex.unwrap();
    let staging_tex = staging_tex.unwrap();

    let mut ring = D3d11ZeroCopyRing::new(shared_ctx.clone());
    let cancel = AtomicBool::new(false);
    let opts = RenderColorOptions {
        metadata: VideoColorMetadata {
            color_space: YuvColorSpace::Bt709,
            range: VideoColorRange::Limited,
            transfer: HdrTransfer::Sdr,
            ..VideoColorMetadata::default()
        },
        ..RenderColorOptions::default()
    };

    // K=5 を 2 周以上（12 回）回し、描画直後に drop したスロットを別色で即時上書きしても色が混ざらないこと。
    for i in 0..12_u32 {
        let is_red = i.is_multiple_of(2);
        let (y_val, u_val, v_val) = if is_red {
            (63_u8, 102_u8, 240_u8)
        } else {
            (32_u8, 240_u8, 118_u8)
        };
        // SAFETY: `device_lock` 獲得下で `staging_tex` を `Map(WRITE)` し、Y/UV 境界内へ書き込んでコピーする。
        unsafe {
            let _lock = shared_ctx.device_lock().lock();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            shared_ctx
                .context()
                .Map(&staging_tex, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .unwrap();
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *mut u8;
            for row in 0..h as usize {
                std::slice::from_raw_parts_mut(base.add(row * pitch), w as usize).fill(y_val);
            }
            let uv_base = base.add(h as usize * pitch);
            for cy in 0..(h as usize / 2) {
                let row = std::slice::from_raw_parts_mut(uv_base.add(cy * pitch), w as usize);
                for pair in row.as_chunks_mut::<2>().0 {
                    pair[0] = u_val;
                    pair[1] = v_val;
                }
            }
            shared_ctx.context().Unmap(&staging_tex, 0);
            shared_ctx
                .context()
                .CopySubresourceRegion(&src_tex, 0, 0, 0, 0, &staging_tex, 0, None);
        }

        let gpu = ring
            .copy_from_array_slice(&src_tex, 0, w, h, false, &cancel)
            .unwrap()
            .expect("B-1 リングスロットを取得できること");
        let frame = Yuv420Frame::new_gpu(w, h, 8, 1, 1, false, gpu);
        let rgba = renderer
            .render_offscreen_with_options(&frame, &opts)
            .unwrap();
        drop(frame);

        let center = (((h / 2) * w) + (w / 2)) as usize * 4;
        let px = &rgba.pixels[center..center + 4];
        if is_red {
            assert!(
                px[0] > 180 && px[1] < 60 && px[2] < 60,
                "iter={i} で赤を保持すること: {px:?}"
            );
        } else {
            assert!(
                px[2] > 180 && px[0] < 60 && px[1] < 60,
                "iter={i} で青を保持すること: {px:?}"
            );
        }
    }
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
