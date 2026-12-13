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

    unsafe {
        let _ = CloseHandle(sem);
    }
}
