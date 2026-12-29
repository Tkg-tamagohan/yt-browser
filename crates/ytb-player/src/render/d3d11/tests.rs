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

#[test]
fn d3d12_share_01_verify_luid_match_and_mismatch_fail_closed() {
    let luid_a = LUID {
        LowPart: 0x1234_5678,
        HighPart: 0x0000_0001,
    };
    let luid_b = LUID {
        LowPart: 0x1234_5679,
        HighPart: 0x0000_0001,
    };
    let luid_c = LUID {
        LowPart: 0x1234_5678,
        HighPart: 0x0000_0002,
    };
    assert!(d3d12_share::verify_d3d12_adapter_luid(luid_a, luid_a).is_ok());
    assert!(d3d12_share::verify_d3d12_adapter_luid(luid_a, luid_b).is_err());
    assert!(d3d12_share::verify_d3d12_adapter_luid(luid_a, luid_c).is_err());
}

#[test]
fn d3d12_share_02_rejects_warp_adapter_fail_closed() {
    let renderer = GpuYuvRenderer::new_headless_warp().expect("warp renderer");
    let shared_ctx = renderer.shared_device_context();
    assert!(
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
            .is_err(),
        "WARP アダプタでは D3D12 クロス API 共有を拒否してフェイルクローズすること"
    );
}

#[cfg(windows)]
fn create_test_d3d12_nv12_p010_source(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    width: u32,
    height: u32,
    array_size: u16,
    is_10bit: bool,
) -> windows::Win32::Graphics::Direct3D12::ID3D12Resource {
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12Resource, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN,
    };
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: array_size,
        MipLevels: 1,
        Format: if is_10bit {
            windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: テスト用 `device` は有効な `ID3D12Device` であり、生成リソースは `Option` が管理する。
    unsafe {
        device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
            .expect("D3D12 テスト用ソーステクスチャを作成できること");
    }
    resource.expect("D3D12 テスト用ソーステクスチャが非 null であること")
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn upload_nv12_solid_to_d3d12_slice(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    array_slice: u32,
    array_size: u32,
    width: u32,
    height: u32,
    y_val: u8,
    u_val: u8,
    v_val: u8,
) -> (windows::Win32::Graphics::Direct3D12::ID3D12Fence, u64) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Fence,
        ID3D12GraphicsCommandList, ID3D12Resource, D3D12_COMMAND_LIST_TYPE_COPY,
        D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_SUBRESOURCE_FOOTPRINT,
        D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let y_pitch = width.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let y_size = u64::from(y_pitch) * u64::from(height);
    let uv_offset = y_size.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
    let uv_pitch = width.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let uv_size = u64::from(uv_pitch) * u64::from(height / 2);
    let total_size = uv_offset + uv_size;

    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: total_size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut upload_buf: Option<ID3D12Resource> = None;
    // SAFETY: テスト用 `device` 上に UPLOAD ヒープバッファを生成し、`Option` が所有権を管理する。
    unsafe {
        device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
            .expect("upload buffer");
    }
    let upload_buf = upload_buf.unwrap();
    // SAFETY: `upload_buf` は `total_size` バイトの UPLOAD ヒープバッファであり、Map 成功範囲内のみ書き込んで Unmap する。
    unsafe {
        let mut ptr = std::ptr::null_mut();
        upload_buf.Map(0, None, Some(&mut ptr)).expect("map upload");
        let slice = std::slice::from_raw_parts_mut(ptr as *mut u8, total_size as usize);
        for row in 0..height as usize {
            let start = row * y_pitch as usize;
            slice[start..start + width as usize].fill(y_val);
        }
        for row in 0..(height / 2) as usize {
            let start = uv_offset as usize + row * uv_pitch as usize;
            for x in 0..(width / 2) as usize {
                slice[start + x * 2] = u_val;
                slice[start + x * 2 + 1] = v_val;
            }
        }
        upload_buf.Unmap(0, None);
    }

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_COPY,
        ..Default::default()
    };
    // SAFETY: テスト用 `device` 上で COPY キュー・アロケータ・コマンドリストを作成する。
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }.unwrap();
    // SAFETY: 同上、`COPY` 用アロケータを作成する。
    let alloc: ID3D12CommandAllocator =
        unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY) }.unwrap();
    // SAFETY: 同上、作成したアロケータで `COPY` 用コマンドリストを作成する。
    let list: ID3D12GraphicsCommandList =
        unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None) }.unwrap();

    let mut dst_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: array_slice,
        },
    };
    let mut src_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8_UNORM,
                    Width: width,
                    Height: height,
                    Depth: 1,
                    RowPitch: y_pitch,
                },
            },
        },
    };
    let mut dst_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: array_slice + array_size,
        },
    };
    let mut src_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: uv_offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8G8_UNORM,
                    Width: width / 2,
                    Height: height / 2,
                    Depth: 1,
                    RowPitch: uv_pitch,
                },
            },
        },
    };
    // SAFETY: `upload_buf` と `dst` は同一テスト `device` 上の有効リソース。コピー後に `ManuallyDrop::drop` で参照を解放して Close/実行する。
    unsafe {
        list.CopyTextureRegion(&dst_y, 0, 0, 0, &src_y, None);
        list.CopyTextureRegion(&dst_uv, 0, 0, 0, &src_uv, None);
        std::mem::ManuallyDrop::drop(&mut dst_y.pResource);
        std::mem::ManuallyDrop::drop(&mut src_y.pResource);
        std::mem::ManuallyDrop::drop(&mut dst_uv.pResource);
        std::mem::ManuallyDrop::drop(&mut src_uv.pResource);
        list.Close().unwrap();
        let base: ID3D12CommandList = list.cast().unwrap();
        queue.ExecuteCommandLists(&[Some(base)]);
    }
    // SAFETY: テスト用 `device` 上に非共有フェンスを作成してアップロード完了を通知する。
    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    // SAFETY: `queue` と `fence` は同一テスト `device` 上の有効な COM 参照。
    unsafe { queue.Signal(&fence, 1) }.unwrap();
    // SAFETY: 匿名イベントを作成し、直後の待機完了後に `CloseHandle` で解放する。
    let ev = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }.unwrap();
    // SAFETY: `fence` と `ev` は有効であり、有界タイムアウト（2 秒）で完了待ちしてハンドルを閉じる。
    unsafe {
        fence.SetEventOnCompletion(1, ev).unwrap();
        assert_eq!(WaitForSingleObject(ev, 2_000), WAIT_OBJECT_0);
        let _ = CloseHandle(ev);
    }
    (fence, 1)
}

#[test]
fn d3d12_share_03_nv12_round_trip_render_and_ring_wrap_around() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_03: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_03: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx.clone(), d3d12_ctx);
    // Texture2DArray (ArraySize=2) の slice=1 から可視寸法 16x16 をコピーし、
    // パディング付きテクスチャ配列の Y/UV プレーン両対応を検証する。
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 32, 32, 2, false);
    let cancel = AtomicBool::new(false);

    // K=5 を超える 8 フレームを連続コピー＆描画して双方向フェンス再利用を検証する。
    for i in 0..8u8 {
        let y_val = 20u8.saturating_add(i.saturating_mul(25));
        let (sync_fence, sync_val) = upload_nv12_solid_to_d3d12_slice(
            ring.d3d12_device(),
            &src,
            1,
            2,
            32,
            32,
            y_val,
            128,
            128,
        );
        let (gpu_frame, _copy_val) = ring
            .copy_from_d3d12_resource(&src, 1, Some(&sync_fence), sync_val, 16, 16, false, &cancel)
            .expect("D3D12 共有コピーが成功すること")
            .expect("キャンセルされていないためフレームを返すこと");
        let frame = Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, gpu_frame);
        assert!(frame.is_gpu_zero_copy());
        let rgba = renderer
            .render_offscreen(&frame)
            .expect("SharedD3d12Slot の D3D11 描画が成功すること");
        let px = rgba.pixels.as_slice();
        // BT.709 limited-range ニュートラルグレー (U=128, V=128) で R≈G≈B となり、輝度が単調増加すること。
        assert!(
            px[0].abs_diff(px[1]) <= 3 && px[1].abs_diff(px[2]) <= 3,
            "frame {i}: U/V=128 ではグレースケールであること: {:?}",
            &px[0..4]
        );
        if i == 0 {
            assert!(px[0] < 40, "低輝度フレームは暗く描画されること: {}", px[0]);
        } else if i == 7 {
            assert!(
                px[0] > 180,
                "高輝度フレームは明るく描画されること: {}",
                px[0]
            );
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn upload_p010_solid_to_d3d12_slice(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    array_slice: u32,
    array_size: u32,
    width: u32,
    height: u32,
    y10: u16,
    u10: u16,
    v10: u16,
) -> (windows::Win32::Graphics::Direct3D12::ID3D12Fence, u64) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Fence,
        ID3D12GraphicsCommandList, ID3D12Resource, D3D12_COMMAND_LIST_TYPE_COPY,
        D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_SUBRESOURCE_FOOTPRINT,
        D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    // P010 は 10bit 符号を 16bit 上位ビットへ詰める（下位 6bit は 0）。
    let y16 = (y10 & 0x03ff) << 6;
    let u16_val = (u10 & 0x03ff) << 6;
    let v16_val = (v10 & 0x03ff) << 6;

    let y_row_bytes = width * 2;
    let y_pitch = y_row_bytes.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let y_size = u64::from(y_pitch) * u64::from(height);
    let uv_offset = y_size.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
    let uv_row_bytes = (width / 2) * 4;
    let uv_pitch = uv_row_bytes.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let uv_size = u64::from(uv_pitch) * u64::from(height / 2);
    let total_size = uv_offset + uv_size;

    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: total_size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut upload_buf: Option<ID3D12Resource> = None;
    // SAFETY: テスト用 `device` 上に UPLOAD ヒープバッファを生成し、`Option` が所有権を管理する。
    unsafe {
        device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
            .expect("upload buffer");
    }
    let upload_buf = upload_buf.unwrap();
    // SAFETY: `upload_buf` は `total_size` バイトの UPLOAD ヒープバッファであり、Map 成功範囲内のみ書き込んで Unmap する。
    unsafe {
        let mut ptr = std::ptr::null_mut();
        upload_buf.Map(0, None, Some(&mut ptr)).expect("map upload");
        let slice = std::slice::from_raw_parts_mut(ptr as *mut u8, total_size as usize);
        let y_bytes = y16.to_le_bytes();
        let u_bytes = u16_val.to_le_bytes();
        let v_bytes = v16_val.to_le_bytes();
        for row in 0..height as usize {
            let start = row * y_pitch as usize;
            for x in 0..width as usize {
                slice[start + x * 2..start + x * 2 + 2].copy_from_slice(&y_bytes);
            }
        }
        for row in 0..(height / 2) as usize {
            let start = uv_offset as usize + row * uv_pitch as usize;
            for x in 0..(width / 2) as usize {
                slice[start + x * 4..start + x * 4 + 2].copy_from_slice(&u_bytes);
                slice[start + x * 4 + 2..start + x * 4 + 4].copy_from_slice(&v_bytes);
            }
        }
        upload_buf.Unmap(0, None);
    }

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_COPY,
        ..Default::default()
    };
    // SAFETY: テスト用 `device` 上で COPY キュー・アロケータ・コマンドリストを作成する。
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }.unwrap();
    // SAFETY: 同上、`COPY` 用アロケータを作成する。
    let alloc: ID3D12CommandAllocator =
        unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY) }.unwrap();
    // SAFETY: 同上、作成したアロケータで `COPY` 用コマンドリストを作成する。
    let list: ID3D12GraphicsCommandList =
        unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None) }.unwrap();

    let mut dst_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: array_slice,
        },
    };
    let mut src_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R16_UNORM,
                    Width: width,
                    Height: height,
                    Depth: 1,
                    RowPitch: y_pitch,
                },
            },
        },
    };
    let mut dst_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: array_slice + array_size,
        },
    };
    let mut src_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: uv_offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R16G16_UNORM,
                    Width: width / 2,
                    Height: height / 2,
                    Depth: 1,
                    RowPitch: uv_pitch,
                },
            },
        },
    };
    // SAFETY: `upload_buf` と `dst` は同一テスト `device` 上の有効リソース。コピー後に `ManuallyDrop::drop` で参照を解放して Close/実行する。
    unsafe {
        list.CopyTextureRegion(&dst_y, 0, 0, 0, &src_y, None);
        list.CopyTextureRegion(&dst_uv, 0, 0, 0, &src_uv, None);
        std::mem::ManuallyDrop::drop(&mut dst_y.pResource);
        std::mem::ManuallyDrop::drop(&mut src_y.pResource);
        std::mem::ManuallyDrop::drop(&mut dst_uv.pResource);
        std::mem::ManuallyDrop::drop(&mut src_uv.pResource);
        list.Close().unwrap();
        let base: ID3D12CommandList = list.cast().unwrap();
        queue.ExecuteCommandLists(&[Some(base)]);
    }
    // SAFETY: テスト用 `device` 上に非共有フェンスを作成してアップロード完了を通知する。
    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    // SAFETY: `queue` と `fence` は同一テスト `device` 上の有効な COM 参照。
    unsafe { queue.Signal(&fence, 1) }.unwrap();
    // SAFETY: 匿名イベントを作成し、直後の待機完了後に `CloseHandle` で解放する。
    let ev = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }.unwrap();
    // SAFETY: `fence` と `ev` は有効であり、有界タイムアウト（2 秒）で完了待ちしてハンドルを閉じる。
    unsafe {
        fence.SetEventOnCompletion(1, ev).unwrap();
        assert_eq!(WaitForSingleObject(ev, 2_000), WAIT_OBJECT_0);
        let _ = CloseHandle(ev);
    }
    (fence, 1)
}

#[test]
fn d3d12_share_04_p010_round_trip_and_peak_compute() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_04: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_04: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx.clone(), d3d12_ctx);
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, true);
    let y10 = 768u16;
    let u10 = 512u16;
    let v10 = 512u16;
    let (sync_fence, sync_val) =
        upload_p010_solid_to_d3d12_slice(ring.d3d12_device(), &src, 0, 1, 16, 16, y10, u10, v10);
    let cancel = AtomicBool::new(false);
    let (gpu_frame, _copy_val) = ring
        .copy_from_d3d12_resource(&src, 0, Some(&sync_fence), sync_val, 16, 16, true, &cancel)
        .expect("D3D12 P010 共有コピーが成功すること")
        .expect("フレームを返すこと");
    let frame = Yuv420Frame::new_gpu(16, 16, 10, 1, 1, true, gpu_frame);
    let rgba = renderer
        .render_offscreen(&frame)
        .expect("SharedD3d12Slot P010 描画が成功すること");
    let px = rgba.pixels.as_slice();
    // P010 limited-range ニュートラルグレー (U=512, V=512, Y=768) で R≈G≈B の高輝度グレーになること。
    assert!(
        px[0].abs_diff(px[1]) <= 3 && px[1].abs_diff(px[2]) <= 3,
        "P010 U/V=512 ではグレースケールであること: {:?}",
        &px[0..4]
    );
    assert!(
        px[0] > 180,
        "P010 Y=768 は高輝度で描画されること: {:?}",
        &px[0..4]
    );
    let hdr_meta = crate::hdr::VideoColorMetadata {
        transfer: HdrTransfer::Pq,
        ..crate::hdr::VideoColorMetadata::default()
    };
    let peak = renderer
        .measure_gpu_peak_nits(&frame, &hdr_meta)
        .expect("SharedD3d12Slot P010 の GPU ピーク輝度が計測できること");
    let y_norm = f64::from((y10 & 0x03ff) << 6) / 65535.0;
    let expected_encoded = crate::hdr::normalized_luma(y_norm, hdr_meta.range, 10);
    let expected_nits = crate::hdr::pq_eotf_nits(expected_encoded);
    assert!(
        peak.is_finite() && (peak - expected_nits).abs() / expected_nits < 0.02,
        "P010 PQ ピーク輝度が期待値と一致すること: peak={peak:.2}, expected={expected_nits:.2}"
    );
}

#[test]
fn d3d12_share_05_invalidate_device_unblocks_ring_waiter() {
    use std::sync::mpsc;
    use std::time::Duration;

    let renderer = Arc::new(GpuYuvRenderer::new_headless().expect("headless renderer"));
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_05: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_05: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx.clone(), d3d12_ctx);
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    let cancel = Arc::new(AtomicBool::new(false));

    let mut held = Vec::with_capacity(d3d12_share::D3D12_ZERO_COPY_RING_SLOTS);
    for _ in 0..d3d12_share::D3D12_ZERO_COPY_RING_SLOTS {
        let (frame, _) = ring
            .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
            .expect("D3D12 スロット確保")
            .expect("フレーム");
        held.push(frame);
    }

    let (done_tx, done_rx) = mpsc::channel();
    let cancel_worker = Arc::clone(&cancel);
    let src_worker = src.clone();
    let worker = std::thread::spawn(move || {
        let res =
            ring.copy_from_d3d12_resource(&src_worker, 0, None, 0, 16, 16, false, &cancel_worker);
        let _ = done_tx.send(res.map(|opt| opt.is_some()));
    });

    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while shared_ctx.device_lock().ring_waiter_count() == 0
        && std::time::Instant::now() < wait_deadline
    {
        std::thread::yield_now();
    }
    assert_eq!(shared_ctx.device_lock().ring_waiter_count(), 1);
    renderer.invalidate_device();

    let result = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("invalidate_device で D3D12 リング待機ワーカーが 2 秒以内に脱出すること");
    assert!(
        result.is_err(),
        "cancel=false でのデバイス失効脱出は Err を返すこと: {result:?}"
    );
    worker.join().expect("worker join");
    drop(held);
}

#[test]
fn d3d12_share_06_release_fence_monotonic_across_resolution_and_depth_switch() {
    use std::time::{Duration, Instant};

    fn wait_release_at_least(ring: &D3d12ZeroCopyRing, expected: u64) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let v = ring
                .completed_release_value()
                .expect("d3d11_to_d3d12_fence 読み取り");
            if v >= expected {
                return v;
            }
            assert!(
                Instant::now() < deadline,
                "d3d11_release_fence が期待値 {expected} に到達しません (現在値={v})"
            );
            std::thread::yield_now();
        }
    }

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_06: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_06: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx.clone(), d3d12_ctx);
    let cancel = AtomicBool::new(false);

    // 1. 16x16 NV12 で 2 フレーム描画し、リリースフェンスを >= 2 まで進める。
    let src_16 = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    for _ in 0..2 {
        let (gpu_frame, _) = ring
            .copy_from_d3d12_resource(&src_16, 0, None, 0, 16, 16, false, &cancel)
            .expect("16x16 NV12 共有コピー")
            .expect("フレーム");
        let frame = Yuv420Frame::new_gpu(16, 16, 8, 1, 1, false, gpu_frame);
        let _ = renderer
            .render_offscreen(&frame)
            .expect("16x16 NV12 描画成功");
    }
    let after_16 = wait_release_at_least(&ring, 2);

    // 2. 解像度切替 (32x32 NV12) で新プールが作成されてもフェンス値が巻き戻らないこと。
    let src_32 = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 32, 32, 1, false);
    let (gpu_frame, _) = ring
        .copy_from_d3d12_resource(&src_32, 0, None, 0, 32, 32, false, &cancel)
        .expect("32x32 NV12 共有コピー")
        .expect("フレーム");
    let frame = Yuv420Frame::new_gpu(32, 32, 8, 1, 1, false, gpu_frame);
    let _ = renderer
        .render_offscreen(&frame)
        .expect("32x32 NV12 描画成功");
    let after_32 = wait_release_at_least(&ring, after_16 + 1);
    assert!(after_32 > after_16);

    // 3. ビット深度切替 (16x16 P010) でもさらに単調増加すること。
    let src_p010 = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, true);
    let (gpu_frame, _) = ring
        .copy_from_d3d12_resource(&src_p010, 0, None, 0, 16, 16, true, &cancel)
        .expect("16x16 P010 共有コピー")
        .expect("フレーム");
    let frame = Yuv420Frame::new_gpu(16, 16, 10, 1, 1, true, gpu_frame);
    let _ = renderer
        .render_offscreen(&frame)
        .expect("16x16 P010 描画成功");
    let after_p010 = wait_release_at_least(&ring, after_32 + 1);
    assert!(after_p010 > after_32);
}

#[test]
fn d3d12_share_07_wait_failed_aborts_copy_and_pool_switch_without_blocking() {
    use std::time::{Duration, Instant};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_07: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_07: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let cancel = AtomicBool::new(false);

    // 1. 正常フレームを 1 回コピーして既存プールとコピーフェンス値を作成する。
    let src_16 = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    let (gpu_frame, copy_val) = ring
        .copy_from_d3d12_resource(&src_16, 0, None, 0, 16, 16, false, &cancel)
        .expect("16x16 NV12 共有コピー成功")
        .expect("フレーム");
    ring.wait_copy_value(copy_val, D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("初回コピー完了待機");
    drop(gpu_frame);

    // 2. ExecuteCommandLists 後の Signal 失敗と同じ状態（未シグナル値 + fence_wait_failed=true）を作る。
    let unsignaled_val = ring.simulate_unsignaled_signal_failure_for_test();
    assert!(ring.has_wait_failed());
    assert!(
        ring.completed_copy_value().expect("fence 読み取り") < unsignaled_val,
        "シミュレートしたフェンス値は実際に未シグナルであること"
    );

    // 3. 同一解像度の後続コピーと解像度切替（プール再作成）がいずれも 2 秒待機せず即座に Err となること。
    let started_same = Instant::now();
    let res_same = ring.copy_from_d3d12_resource(&src_16, 0, None, 0, 16, 16, false, &cancel);
    assert!(res_same.is_err());
    assert!(
        started_same.elapsed() < Duration::from_millis(500),
        "fence_wait_failed 後の後続コピーは 2 秒待機せず即失敗すること: {:?}",
        started_same.elapsed()
    );

    let src_32 = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 32, 32, 1, false);
    let started_switch = Instant::now();
    let res_switch = ring.copy_from_d3d12_resource(&src_32, 0, None, 0, 32, 32, false, &cancel);
    assert!(res_switch.is_err());
    assert!(
        started_switch.elapsed() < Duration::from_millis(500),
        "fence_wait_failed 後のプール切替は未シグナル値で 2 秒待機せず即失敗すること: {:?}",
        started_switch.elapsed()
    );

    // 4. fence_wait_failed == true 状態での wait_copy_value も 2 秒待機せず即座に Err を返すこと。
    let started_wait = Instant::now();
    let res_wait = ring.wait_copy_value(unsignaled_val, D3D12_FENCE_WAIT_TIMEOUT_MS);
    assert!(res_wait.is_err());
    assert!(
        started_wait.elapsed() < Duration::from_millis(500),
        "fence_wait_failed 後の wait_copy_value は 2 秒待機せず即失敗すること: {:?}",
        started_wait.elapsed()
    );
}

#[test]
fn d3d12_share_08_aborted_unsignaled_slot_skips_without_hang() {
    use std::time::{Duration, Instant};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_08: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_08: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let cancel = AtomicBool::new(false);

    // 正常 P010 コピーを 1 回行い、完了を待つ。
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, true);
    let (ok_gpu_frame, ok_copy_val) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, true, &cancel)
        .expect("P010 共有コピー成功")
        .expect("フレーム");
    ring.wait_copy_value(ok_copy_val, D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("初回コピー完了待機");

    // 未シグナルのコピーフェンス値と aborted=true をシミュレートする。
    let unsignaled_val = ring.simulate_unsignaled_signal_failure_for_test();
    assert!(ring.has_wait_failed());
    assert!(
        ring.completed_copy_value().expect("fence 読み取り") < unsignaled_val,
        "シミュレートしたフェンス値は未シグナルであること"
    );

    // 既に完了済みのフレームは aborted=true でも互換のまま維持される。
    let ok_frame = Yuv420Frame::new_gpu(
        16,
        16,
        10,
        1,
        1,
        true,
        Arc::clone(&ok_gpu_frame) as Arc<dyn crate::model::GpuVideoFrameHandle>,
    );
    assert!(
        renderer.is_frame_compatible(&ok_frame),
        "完了済み copy_fence_value を持つフレームは互換であること"
    );

    // 未シグナル copy_fence_value を持つ SharedD3d12Slot を構築する。
    let aborted_gpu_frame =
        Arc::new(ok_gpu_frame.clone_with_copy_fence_value_for_test(unsignaled_val));
    let aborted_frame = Yuv420Frame::new_gpu(16, 16, 10, 1, 1, true, aborted_gpu_frame);

    assert!(
        !renderer.is_frame_compatible(&aborted_frame),
        "アボート済みかつ未シグナルの SharedD3d12Slot は非互換であること"
    );

    let started_render = Instant::now();
    let render_res = renderer.render_offscreen(&aborted_frame);
    assert!(
        started_render.elapsed() < Duration::from_millis(500),
        "render_offscreen が未シグナルフェンスでハングしないこと: {:?}",
        started_render.elapsed()
    );
    match render_res {
        Err(YtbError::Render(msg)) => assert!(
            msg.starts_with(super::STALE_GPU_FRAME_ERROR_PREFIX),
            "STALE_GPU_FRAME_ERROR_PREFIX で始まること: {msg}"
        ),
        other => panic!("期待した stale skip エラーではありません: {other:?}"),
    }

    let hdr_meta = crate::hdr::VideoColorMetadata {
        transfer: HdrTransfer::Pq,
        ..crate::hdr::VideoColorMetadata::default()
    };
    let started_peak = Instant::now();
    let peak_res = renderer.measure_gpu_peak_nits(&aborted_frame, &hdr_meta);
    assert!(
        started_peak.elapsed() < Duration::from_millis(500),
        "measure_gpu_peak_nits が未シグナルフェンスでハングしないこと: {:?}",
        started_peak.elapsed()
    );
    assert!(
        peak_res.is_none(),
        "アボート済み未シグナルフレームのピーク輝度計測は None を返すこと"
    );

    let started_async_peak = Instant::now();
    let async_peak =
        renderer.measure_gpu_peak_nits_async(&aborted_frame, &hdr_meta, 1, (1, 1, 1), true);
    assert!(
        started_async_peak.elapsed() < Duration::from_millis(500),
        "measure_gpu_peak_nits_async が未シグナルフェンスでハングしないこと: {:?}",
        started_async_peak.elapsed()
    );
    assert!(async_peak.exact_for_frame.is_none());
}

#[test]
fn d3d12_share_09_invalid_visible_dimensions_fail_closed() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_09: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_09: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    let cancel = AtomicBool::new(false);

    for (vis_w, vis_h, label) in [
        (0, 16, "visible_width=0"),
        (16, 0, "visible_height=0"),
        (u32::MAX, 16, "visible_width=u32::MAX"),
        (16, u32::MAX, "visible_height=u32::MAX"),
        (32, 16, "visible_width > src_desc.Width"),
        (16, 32, "visible_height > src_desc.Height"),
        (17, 16, "aligned visible_width > src_desc.Width"),
        (16, 17, "aligned visible_height > src_desc.Height"),
    ] {
        let res = ring.copy_from_d3d12_resource(&src, 0, None, 0, vis_w, vis_h, false, &cancel);
        assert!(
            res.is_err(),
            "{label} ({vis_w}x{vis_h}) は切り詰めず Err で拒否すること: {res:?}"
        );
    }

    // 拒否後にフェイルクローズフラグが誤って立っていないこと、正常寸法コピーが成功すること。
    assert!(!ring.has_wait_failed());
    let ok = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("正常寸法コピー成功")
        .expect("フレーム");
    ring.wait_copy_value(ok.1, D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("コピー完了待機");
}

#[test]
fn d3d12_share_10_wait_fence_spurious_wakeup_no_duplicate_signal() {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, D3D12_FENCE_FLAG_NONE};
    use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_10: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_10: D3D12 cross-API init unavailable");
        return;
    };

    // SAFETY: テスト用 `ID3D12Device` 上に初期値 0 のフェンスと自動リセットイベントを作成する。
    let fence: ID3D12Fence = unsafe {
        d3d12_ctx
            .d3d12_device()
            .CreateFence(0, D3D12_FENCE_FLAG_NONE)
    }
    .expect("CreateFence");
    // SAFETY: 既定属性の匿名自動リセットイベントを作成する（テスト末尾で `CloseHandle` により解放）。
    let event =
        unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }.expect("event");
    let fence_for_thread = fence.clone();
    // timeout_ms=0 は未到達フェンスで即座に Err を返し、イベントへ不要な登録を残さないこと。
    let started_zero = Instant::now();
    let zero_res = d3d12_share::wait_fence_event_bounded_for_test(&fence, 2, event, 0);
    assert!(zero_res.is_err());
    assert!(
        started_zero.elapsed() < Duration::from_millis(100),
        "timeout_ms=0 は即座にタイムアウト Err を返すこと: {:?}",
        started_zero.elapsed()
    );

    // 擬似起床（過去イベントの遅延到着）を再現するため先にイベントをシグナル状態にする。
    // SAFETY: 直前で作成した有効なイベントハンドル。
    unsafe { SetEvent(event) }.expect("SetEvent");

    let signaller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        // SAFETY: フェンスは有効。
        unsafe { fence_for_thread.Signal(2) }.expect("Signal(2)");
    });

    let started = Instant::now();
    let res = d3d12_share::wait_fence_event_bounded_for_test(&fence, 2, event, 500);
    signaller.join().expect("signaller join");
    let elapsed = started.elapsed();

    assert!(
        res.is_ok(),
        "擬似起床後も target=2 到達まで待機して Ok を返すこと: {res:?}"
    );
    // SAFETY: フェンスは有効。
    let completed = unsafe { fence.GetCompletedValue() };
    assert!(
        completed >= 2,
        "Ok 返却時は必ず GetCompletedValue() >= target_value であること: completed={completed}"
    );
    assert!(
        elapsed >= Duration::from_millis(25),
        "擬似起床で早期 return していないこと: {elapsed:?}"
    );

    // 擬似起床後の再待機で SetEventOnCompletion を二重登録すると、
    // 到達後に余分なシグナルが自動リセットイベントへ残留する。
    // SAFETY: イベントは有効。
    let leftover = unsafe { WaitForSingleObject(event, 30) };
    // SAFETY: テスト用イベントハンドルを必ず解放する。
    unsafe {
        let _ = CloseHandle(event);
    }
    assert_eq!(
        leftover, WAIT_TIMEOUT,
        "wait_fence_event_bounded 完了後に余分なシグナルがイベントへ残留しないこと (got={:?}, WAIT_OBJECT_0={:?})",
        leftover, WAIT_OBJECT_0
    );
}

#[test]
fn d3d12_share_11_free_indices_fifo_order() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_11: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_11: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    let cancel = AtomicBool::new(false);

    let (f0, v0) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 0")
        .expect("frame 0");
    let (f1, v1) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 1")
        .expect("frame 1");
    let (f2, v2) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 2")
        .expect("frame 2");
    assert_eq!(
        [
            f0.slot_index_for_test(),
            f1.slot_index_for_test(),
            f2.slot_index_for_test()
        ],
        [0, 1, 2],
        "初期 free_indices は FIFO (0, 1, 2) で取得されること"
    );
    ring.wait_copy_value(v0.max(v1).max(v2), D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("initial copies completed");
    drop(f0);
    drop(f1);
    drop(f2);

    let (f3, v3) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 3")
        .expect("frame 3");
    let (f4, v4) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 4")
        .expect("frame 4");
    let (f5, v5) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("copy 5")
        .expect("frame 5");
    assert_eq!(
        [
            f3.slot_index_for_test(),
            f4.slot_index_for_test(),
            f5.slot_index_for_test()
        ],
        [3, 4, 0],
        "返却後は LIFO (2, 1, 0) ではなく FIFO (3, 4, 0) で再利用されること"
    );
    ring.wait_copy_value(v3.max(v4).max(v5), D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("follow-up copies completed");
}

#[test]
fn d3d12_share_14_fence_timeout_diag_captures_caller_fences_and_removed_reason() {
    use std::sync::{Arc, Mutex};
    use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, D3D12_FENCE_FLAG_NONE};

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_14: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_14: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let cancel = AtomicBool::new(false);
    // SAFETY: `d3d12_device()` は有効。初期値 11 のフェンスを生成し、`copy_queue.Wait` が即時通過するようにする。
    let src_fence: ID3D12Fence =
        unsafe { ring.d3d12_device().CreateFence(11, D3D12_FENCE_FLAG_NONE) }
            .expect("create src_sync_fence");
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 16, 16, 1, false);
    let (_frame_a, copy_val_a) = ring
        .copy_from_d3d12_resource(&src, 0, Some(&src_fence), 7, 16, 16, false, &cancel)
        .expect("slot A copy with src fence=7")
        .expect("frame A");
    let (_frame_b, copy_val_b) = ring
        .copy_from_d3d12_resource(&src, 0, Some(&src_fence), 11, 16, 16, false, &cancel)
        .expect("slot B copy with src fence=11")
        .expect("frame B");
    let (_frame_c, copy_val_c) = ring
        .copy_from_d3d12_resource(&src, 0, None, 0, 16, 16, false, &cancel)
        .expect("slot C copy without src fence")
        .expect("frame C");
    ring.wait_copy_value(copy_val_c, D3D12_FENCE_WAIT_TIMEOUT_MS)
        .expect("copy completed");

    // 正常完了経路では on_timeout_src クロージャを呼ばず COM AddRef/Release を発生させない。
    let lazy_called = AtomicBool::new(false);
    ring.wait_copy_value_with_diag_lazy(
        "hwdec::retire_completed_sources",
        copy_val_c,
        D3D12_FENCE_WAIT_TIMEOUT_MS,
        || {
            lazy_called.store(true, Ordering::Release);
            (Some(src_fence.clone()), Some(99))
        },
    )
    .expect("completed copy should succeed without invoking timeout diag callback");
    assert!(!lazy_called.load(Ordering::Acquire));

    // 複数フレーム in-flight 後に各コピー値へ紐づく src_sync_target が他スロットで上書きされないこと。
    let diag_a = ring.collect_fence_timeout_diag_for_test(
        "d3d12_share::submit_copy_slot_reuse",
        copy_val_a,
        10,
        None,
        None,
    );
    assert_eq!(diag_a.caller, "d3d12_share::submit_copy_slot_reuse");
    assert_eq!(diag_a.src_sync_target, Some(7));
    assert_eq!(diag_a.src_sync_completed, None);

    let diag_b = ring.collect_fence_timeout_diag_for_test(
        "d3d12_share::submit_copy_slot_reuse",
        copy_val_b,
        10,
        None,
        None,
    );
    assert_eq!(diag_b.src_sync_target, Some(11));
    assert_eq!(diag_b.src_sync_completed, None);

    let diag_c = ring.collect_fence_timeout_diag_for_test(
        "d3d12_share::submit_copy_slot_reuse",
        copy_val_c,
        10,
        None,
        None,
    );
    assert_eq!(diag_c.src_sync_target, None);
    assert_eq!(diag_c.src_sync_completed, None);

    let live_diag = ring.collect_fence_timeout_diag_for_test(
        "hwdec::retire_completed_sources",
        99,
        10,
        Some(&src_fence),
        Some(7),
    );
    assert_eq!(live_diag.caller, "hwdec::retire_completed_sources");
    assert_eq!(live_diag.timeout_ms, 10);
    assert_eq!(live_diag.d3d12_to_d3d11_target, 99);
    assert!(live_diag.d3d12_to_d3d11_completed < 99);
    assert_eq!(live_diag.d3d12_last_signaled, copy_val_c);
    assert_eq!(live_diag.src_sync_target, Some(7));
    assert_eq!(live_diag.src_sync_completed, Some(11));
    assert_eq!(live_diag.d3d12_device_removed_hr, 0);

    // 実際にタイムアウトすると Err / has_wait_failed を立て、tracing::warn! へ構造化フィールドを出力する。
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer_buf = SharedBuf(Arc::clone(&output));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer_buf.clone())
        .finish();
    let res = tracing::subscriber::with_default(subscriber, || {
        ring.wait_copy_value_with_diag("test::timeout", 999, 5, Some(&src_fence), Some(7))
    });
    assert!(res.is_err());
    assert!(ring.has_wait_failed());
    let log_text = String::from_utf8(output.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .expect("utf8 log");
    for expected in [
        "caller=\"test::timeout\"",
        "timeout_ms=5",
        "d3d12_to_d3d11_target=999",
        "d3d12_to_d3d11_completed=",
        &format!("d3d12_last_signaled={copy_val_c}"),
        "d3d11_to_d3d12_target=",
        "d3d11_to_d3d12_completed=",
        "src_sync_target=Some(7)",
        "src_sync_completed=Some(11)",
        "d3d12_device_removed_hr=0x00000000",
    ] {
        assert!(
            log_text.contains(expected),
            "tracing::warn! 出力に `{expected}` が含まれること: {log_text}"
        );
    }
}

#[cfg(windows)]
fn test_transition_barrier(
    resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    subresource: u32,
    state_before: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
    state_after: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
) -> windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_FLAG_NONE,
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_TRANSITION_BARRIER,
    };
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
                Subresource: subresource,
                StateBefore: state_before,
                StateAfter: state_after,
            }),
        },
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn upload_quadrants_via_direct_queue(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    array_slice: u32,
    array_size: u32,
    tex_width: u32,
    tex_height: u32,
    y_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    uv_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    y_pitch: u32,
    uv_offset: u64,
    uv_pitch: u32,
    upload_buf: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) -> (windows::Win32::Graphics::Direct3D12::ID3D12Fence, u64) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Fence,
        ID3D12GraphicsCommandList, D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC,
        D3D12_FENCE_FLAG_NONE, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_DEST, D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION,
        D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let dst_y_sub = array_slice;
    let dst_uv_sub = array_slice + array_size;

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: テスト用 `device` 上で DIRECT キュー・アロケータ・コマンドリストを作成する。
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }.unwrap();
    // SAFETY: 同上、`DIRECT` 用アロケータを作成する。
    let alloc: ID3D12CommandAllocator =
        unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.unwrap();
    // SAFETY: 同上、作成したアロケータで `DIRECT` 用コマンドリストを作成する。
    let list: ID3D12GraphicsCommandList =
        unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .unwrap();

    let mut pre_barriers = [
        test_transition_barrier(
            dst,
            dst_y_sub,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ),
        test_transition_barrier(
            dst,
            dst_uv_sub,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ),
    ];
    let mut post_barriers = [
        test_transition_barrier(
            dst,
            dst_y_sub,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        ),
        test_transition_barrier(
            dst,
            dst_uv_sub,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        ),
    ];
    let mut dst_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: dst_y_sub,
        },
    };
    let mut src_y = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: y_format,
                    Width: tex_width,
                    Height: tex_height,
                    Depth: 1,
                    RowPitch: y_pitch,
                },
            },
        },
    };
    let mut dst_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: dst_uv_sub,
        },
    };
    let mut src_uv = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(upload_buf.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: uv_offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: uv_format,
                    Width: tex_width / 2,
                    Height: tex_height / 2,
                    Depth: 1,
                    RowPitch: uv_pitch,
                },
            },
        },
    };
    // SAFETY: `upload_buf` と `dst` は同一テスト `device` 上の有効リソース。
    // `DIRECT` キューで対象 2 サブリソースを `COMMON -> COPY_DEST -> COMMON` へ明示遷移し、
    // 記録後に全 `ManuallyDrop` 参照を 1 回ずつ解放して Close・実行する。
    unsafe {
        list.ResourceBarrier(&pre_barriers);
        list.CopyTextureRegion(&dst_y, 0, 0, 0, &src_y, None);
        list.CopyTextureRegion(&dst_uv, 0, 0, 0, &src_uv, None);
        list.ResourceBarrier(&post_barriers);
        for barrier in pre_barriers.iter_mut().chain(post_barriers.iter_mut()) {
            debug_assert_eq!(barrier.Type, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION);
            std::mem::ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
        }
        std::mem::ManuallyDrop::drop(&mut dst_y.pResource);
        std::mem::ManuallyDrop::drop(&mut src_y.pResource);
        std::mem::ManuallyDrop::drop(&mut dst_uv.pResource);
        std::mem::ManuallyDrop::drop(&mut src_uv.pResource);
        list.Close().unwrap();
        let base: ID3D12CommandList = list.cast().unwrap();
        queue.ExecuteCommandLists(&[Some(base)]);
    }
    // SAFETY: テスト用 `device` 上に非共有フェンスを作成してアップロード完了を通知する。
    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    // SAFETY: `queue` と `fence` は同一テスト `device` 上の有効な COM 参照。
    unsafe { queue.Signal(&fence, 1) }.unwrap();
    // SAFETY: 匿名イベントを作成し、直後の待機完了後に `CloseHandle` で解放する。
    let ev = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }.unwrap();
    // SAFETY: `fence` と `ev` は有効であり、有界タイムアウト（2 秒）で完了待ちしてハンドルを閉じる。
    unsafe {
        fence.SetEventOnCompletion(1, ev).unwrap();
        assert_eq!(WaitForSingleObject(ev, 2_000), WAIT_OBJECT_0);
        let _ = CloseHandle(ev);
    }
    (fence, 1)
}

#[cfg(windows)]
fn create_test_upload_buffer(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    total_size: u64,
) -> windows::Win32::Graphics::Direct3D12::ID3D12Resource {
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12Resource, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    };
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: total_size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut upload_buf: Option<ID3D12Resource> = None;
    // SAFETY: テスト用 `device` 上に UPLOAD ヒープバッファを生成し、`Option` が所有権を管理する。
    unsafe {
        device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
            .expect("upload buffer");
    }
    upload_buf.expect("upload buffer non-null")
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn upload_nv12_quadrants_to_d3d12_slice(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    array_slice: u32,
    array_size: u32,
    tex_width: u32,
    tex_height: u32,
    visible_width: u32,
    visible_height: u32,
    quadrants: [[u8; 3]; 4],
) -> (windows::Win32::Graphics::Direct3D12::ID3D12Fence, u64) {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM};

    let y_pitch = tex_width.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let y_size = u64::from(y_pitch) * u64::from(tex_height);
    let uv_offset = y_size.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
    let uv_pitch = tex_width.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let uv_size = u64::from(uv_pitch) * u64::from(tex_height / 2);
    let total_size = uv_offset + uv_size;
    let upload_buf = create_test_upload_buffer(device, total_size);

    let half_w = ((visible_width / 2) & !1) as usize;
    let half_h = ((visible_height / 2) & !1) as usize;
    let vis_w = visible_width as usize;
    let vis_h = visible_height as usize;

    // SAFETY: `upload_buf` は `total_size` バイトの UPLOAD ヒープバッファであり、Map 範囲内のみ書き込んで Unmap する。
    unsafe {
        let mut ptr = std::ptr::null_mut();
        upload_buf.Map(0, None, Some(&mut ptr)).expect("map upload");
        let slice = std::slice::from_raw_parts_mut(ptr as *mut u8, total_size as usize);
        for row in 0..tex_height as usize {
            let start = row * y_pitch as usize;
            for x in 0..tex_width as usize {
                let y_val = if x >= vis_w || row >= vis_h {
                    16
                } else {
                    let q = usize::from(row >= half_h) * 2 + usize::from(x >= half_w);
                    quadrants[q][0]
                };
                slice[start + x] = y_val;
            }
        }
        let uv_half_w = half_w / 2;
        let uv_half_h = half_h / 2;
        let uv_vis_w = vis_w / 2;
        let uv_vis_h = vis_h / 2;
        for row in 0..(tex_height / 2) as usize {
            let start = uv_offset as usize + row * uv_pitch as usize;
            for x in 0..(tex_width / 2) as usize {
                let [_, u_val, v_val] = if x >= uv_vis_w || row >= uv_vis_h {
                    [16, 128, 128]
                } else {
                    let q = usize::from(row >= uv_half_h) * 2 + usize::from(x >= uv_half_w);
                    quadrants[q]
                };
                slice[start + x * 2] = u_val;
                slice[start + x * 2 + 1] = v_val;
            }
        }
        upload_buf.Unmap(0, None);
    }

    upload_quadrants_via_direct_queue(
        device,
        dst,
        array_slice,
        array_size,
        tex_width,
        tex_height,
        DXGI_FORMAT_R8_UNORM,
        DXGI_FORMAT_R8G8_UNORM,
        y_pitch,
        uv_offset,
        uv_pitch,
        &upload_buf,
    )
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn upload_p010_quadrants_to_d3d12_slice(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    array_slice: u32,
    array_size: u32,
    tex_width: u32,
    tex_height: u32,
    visible_width: u32,
    visible_height: u32,
    quadrants: [[u16; 3]; 4],
) -> (windows::Win32::Graphics::Direct3D12::ID3D12Fence, u64) {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM};

    let y_row_bytes = tex_width * 2;
    let y_pitch = y_row_bytes.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let y_size = u64::from(y_pitch) * u64::from(tex_height);
    let uv_offset = y_size.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
    let uv_row_bytes = (tex_width / 2) * 4;
    let uv_pitch = uv_row_bytes.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let uv_size = u64::from(uv_pitch) * u64::from(tex_height / 2);
    let total_size = uv_offset + uv_size;
    let upload_buf = create_test_upload_buffer(device, total_size);

    let half_w = ((visible_width / 2) & !1) as usize;
    let half_h = ((visible_height / 2) & !1) as usize;
    let vis_w = visible_width as usize;
    let vis_h = visible_height as usize;

    // SAFETY: `upload_buf` は `total_size` バイトの UPLOAD ヒープバッファであり、Map 範囲内のみ書き込んで Unmap する。
    unsafe {
        let mut ptr = std::ptr::null_mut();
        upload_buf.Map(0, None, Some(&mut ptr)).expect("map upload");
        let slice = std::slice::from_raw_parts_mut(ptr as *mut u8, total_size as usize);
        for row in 0..tex_height as usize {
            let start = row * y_pitch as usize;
            for x in 0..tex_width as usize {
                let y10 = if x >= vis_w || row >= vis_h {
                    64
                } else {
                    let q = usize::from(row >= half_h) * 2 + usize::from(x >= half_w);
                    quadrants[q][0]
                };
                let y_bytes = ((y10 & 0x03ff) << 6).to_le_bytes();
                slice[start + x * 2..start + x * 2 + 2].copy_from_slice(&y_bytes);
            }
        }
        let uv_half_w = half_w / 2;
        let uv_half_h = half_h / 2;
        let uv_vis_w = vis_w / 2;
        let uv_vis_h = vis_h / 2;
        for row in 0..(tex_height / 2) as usize {
            let start = uv_offset as usize + row * uv_pitch as usize;
            for x in 0..(tex_width / 2) as usize {
                let [_, u10, v10] = if x >= uv_vis_w || row >= uv_vis_h {
                    [64, 512, 512]
                } else {
                    let q = usize::from(row >= uv_half_h) * 2 + usize::from(x >= uv_half_w);
                    quadrants[q]
                };
                let u_bytes = ((u10 & 0x03ff) << 6).to_le_bytes();
                let v_bytes = ((v10 & 0x03ff) << 6).to_le_bytes();
                slice[start + x * 4..start + x * 4 + 2].copy_from_slice(&u_bytes);
                slice[start + x * 4 + 2..start + x * 4 + 4].copy_from_slice(&v_bytes);
            }
        }
        upload_buf.Unmap(0, None);
    }

    upload_quadrants_via_direct_queue(
        device,
        dst,
        array_slice,
        array_size,
        tex_width,
        tex_height,
        DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_UNORM,
        y_pitch,
        uv_offset,
        uv_pitch,
        &upload_buf,
    )
}

#[cfg(windows)]
fn assert_quadrant_colors(
    label: &str,
    rgba: &crate::render::RgbaFrame,
    expected: [[u8; 3]; 4],
    tolerance: u8,
) {
    let w = rgba.width as usize;
    let h = rgba.height as usize;
    let half_w = (w / 2) & !1;
    let half_h = (h / 2) & !1;
    let margin = 4usize;
    let px = rgba.pixels.as_slice();
    assert_eq!(
        px.len(),
        w * h * 4,
        "{label}: RGBA バッファ長が寸法と一致すること"
    );

    let mut bad_count = 0usize;
    let mut first_bad: Option<String> = None;
    let mut checked = [0usize; 4];

    for y in 0..h {
        let q_row = if y + margin < half_h && y >= margin {
            0
        } else if y >= half_h + margin && y + margin < h {
            1
        } else {
            continue;
        };
        for x in 0..w {
            let q_col = if x + margin < half_w && x >= margin {
                0
            } else if x >= half_w + margin && x + margin < w {
                1
            } else {
                continue;
            };
            let q = q_row * 2 + q_col;
            checked[q] += 1;
            let idx = (y * w + x) * 4;
            let got = [px[idx], px[idx + 1], px[idx + 2]];
            let exp = expected[q];
            if got[0].abs_diff(exp[0]) > tolerance
                || got[1].abs_diff(exp[1]) > tolerance
                || got[2].abs_diff(exp[2]) > tolerance
            {
                bad_count += 1;
                if first_bad.is_none() {
                    first_bad = Some(format!("q={q} ({x},{y}) got={got:?} exp={exp:?}"));
                }
            }
        }
    }
    assert!(
        checked.iter().all(|&n| n > 0),
        "{label}: 全 4 象限が検証対象に含まれること: checked={checked:?}"
    );
    assert_eq!(
        bad_count, 0,
        "{label}: UV プレーン異常を検出 bad_count={bad_count}, first_bad={first_bad:?}"
    );
}

#[test]
fn d3d12_share_12_nv12_1080p_quadrants_preserve_chroma_plane() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_12: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_12: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    // UV 行バイト幅 = 1920（256 非倍数）かつパディング付き Texture2DArray (ArraySize=2, slice=1)。
    // BT.601 limited-range の高彩度 4 色: TL=赤, TR=緑, BL=青, BR=黄。
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 1920, 1088, 2, false);
    let quadrants_yuv = [
        [81, 90, 240],  // 赤
        [145, 54, 34],  // 緑
        [41, 240, 110], // 青
        [210, 16, 146], // 黄
    ];
    let expected_rgb = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
    let (sync_fence, sync_val) = upload_nv12_quadrants_to_d3d12_slice(
        ring.d3d12_device(),
        &src,
        1,
        2,
        1920,
        1088,
        1920,
        1080,
        quadrants_yuv,
    );
    let cancel = AtomicBool::new(false);
    let (gpu_frame, _copy_val) = ring
        .copy_from_d3d12_resource(
            &src,
            1,
            Some(&sync_fence),
            sync_val,
            1920,
            1080,
            false,
            &cancel,
        )
        .expect("D3D12 1080p NV12 共有コピーが成功すること")
        .expect("フレームを返すこと");
    let frame = Yuv420Frame::new_gpu(1920, 1080, 8, 1, 1, false, gpu_frame);
    let rgba = renderer
        .render_offscreen(&frame)
        .expect("1080p NV12 4 象限描画が成功すること");
    assert_quadrant_colors("d3d12_share_12 (1920x1080 NV12)", &rgba, expected_rgb, 16);
}

#[test]
fn d3d12_share_13_p010_480p_quadrants_preserve_chroma_plane() {
    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_share_13: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_share_13: D3D12 cross-API init unavailable");
        return;
    };
    let mut ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    // P010 854x480（可視 UV 行バイト幅 = 1708、256 非倍数）かつパディング付きソース 896x512。
    // BT.601 limited-range の高彩度 4 色: TL=赤, TR=緑, BL=青, BR=黄。
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 896, 512, 1, true);
    let quadrants_yuv = [
        [324, 360, 960], // 赤
        [580, 216, 136], // 緑
        [164, 960, 440], // 青
        [840, 64, 584],  // 黄
    ];
    let expected_rgb = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
    let (sync_fence, sync_val) = upload_p010_quadrants_to_d3d12_slice(
        ring.d3d12_device(),
        &src,
        0,
        1,
        896,
        512,
        854,
        480,
        quadrants_yuv,
    );
    let cancel = AtomicBool::new(false);
    let (gpu_frame, _copy_val) = ring
        .copy_from_d3d12_resource(
            &src,
            0,
            Some(&sync_fence),
            sync_val,
            854,
            480,
            true,
            &cancel,
        )
        .expect("D3D12 480p P010 共有コピーが成功すること")
        .expect("フレームを返すこと");
    let frame = Yuv420Frame::new_gpu(854, 480, 10, 1, 1, true, gpu_frame);
    let rgba = renderer
        .render_offscreen(&frame)
        .expect("480p P010 4 象限描画が成功すること");
    assert_quadrant_colors("d3d12_share_13 (854x480 P010)", &rgba, expected_rgb, 16);
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn assert_nv12_readback_quadrants_exact(
    label: &str,
    y_plane: &[u8],
    y_pitch: usize,
    uv_plane: &[u8],
    uv_pitch: usize,
    visible_width: u32,
    visible_height: u32,
    expected_yuv: [[u8; 3]; 4],
    sentinel: u8,
) {
    let w = visible_width as usize;
    let h = visible_height as usize;
    let half_w = (w / 2) & !1;
    let half_h = (h / 2) & !1;
    for row in 0..h {
        let start = row * y_pitch;
        for x in 0..w {
            let q = usize::from(row >= half_h) * 2 + usize::from(x >= half_w);
            assert_eq!(
                y_plane[start + x],
                expected_yuv[q][0],
                "{label}: Y 不一致 at ({x},{row}) q={q}"
            );
        }
        for x in w..y_pitch {
            assert_eq!(
                y_plane[start + x],
                sentinel,
                "{label}: Y パディング破壊 at ({x},{row})"
            );
        }
    }
    let uv_half_w = half_w / 2;
    let uv_half_h = half_h / 2;
    let uv_w = w / 2;
    let uv_h = h / 2;
    for row in 0..uv_h {
        let start = row * uv_pitch;
        for x in 0..uv_w {
            let q = usize::from(row >= uv_half_h) * 2 + usize::from(x >= uv_half_w);
            assert_eq!(
                uv_plane[start + x * 2],
                expected_yuv[q][1],
                "{label}: U 不一致 at ({x},{row}) q={q}"
            );
            assert_eq!(
                uv_plane[start + x * 2 + 1],
                expected_yuv[q][2],
                "{label}: V 不一致 at ({x},{row}) q={q}"
            );
        }
        for x in (uv_w * 2)..uv_pitch {
            assert_eq!(
                uv_plane[start + x],
                sentinel,
                "{label}: UV パディング破壊 at ({x},{row})"
            );
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn assert_p010_readback_quadrants_exact(
    label: &str,
    y_plane: &[u8],
    y_pitch: usize,
    uv_plane: &[u8],
    uv_pitch: usize,
    visible_width: u32,
    visible_height: u32,
    expected_yuv10: [[u16; 3]; 4],
    sentinel: u8,
) {
    let w = visible_width as usize;
    let h = visible_height as usize;
    let half_w = (w / 2) & !1;
    let half_h = (h / 2) & !1;
    for row in 0..h {
        let start = row * y_pitch;
        for x in 0..w {
            let q = usize::from(row >= half_h) * 2 + usize::from(x >= half_w);
            let exp_le = ((expected_yuv10[q][0] & 0x03ff) << 6).to_le_bytes();
            assert_eq!(
                &y_plane[start + x * 2..start + x * 2 + 2],
                &exp_le,
                "{label}: P010 Y 不一致 at ({x},{row}) q={q}"
            );
        }
        for x in (w * 2)..y_pitch {
            assert_eq!(
                y_plane[start + x],
                sentinel,
                "{label}: P010 Y パディング破壊 at ({x},{row})"
            );
        }
    }
    let uv_half_w = half_w / 2;
    let uv_half_h = half_h / 2;
    let uv_w = w / 2;
    let uv_h = h / 2;
    for row in 0..uv_h {
        let start = row * uv_pitch;
        for x in 0..uv_w {
            let q = usize::from(row >= uv_half_h) * 2 + usize::from(x >= uv_half_w);
            let exp_u = ((expected_yuv10[q][1] & 0x03ff) << 6).to_le_bytes();
            let exp_v = ((expected_yuv10[q][2] & 0x03ff) << 6).to_le_bytes();
            assert_eq!(
                &uv_plane[start + x * 4..start + x * 4 + 2],
                &exp_u,
                "{label}: P010 U 不一致 at ({x},{row}) q={q}"
            );
            assert_eq!(
                &uv_plane[start + x * 4 + 2..start + x * 4 + 4],
                &exp_v,
                "{label}: P010 V 不一致 at ({x},{row}) q={q}"
            );
        }
        for x in (uv_w * 4)..uv_pitch {
            assert_eq!(
                uv_plane[start + x],
                sentinel,
                "{label}: P010 UV パディング破壊 at ({x},{row})"
            );
        }
    }
}

#[cfg(windows)]
fn collect_d3d12_info_queue_issues(
    info_queue: &windows::Win32::Graphics::Direct3D12::ID3D12InfoQueue,
) -> Vec<String> {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_MESSAGE, D3D12_MESSAGE_ID_INCOMPATIBLE_BARRIER_LAYOUT,
        D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR,
        D3D12_MESSAGE_SEVERITY_WARNING,
    };
    let mut issues = Vec::new();
    // SAFETY: `info_queue` は有効な `ID3D12InfoQueue`。メッセージ長を照会して確保済みバッファへ受ける。
    unsafe {
        let count = info_queue.GetNumStoredMessages();
        for i in 0..count {
            let mut msg_len = 0usize;
            if info_queue.GetMessage(i, None, &mut msg_len).is_err() || msg_len == 0 {
                continue;
            }
            let mut buf = vec![0u64; msg_len.div_ceil(std::mem::size_of::<u64>())];
            let msg_ptr = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
            if info_queue
                .GetMessage(i, Some(msg_ptr), &mut msg_len)
                .is_err()
            {
                continue;
            }
            let msg = &*msg_ptr;
            let is_target_id = msg.ID == D3D12_MESSAGE_ID_INCOMPATIBLE_BARRIER_LAYOUT;
            let is_severe = msg.Severity == D3D12_MESSAGE_SEVERITY_CORRUPTION
                || msg.Severity == D3D12_MESSAGE_SEVERITY_ERROR
                || msg.Severity == D3D12_MESSAGE_SEVERITY_WARNING;
            if is_target_id || is_severe {
                let desc = if !msg.pDescription.is_null() && msg.DescriptionByteLength > 0 {
                    let bytes = std::slice::from_raw_parts(
                        msg.pDescription,
                        msg.DescriptionByteLength.saturating_sub(1),
                    );
                    String::from_utf8_lossy(bytes).into_owned()
                } else {
                    String::new()
                };
                issues.push(format!(
                    "severity={} id={} desc={desc}",
                    msg.Severity.0, msg.ID.0
                ));
            }
        }
    }
    issues
}

#[test]
fn d3d12_readback_01_nv12_1080p_array_slice_preserves_quadrants() {
    use crate::render::{D3d12DirectReadback, D3d12ReadbackFormat, D3d12ReadbackSource};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_readback_01: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_readback_01: D3D12 cross-API init unavailable");
        return;
    };
    let ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let device = ring.d3d12_device();
    // 1920x1088 パディング付き Texture2DArray（slice=1）で配列スライス誤読とストライド不整合を検証する。
    let src = create_test_d3d12_nv12_p010_source(device, 1920, 1088, 2, false);
    let quadrants_yuv = [
        [81, 90, 240],  // 赤
        [145, 54, 34],  // 緑
        [41, 240, 110], // 青
        [210, 16, 146], // 黄
    ];
    let (sync_fence, sync_val) = upload_nv12_quadrants_to_d3d12_slice(
        device,
        &src,
        1,
        2,
        1920,
        1088,
        1920,
        1080,
        quadrants_yuv,
    );

    let y_pitch = 1920 + 64;
    let uv_pitch = 1920 + 32;
    let sentinel = 0xA5u8;
    let mut readback = D3d12DirectReadback::new();
    for pass in 0..2 {
        let mut dst_y = vec![sentinel; y_pitch * 1080];
        let mut dst_uv = vec![sentinel; uv_pitch * 540];
        readback
            .readback_to_planes(
                D3d12ReadbackSource {
                    texture: &src,
                    array_slice: 1,
                    sync_fence: Some(&sync_fence),
                    sync_fence_value: sync_val,
                    display_w: 1920,
                    display_h: 1080,
                    format: D3d12ReadbackFormat::Nv12,
                },
                &mut dst_y,
                y_pitch,
                &mut dst_uv,
                uv_pitch,
            )
            .expect("D3D12 DIRECT NV12 読み戻しが成功すること");
        assert!(!readback.is_aborted());
        assert_nv12_readback_quadrants_exact(
            &format!("d3d12_readback_01 pass={pass}"),
            &dst_y,
            y_pitch,
            &dst_uv,
            uv_pitch,
            1920,
            1080,
            quadrants_yuv,
            sentinel,
        );
    }
}

#[test]
fn d3d12_readback_02_p010_480p_preserves_quadrants() {
    use crate::render::{D3d12DirectReadback, D3d12ReadbackFormat, D3d12ReadbackSource};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_readback_02: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_readback_02: D3D12 cross-API init unavailable");
        return;
    };
    let ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let device = ring.d3d12_device();
    // P010 854x480（UV 行バイト幅 = 1708、256 非倍数）かつパディング付きソース 896x512。
    let src = create_test_d3d12_nv12_p010_source(device, 896, 512, 1, true);
    let quadrants_yuv10 = [
        [324, 360, 960], // 赤
        [580, 216, 136], // 緑
        [164, 960, 440], // 青
        [840, 64, 584],  // 黄
    ];
    let (sync_fence, sync_val) = upload_p010_quadrants_to_d3d12_slice(
        device,
        &src,
        0,
        1,
        896,
        512,
        854,
        480,
        quadrants_yuv10,
    );

    let y_pitch = 854 * 2 + 48;
    let uv_pitch = 854 * 2 + 16;
    let sentinel = 0x5Au8;
    let mut dst_y = vec![sentinel; y_pitch * 480];
    let mut dst_uv = vec![sentinel; uv_pitch * 240];
    let mut readback = D3d12DirectReadback::new();
    readback
        .readback_to_planes(
            D3d12ReadbackSource {
                texture: &src,
                array_slice: 0,
                sync_fence: Some(&sync_fence),
                sync_fence_value: sync_val,
                display_w: 854,
                display_h: 480,
                format: D3d12ReadbackFormat::P010,
            },
            &mut dst_y,
            y_pitch,
            &mut dst_uv,
            uv_pitch,
        )
        .expect("D3D12 DIRECT P010 読み戻しが成功すること");
    assert!(!readback.is_aborted());
    assert_p010_readback_quadrants_exact(
        "d3d12_readback_02 (854x480 P010)",
        &dst_y,
        y_pitch,
        &dst_uv,
        uv_pitch,
        854,
        480,
        quadrants_yuv10,
        sentinel,
    );
}

#[test]
fn d3d12_readback_03_debug_layer_zero_errors() {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12CreateDevice, D3D12GetDebugInterface, ID3D12Debug, ID3D12Device, ID3D12InfoQueue,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE,
    };

    use crate::render::{D3d12DirectReadback, D3d12ReadbackFormat, D3d12ReadbackSource};

    // `EnableDebugLayer()` は同一プロセス内の既存 ID3D12Device を強制 DEVICE_REMOVED するため、
    // 並列実行中の他テストに影響しないよう子プロセスに隔離して実行する。
    const CHILD_ENV: &str = "YTB_D3D12_READBACK_DEBUG_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .env(CHILD_ENV, "1")
            .args([
                "--exact",
                "render::d3d11::tests::d3d12_readback_03_debug_layer_zero_errors",
                "--nocapture",
            ])
            .output()
            .expect("spawn debug layer child test");
        assert!(
            output.status.success(),
            "d3d12_readback_03 子プロセス失敗: status={}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let mut debug_opt: Option<ID3D12Debug> = None;
    // SAFETY: 隔離子プロセス上で D3D12 Debug Layer 取得可否のみを検査する。
    let debug_res = unsafe { D3D12GetDebugInterface(&mut debug_opt) };
    let Some(debug) = debug_res.ok().and(debug_opt) else {
        eprintln!("skip d3d12_readback_03: D3D12 Debug Layer unavailable (Graphics Tools 未導入)");
        return;
    };
    // SAFETY: 子プロセス内でまだ `ID3D12Device` を生成していないため安全に有効化できる。
    unsafe { debug.EnableDebugLayer() };

    // ハードウェア DXGI アダプタを選択して Debug Layer 付き `ID3D12Device` を生成する。
    // SAFETY: DXGI ファクトリとアダプタ列挙は読み取り専用で安全。
    let factory: IDXGIFactory4 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(e) => {
            eprintln!("skip d3d12_readback_03: DXGIFactory4 unavailable: {e}");
            return;
        }
    };
    let mut hw_adapter: Option<IDXGIAdapter1> = None;
    for idx in 0.. {
        // SAFETY: インデックス範囲外でエラー返却されるまで列挙する。
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        // SAFETY: 読み取り専用記述子取得。
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0 && desc.VendorId != 0x1414 {
            hw_adapter = Some(adapter);
            break;
        }
    }
    let Some(adapter) = hw_adapter else {
        eprintln!("skip d3d12_readback_03: hardware DXGI adapter unavailable");
        return;
    };
    let mut device_opt: Option<ID3D12Device> = None;
    // SAFETY: 有効なハードウェアアダプタからテスト用 `ID3D12Device` を生成する。
    if let Err(e) = unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device_opt) }
    {
        eprintln!("skip d3d12_readback_03: D3D12CreateDevice failed: {e}");
        return;
    }
    let Some(device) = device_opt else {
        eprintln!("skip d3d12_readback_03: D3D12CreateDevice returned null");
        return;
    };
    let Ok(info_queue) = device.cast::<ID3D12InfoQueue>() else {
        eprintln!("skip d3d12_readback_03: ID3D12InfoQueue unavailable");
        return;
    };

    // 1. NV12 1920x1088 (array_size=2, slice=1) を 2 回読み戻し（再利用含む）。
    let nv12_src = create_test_d3d12_nv12_p010_source(&device, 1920, 1088, 2, false);
    let nv12_quads = [[81, 90, 240], [145, 54, 34], [41, 240, 110], [210, 16, 146]];
    let (nv12_fence, nv12_val) = upload_nv12_quadrants_to_d3d12_slice(
        &device, &nv12_src, 1, 2, 1920, 1088, 1920, 1080, nv12_quads,
    );
    // 2. P010 896x512 (表示 854x480) を同一 readback インスタンスで読み戻し。
    let p010_src = create_test_d3d12_nv12_p010_source(&device, 896, 512, 1, true);
    let p010_quads = [
        [324, 360, 960],
        [580, 216, 136],
        [164, 960, 440],
        [840, 64, 584],
    ];
    let (p010_fence, p010_val) = upload_p010_quadrants_to_d3d12_slice(
        &device, &p010_src, 0, 1, 896, 512, 854, 480, p010_quads,
    );

    // SAFETY: アップロードヘルパ完了後にキューをクリアし、読み戻し経路単体のメッセージを厳密検証する。
    unsafe { info_queue.ClearStoredMessages() };

    let mut readback = D3d12DirectReadback::new();
    let mut nv12_y = vec![0u8; 1920 * 1080];
    let mut nv12_uv = vec![0u8; 1920 * 540];
    for _ in 0..2 {
        readback
            .readback_to_planes(
                D3d12ReadbackSource {
                    texture: &nv12_src,
                    array_slice: 1,
                    sync_fence: Some(&nv12_fence),
                    sync_fence_value: nv12_val,
                    display_w: 1920,
                    display_h: 1080,
                    format: D3d12ReadbackFormat::Nv12,
                },
                &mut nv12_y,
                1920,
                &mut nv12_uv,
                1920,
            )
            .expect("Debug Layer 下 NV12 読み戻しが成功すること");
    }
    let mut p010_y = vec![0u8; 854 * 2 * 480];
    let mut p010_uv = vec![0u8; 854 * 2 * 240];
    readback
        .readback_to_planes(
            D3d12ReadbackSource {
                texture: &p010_src,
                array_slice: 0,
                sync_fence: Some(&p010_fence),
                sync_fence_value: p010_val,
                display_w: 854,
                display_h: 480,
                format: D3d12ReadbackFormat::P010,
            },
            &mut p010_y,
            854 * 2,
            &mut p010_uv,
            854 * 2,
        )
        .expect("Debug Layer 下 P010 読み戻しが成功すること");
    readback.reset();

    let issues = collect_d3d12_info_queue_issues(&info_queue);
    assert!(
        issues.is_empty(),
        "D3D12 Debug Layer で Error/Corruption/Warning/id=1334 が 0 件であること: {issues:#?}"
    );
}

#[test]
fn d3d12_readback_04_rejects_missing_sync_fence_with_positive_value() {
    use crate::render::{D3d12DirectReadback, D3d12ReadbackFormat, D3d12ReadbackSource};

    let renderer = GpuYuvRenderer::new_headless().expect("headless renderer");
    let shared_ctx = renderer.shared_device_context();
    if shared_ctx.is_warp() || !shared_ctx.supports_zero_copy() {
        eprintln!("skip d3d12_readback_04: hardware D3D11 zero-copy adapter unavailable");
        return;
    }
    let Ok(d3d12_ctx) =
        D3d12CrossApiContext::create_for_d3d11(shared_ctx.adapter_luid(), shared_ctx.device())
    else {
        eprintln!("skip d3d12_readback_04: D3D12 cross-API init unavailable");
        return;
    };
    let ring = D3d12ZeroCopyRing::new(shared_ctx, d3d12_ctx);
    let src = create_test_d3d12_nv12_p010_source(ring.d3d12_device(), 256, 128, 1, false);
    let mut dst_y = vec![0u8; 256 * 128];
    let mut dst_uv = vec![0u8; 256 * 64];
    let mut readback = D3d12DirectReadback::new();
    let err = readback.readback_to_planes(
        D3d12ReadbackSource {
            texture: &src,
            array_slice: 0,
            sync_fence: None,
            sync_fence_value: 1,
            display_w: 256,
            display_h: 128,
            format: D3d12ReadbackFormat::Nv12,
        },
        &mut dst_y,
        256,
        &mut dst_uv,
        256,
    );
    assert!(
        err.is_err(),
        "sync_fence が None かつ sync_fence_value > 0 のときは無同期読み取りせず Err を返すこと"
    );
    assert!(
        !readback.is_aborted(),
        "コマンド未発行の事前入力検証拒否では aborted を立てないこと"
    );
}
