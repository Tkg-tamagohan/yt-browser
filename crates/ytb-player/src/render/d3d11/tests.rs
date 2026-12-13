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
