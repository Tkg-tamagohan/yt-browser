use super::*;
use crate::hdr::select_hdr_surface;

#[test]
fn remove_surface_capability_prunes_failed_hdr_candidate_and_falls_back() {
    let mut caps = SurfaceCapabilitiesInfo {
        format_capabilities: vec![
            SurfaceFormatCapability {
                format: RenderTargetFormat::Bgra8Unorm,
                color_spaces: vec![SurfaceColorSpaceKind::Srgb],
            },
            SurfaceFormatCapability {
                format: RenderTargetFormat::Rgb10a2Unorm,
                color_spaces: vec![SurfaceColorSpaceKind::Srgb, SurfaceColorSpaceKind::Bt2100Pq],
            },
            SurfaceFormatCapability {
                format: RenderTargetFormat::Rgba16Float,
                color_spaces: vec![SurfaceColorSpaceKind::ExtendedSrgbLinear],
            },
        ],
    };
    let first = select_hdr_surface(&caps, HdrTransfer::Pq).expect("PQ 候補が選ばれること");
    assert_eq!(first.format, RenderTargetFormat::Rgb10a2Unorm);
    assert_eq!(first.color_space, SurfaceColorSpaceKind::Bt2100Pq);

    remove_surface_capability(&mut caps, first.format, first.color_space);
    let second =
        select_hdr_surface(&caps, HdrTransfer::Pq).expect("次候補 Rgba16Float へフォールバック");
    assert_eq!(second.format, RenderTargetFormat::Rgba16Float);
    assert_eq!(
        second.color_space,
        SurfaceColorSpaceKind::ExtendedSrgbLinear
    );

    remove_surface_capability(&mut caps, second.format, second.color_space);
    assert!(select_hdr_surface(&caps, HdrTransfer::Pq).is_none());
}

#[test]
fn viewport_covers_target_checks_right_and_bottom_edges_with_origin() {
    let full = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: 1920.0,
        Height: 1080.0,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    assert!(viewport_covers_target(&full, 1920, 1080));

    let shifted_left = D3D11_VIEWPORT {
        TopLeftX: -10.0,
        Width: 1920.0,
        ..full
    };
    assert!(!viewport_covers_target(&shifted_left, 1920, 1080));

    let letterboxed = D3D11_VIEWPORT {
        TopLeftY: 100.0,
        Height: 880.0,
        ..full
    };
    assert!(!viewport_covers_target(&letterboxed, 1920, 1080));
}

#[test]
fn hlg_color_space_is_not_mismapped_to_pq() {
    assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::Bt2100Hlg).is_none());
    assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::Bt2100Pq).is_some());
    assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::ExtendedSrgbLinear).is_some());
}

#[test]
fn warp_device_reports_is_warp_and_disables_zero_copy() {
    let renderer = GpuYuvRenderer::new_headless_warp().expect("WARP renderer");
    assert!(
        renderer.is_warp(),
        "inspect_device_adapter が WARP をソフトウェアアダプタとして検出すること"
    );
    assert!(
        !renderer.shared_device_context().supports_zero_copy(),
        "WARP デバイスではゼロコピーが無効化されること"
    );
}

#[test]
fn p12_move_001_monitor_change_guard_skips_same_or_null_and_preserves_pruned_hdr_caps() {
    // 同一 HMONITOR や null(0) への遷移は再プローブ不要（同モニター内ドラッグでの DXGI 再調査を抑止）
    assert!(!should_refresh_for_monitor_change(0x1001, 0x1001));
    assert!(!should_refresh_for_monitor_change(0x1001, 0));
    assert!(!should_refresh_for_monitor_change(0, 0));
    // 別 HMONITOR への遷移、および初期 0 から有効 HMONITOR への確定は再プローブ対象
    assert!(should_refresh_for_monitor_change(0x1001, 0x2002));
    assert!(should_refresh_for_monitor_change(0, 0x1001));

    // 同一モニター内で失敗済み HDR 候補を除外した後、HMONITOR 不変なら再プローブが抑止され除外状態が保たれる
    let mut caps = SurfaceCapabilitiesInfo {
        format_capabilities: vec![
            SurfaceFormatCapability {
                format: RenderTargetFormat::Bgra8Unorm,
                color_spaces: vec![SurfaceColorSpaceKind::Srgb],
            },
            SurfaceFormatCapability {
                format: RenderTargetFormat::Rgb10a2Unorm,
                color_spaces: vec![SurfaceColorSpaceKind::Bt2100Pq],
            },
        ],
    };
    remove_surface_capability(
        &mut caps,
        RenderTargetFormat::Rgb10a2Unorm,
        SurfaceColorSpaceKind::Bt2100Pq,
    );
    assert!(select_hdr_surface(&caps, HdrTransfer::Pq).is_none());
    let current_monitor = 0x1001isize;
    if should_refresh_for_monitor_change(current_monitor, current_monitor) {
        caps.format_capabilities.push(SurfaceFormatCapability {
            format: RenderTargetFormat::Rgb10a2Unorm,
            color_spaces: vec![SurfaceColorSpaceKind::Bt2100Pq],
        });
    }
    assert!(
        select_hdr_surface(&caps, HdrTransfer::Pq).is_none(),
        "同一モニター移動では失敗済み HDR 候補が復活しないこと"
    );
}

#[test]
fn p12_d3d_001_waitable_slot_try_acquire_avoids_double_wait_and_preserves_token_on_error() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{CreateSemaphoreW, ReleaseSemaphore};

    // SAFETY: テスト用無名セマフォ（初期値 1・最大値 1）の生成。直後に非 null 検証し、
    // テスト末尾で必ず 1 回 `CloseHandle` して解放する。
    let raw_sem = unsafe { CreateSemaphoreW(std::ptr::null(), 1, 1, std::ptr::null()) };
    assert!(!raw_sem.is_null(), "テスト用セマフォ作成に成功すること");
    let sem = HANDLE(raw_sem);
    let acquired = Cell::new(false);

    // 1) 初期カウント 1: 非ブロッキング取得が成功しトークン保持状態になる
    assert!(try_acquire_waitable_handle(sem, &acquired));
    assert!(acquired.get());

    // 2) 既に取得済みならセマフォが空でも二重待機せず即 true を返す
    assert!(try_acquire_waitable_handle(sem, &acquired));
    ensure_waitable_handle(sem, &acquired, 100);
    assert!(acquired.get());

    // 3) 描画失敗等で Present に到達しない場合、acquired は true のまま保持され次回も再利用できる
    assert!(try_acquire_waitable_handle(sem, &acquired));

    // 4) Present 直前にトークンを消費した後、GPU 完了前（カウント 0）は非ブロッキング取得が即 false
    acquired.set(false);
    assert!(!try_acquire_waitable_handle(sem, &acquired));
    assert!(!acquired.get());

    // 5) GPU 完了（セマフォ解放）後は再び取得成功する
    // SAFETY: `raw_sem` は直前に作成した有効なセマフォハンドル。
    let released = unsafe { ReleaseSemaphore(raw_sem, 1, std::ptr::null_mut()) };
    assert_ne!(released, 0, "セマフォ解放に成功すること");
    assert!(try_acquire_waitable_handle(sem, &acquired));
    assert!(acquired.get());

    // 6) 無効ハンドルは待機せず即 true を返す
    let invalid_acquired = Cell::new(false);
    assert!(try_acquire_waitable_handle(
        HANDLE::default(),
        &invalid_acquired
    ));
    assert!(!invalid_acquired.get());

    // SAFETY: テスト所有の有効なセマフォハンドルを終了時に 1 回だけ閉じる。
    unsafe {
        let _ = CloseHandle(sem);
    }
}

fn create_test_nv12_or_p010_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    is_10bit: bool,
) -> windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010;

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: if is_10bit {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `device` は有効なテスト用 D3D11 デバイス、`desc` は有効な NV12/P010 記述子であり、
    // 生成された COM テクスチャ所有権は `Option<ID3D11Texture2D>` が管理する。
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .expect("テスト用 NV12/P010 テクスチャ作成に成功すること");
    texture.expect("texture non-null")
}

#[test]
fn devlost_04_stale_gpu_frame_is_rejected_by_new_renderer_in_compat_draw_and_peak() {
    use crate::hdr::{VideoColorMetadata, VideoColorRange, YuvColorSpace};

    let renderer_old = GpuYuvRenderer::new_headless_warp().expect("old warp renderer");
    let renderer_new = GpuYuvRenderer::new_headless_warp().expect("new warp renderer");
    assert!(
        renderer_new.device_generation() > renderer_old.device_generation(),
        "新規描画器ごとにデバイス世代が単調増加すること"
    );

    let old_ctx = renderer_old.shared_device_context();
    let tex_nv12 = create_test_nv12_or_p010_texture(old_ctx.device(), 16, 16, false);
    let mut ring_old = D3d11ZeroCopyRing::new(old_ctx.clone());
    let cancel = AtomicBool::new(false);
    let gpu_nv12 = ring_old
        .copy_from_array_slice(&tex_nv12, 0, 16, 16, false, &cancel)
        .expect("旧デバイス上のリングコピーに成功すること")
        .expect("キャンセルされていないためフレームを返すこと");
    assert_eq!(
        gpu_nv12.device_generation(),
        renderer_old.device_generation()
    );

    let stale_sdr_frame = Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, gpu_nv12);
    let cpu_frame = Yuv420Frame::new_planar(
        16,
        16,
        8,
        1,
        1,
        false,
        vec![16; 256],
        vec![128; 64],
        vec![128; 64],
    );

    // 互換性検査: 旧デバイスには互換、新デバイスには非互換、CPU フレームは常に互換。
    assert!(renderer_old.is_frame_compatible(&stale_sdr_frame));
    assert!(!renderer_new.is_frame_compatible(&stale_sdr_frame));
    assert!(renderer_new.is_frame_compatible(&cpu_frame));

    // 新デバイスで旧 GPU フレームを描画しようとしても SRV をバインドせず StaleGpuFrame エラーで遮断する。
    let err = renderer_new
        .render_offscreen(&stale_sdr_frame)
        .expect_err("旧世代 GPU フレームは新デバイス描画で拒否されること");
    assert!(
        is_stale_gpu_frame_error(&err),
        "StaleGpuFrame エラー種別で返ること: {err}"
    );
    assert!(
        !err.to_string().contains('='),
        "エラー文字列に `=` を含めないこと: {err}"
    );

    // HDR 同期・非同期ピーク輝度計測でも旧世代 GPU フレームを先頭で遮断すること。
    let tex_p010 = create_test_nv12_or_p010_texture(old_ctx.device(), 16, 16, true);
    let mut ring_p010 = D3d11ZeroCopyRing::new(old_ctx);
    let gpu_p010 = ring_p010
        .copy_from_array_slice(&tex_p010, 0, 16, 16, true, &cancel)
        .expect("旧デバイス上の P010 リングコピーに成功すること")
        .expect("P010 フレームを返すこと");
    let stale_hdr_frame = Yuv420Frame::new_gpu(16, 16, 10, 1, 1, true, gpu_p010);
    let hdr_meta = VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        range: VideoColorRange::Limited,
        transfer: HdrTransfer::Pq,
        bt2020_primaries: true,
        ..VideoColorMetadata::default()
    };
    assert_eq!(
        renderer_new.measure_gpu_peak_nits(&stale_hdr_frame, &hdr_meta),
        None
    );
    assert_eq!(
        renderer_new.measure_gpu_peak_nits_async(&stale_hdr_frame, &hdr_meta, 1, (1, 1, 1), true),
        AsyncPeakMeasurement::default()
    );
}

#[test]
fn devlost_05_invalidate_device_unblocks_ring_waiter_without_cancel_and_blocks_srvs() {
    use std::sync::mpsc;
    use std::time::Duration;

    let renderer = Arc::new(GpuYuvRenderer::new_headless_warp().expect("warp renderer"));
    let shared_ctx = renderer.shared_device_context();
    let tex = create_test_nv12_or_p010_texture(shared_ctx.device(), 16, 16, false);
    let mut ring = D3d11ZeroCopyRing::new(shared_ctx.clone());
    let cancel = Arc::new(AtomicBool::new(false));

    // 全スロットを占有して次の copy_from_array_slice が Condvar 待機に入る状況を作る。
    let mut held_leases = Vec::with_capacity(zero_copy::ZERO_COPY_RING_SLOTS);
    for _ in 0..zero_copy::ZERO_COPY_RING_SLOTS {
        let frame = ring
            .copy_from_array_slice(&tex, 0, 16, 16, false, &cancel)
            .expect("リングスロット確保に成功すること")
            .expect("スロットフレームを返すこと");
        held_leases.push(frame);
    }

    let (done_tx, done_rx) = mpsc::channel();
    let cancel_worker = Arc::clone(&cancel);
    let tex_worker = tex.clone();
    let worker = std::thread::spawn(move || {
        let res = ring.copy_from_array_slice(&tex_worker, 0, 16, 16, false, &cancel_worker);
        let _ = done_tx.send(res.map(|opt| opt.is_some()));
    });

    // ワーカーが acquire_ring_slot の Condvar::wait に到達したことを決定論的に確定する。
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while shared_ctx.device_lock().ring_waiter_count() == 0
        && std::time::Instant::now() < wait_deadline
    {
        std::thread::yield_now();
    }
    assert_eq!(
        shared_ctx.device_lock().ring_waiter_count(),
        1,
        "ワーカーが B-1 リング待機へ入った状態で失効通知を送ること"
    );

    // cancel == false のまま invalidate_device() を呼ぶとデッドロックせず即脱出すること。
    assert!(!cancel.load(Ordering::Acquire));
    renderer.invalidate_device();

    let result = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("invalidate_device でリング待機ワーカーが 2 秒以内に脱出すること");
    assert!(
        result.is_err(),
        "cancel=false でのデバイス失効脱出は Err を返すこと: {result:?}"
    );
    worker.join().expect("worker join");
    drop(held_leases);

    // 失効後は create_direct_array_srvs も即 Err で拒否されること。
    assert!(shared_ctx.is_invalidated());
    assert!(renderer.is_device_lost());
    assert!(shared_ctx.create_direct_array_srvs(&tex, 0, false).is_err());
}
