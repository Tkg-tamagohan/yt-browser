use std::sync::Arc;
#[cfg(any(windows, test))]
use std::time::Duration;
use std::time::Instant;

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowLevel};

use crate::error::YtbError;
use crate::hdr::{select_hdr_surface, HdrSurfaceOutput, RenderTargetFormat, SurfaceColorSpaceKind};
#[cfg(not(windows))]
use crate::hdr::{SurfaceCapabilitiesInfo, SurfaceFormatCapability};
use crate::model::VideoLagLogEvent;
#[cfg(not(windows))]
use crate::render::surface_output_kind;
use crate::render::{
    GpuYuvRenderer, OverlayQuad, OverlaySlot, RenderColorOptions, SurfaceDrawResult,
};

#[cfg(any(windows, test))]
use super::geometry::WindowWakeSchedule;
#[cfg(windows)]
use super::geometry::{decide_resize_waitable_step, ResizeWaitableDecision};
use super::geometry::{
    numeric_window_id, resolve_geometry_position, sanitize_dar, sanitize_scale,
    select_geometry_monitor, should_skip_redundant_present,
};
use super::link::{parse_geometry, GeometrySpec, WindowControlState};
use super::PlayerWindowApp;

#[cfg(any(windows, test))]
pub(super) const DEVICE_RECOVERY_BASE_BACKOFF: Duration = Duration::from_millis(100);
#[cfg(any(windows, test))]
pub(super) const DEVICE_RECOVERY_MAX_BACKOFF: Duration = Duration::from_millis(1600);

/// 一時停止中の通常再生停止時に遅延映像フレームの消費を遮断し、
/// 初回未提示・シーク直後の 1 枚反映・コマ送りのみ通過させる純粋判定関数。
pub(super) fn should_consume_due_frame(
    paused: bool,
    has_current_frame: bool,
    seek_frame_pending: bool,
    step_pending: bool,
) -> bool {
    !paused || !has_current_frame || seek_frame_pending || step_pending
}

/// DXGI スロット待機を `take_due_frame()` の手前へ配置し、待機直後に最新マスター時刻を再取得する。
#[cfg(any(windows, test))]
pub(super) fn consume_due_frame_with_slot_wait<T>(
    initial_master_seconds: f64,
    wait_for_slot: bool,
    ensure_slot: impl FnOnce(),
    refresh_master: impl FnOnce() -> f64,
    take_due: impl FnOnce(f64) -> Option<T>,
) -> (Option<T>, f64) {
    let master_seconds = if wait_for_slot {
        ensure_slot();
        refresh_master()
    } else {
        initial_master_seconds
    };
    (take_due(master_seconds), master_seconds)
}
#[cfg(any(windows, test))]
pub(super) const DEVICE_RECOVERY_MAX_RETRIES: u32 = 5;

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeviceRecoveryDecision {
    RetryAt(Instant),
    Exhausted(String),
}

/// D3D11 デバイスロスト復旧の指数バックオフと上限打ち切りを管理する純粋状態機械。
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum DeviceRecoveryState {
    #[default]
    Healthy,
    PendingRetry {
        consecutive_failures: u32,
        next_retry_at: Instant,
    },
    Exhausted {
        reason: String,
        exhausted_generation: u64,
    },
}

#[cfg(any(windows, test))]
impl DeviceRecoveryState {
    pub(super) fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy)
    }

    pub(super) fn next_retry_at(&self) -> Option<Instant> {
        match self {
            Self::PendingRetry { next_retry_at, .. } => Some(*next_retry_at),
            Self::Healthy | Self::Exhausted { .. } => None,
        }
    }

    pub(super) fn backoff_for_failure(consecutive_failures: u32) -> Duration {
        let shift = consecutive_failures.saturating_sub(1).min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        DEVICE_RECOVERY_BASE_BACKOFF
            .saturating_mul(factor)
            .min(DEVICE_RECOVERY_MAX_BACKOFF)
    }

    pub(super) fn record_success(&mut self) {
        *self = Self::Healthy;
    }

    /// `Exhausted` 到達後に別世代の新規再生が開始された場合のみ再試行可能と判定する。
    pub(super) fn should_retry_after_exhausted(&self, has_media: bool, generation: u64) -> bool {
        matches!(
            self,
            Self::Exhausted {
                exhausted_generation,
                ..
            } if has_media && generation != *exhausted_generation
        )
    }

    pub(super) fn reset_for_new_session(&mut self) {
        *self = Self::Healthy;
    }

    pub(super) fn record_failure(
        &mut self,
        now: Instant,
        generation: u64,
        reason: impl Into<String>,
    ) -> DeviceRecoveryDecision {
        let reason = reason.into();
        let next_failures = match self {
            Self::Healthy => 1,
            Self::PendingRetry {
                consecutive_failures,
                ..
            } => consecutive_failures.saturating_add(1),
            Self::Exhausted {
                reason: existing_reason,
                ..
            } => return DeviceRecoveryDecision::Exhausted(existing_reason.clone()),
        };
        if next_failures > DEVICE_RECOVERY_MAX_RETRIES {
            *self = Self::Exhausted {
                reason: reason.clone(),
                exhausted_generation: generation,
            };
            return DeviceRecoveryDecision::Exhausted(reason);
        }
        let delay = Self::backoff_for_failure(next_failures);
        let next_retry_at = now + delay;
        *self = Self::PendingRetry {
            consecutive_failures: next_failures,
            next_retry_at,
        };
        DeviceRecoveryDecision::RetryAt(next_retry_at)
    }
}

/// デバイスロスト復旧中・上限超過時の `about_to_wait` 起床スケジュール上書きを返す。
/// `Healthy` 時は `None` を返し通常のフレーム・リサイズ・オーバーレイ起床へ委ねる。
#[cfg(any(windows, test))]
pub(super) fn device_recovery_wake_override(
    recovery: &DeviceRecoveryState,
) -> Option<WindowWakeSchedule> {
    match recovery {
        DeviceRecoveryState::Healthy => None,
        DeviceRecoveryState::PendingRetry { next_retry_at, .. } => {
            Some(WindowWakeSchedule::WakeAt(*next_retry_at))
        }
        DeviceRecoveryState::Exhausted { .. } => Some(WindowWakeSchedule::Wait),
    }
}

pub(super) fn should_log_video_decode_error(
    last_logged: &mut Option<(u64, String)>,
    generation: u64,
    error: Option<&str>,
) -> bool {
    match error {
        Some(message) => {
            let is_same = last_logged
                .as_ref()
                .is_some_and(|(logged_gen, logged_msg)| {
                    *logged_gen == generation && logged_msg == message
                });
            if is_same {
                false
            } else {
                *last_logged = Some((generation, message.to_string()));
                true
            }
        }
        None => {
            *last_logged = None;
            false
        }
    }
}

fn pack_overlay_quads<'a>(
    top: Option<OverlayQuad<'a>>,
    bottom: Option<OverlayQuad<'a>>,
    popover: Option<OverlayQuad<'a>>,
) -> (Option<[OverlayQuad<'a>; 3]>, usize) {
    let Some(first) = top.or(bottom).or(popover) else {
        return (None, 0);
    };
    let mut buf = [first; 3];
    let mut len = 0;
    if let Some(quad) = top {
        buf[len] = quad;
        len += 1;
    }
    if let Some(quad) = bottom {
        buf[len] = quad;
        len += 1;
    }
    if let Some(quad) = popover {
        buf[len] = quad;
        len += 1;
    }
    (Some(buf), len)
}

impl PlayerWindowApp {
    #[cfg(windows)]
    fn initialize_graphics(&mut self, window: &Arc<Window>) -> Result<(), YtbError> {
        let hwnd = match window
            .window_handle()
            .map_err(|error| YtbError::Render(format!("window handle 取得失敗: {error}")))?
            .as_raw()
        {
            RawWindowHandle::Win32(handle) => handle.hwnd.get(),
            _ => return Err(YtbError::Render("Win32 HWND を取得できませんでした".into())),
        };
        let size = window.inner_size();
        let (renderer, surface) = GpuYuvRenderer::new_for_hwnd(hwnd, size.width, size.height)?;
        let renderer = Arc::new(renderer);
        // デコーダ初期化待機を初回クリアより先行させて起動並列度を最大化する。
        self.link.set_renderer_ready(Arc::clone(&renderer));
        // Flip-Model 下では VSync 非待機の Present(0, 0) でも白フラッシュ・ティアリングなく初回クリアできる（P2-WIN-003）。
        let cleared = renderer.clear_surface_with_overlay_and_sync(&surface, &[], 0);
        self.surface_cleared = matches!(cleared, SurfaceDrawResult::Presented);
        self.surface = Some(surface);
        self.renderer = Some(renderer);
        Ok(())
    }

    #[cfg(not(windows))]
    fn initialize_graphics(&mut self, window: &Arc<Window>) -> Result<(), YtbError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| YtbError::Render(format!("wgpu surface を作成できません: {error}")))?;
        let (renderer, capabilities) = GpuYuvRenderer::new_for_surface(&instance, &surface)?;
        let renderer = Arc::new(renderer);
        if capabilities.formats.is_empty() || capabilities.present_modes.is_empty() {
            return Err(YtbError::Render(
                "surface capabilities に利用可能な format または present mode がありません".into(),
            ));
        }
        let size = window.inner_size();
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .unwrap_or(capabilities.formats[0]);
        let present_mode = capabilities
            .present_modes
            .iter()
            .copied()
            .find(|mode| *mode == wgpu::PresentMode::Fifo)
            .unwrap_or(capabilities.present_modes[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            desired_maximum_frame_latency: 2,
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(renderer.device(), &config);
        self.link.set_renderer_ready(Arc::clone(&renderer));
        let cleared = renderer.clear_surface(&surface);
        self.surface_cleared = matches!(cleared, SurfaceDrawResult::Presented);
        self.instance = Some(instance);
        self.surface = Some(surface);
        self.surface_config = Some(config);
        self.surface_capabilities = Some(capabilities);
        self.sdr_surface_format = Some(format);
        self.renderer = Some(renderer);
        Ok(())
    }

    pub(super) fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), YtbError> {
        if self.window.is_some() {
            return Ok(());
        }
        let initial = self.link.window_control_state();
        let initial_title = self.effective_title();
        self.last_window_title = initial_title.clone();
        let initial_spec = initial
            .geometry
            .as_deref()
            .and_then(|value| parse_geometry(value).ok().flatten());
        // 生成時点で decorations / window_level / 初期寸法を確定し、1 フレーム白枠フラッシュと寸法ずれを防ぐ。
        let mut attributes = Window::default_attributes()
            .with_title(initial_title)
            .with_decorations(initial.border)
            .with_window_level(if initial.ontop {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        attributes = if let Some(spec) = initial_spec {
            attributes.with_inner_size(PhysicalSize::new(spec.width, spec.height))
        } else {
            attributes.with_inner_size(LogicalSize::new(640.0, 360.0))
        };
        let window = Arc::new(event_loop.create_window(attributes).map_err(|error| {
            YtbError::Render(format!("winit ウィンドウを作成できません: {error}"))
        })?);
        if let Some(window_id) = numeric_window_id(&window) {
            self.link.set_window_id(window_id);
        }
        self.applied_window_state = Some(WindowControlState {
            fullscreen: false,
            maximized: false,
            ontop: initial.ontop,
            border: initial.border,
            geometry: None,
        });
        self.last_scale_factor = sanitize_scale(window.scale_factor());
        // Windows で初期配置先モニターの HMONITOR に合わせてアダプター選定と HDR 対応判定を
        // 行えるよう、ウィンドウ配置を確定してからグラフィックスを初期化する。
        self.window = Some(Arc::clone(&window));
        self.apply_window_state(event_loop);
        let init_inner = window.inner_size();
        #[cfg(not(windows))]
        if init_inner.width > 0 && init_inner.height > 0 {
            self.last_inner_size = Some((init_inner.width, init_inner.height));
        }
        if let Some(spec) = initial_spec {
            self.reference_area_px = f64::from(spec.width.max(1)) * f64::from(spec.height.max(1));
        } else if init_inner.width > 0 && init_inner.height > 0 {
            self.reference_area_px = f64::from(init_inner.width) * f64::from(init_inner.height);
        }
        if self.screen_index.is_some() {
            let state = self.link.window_control_state();
            let has_position = state
                .geometry
                .as_deref()
                .and_then(|value| parse_geometry(value).ok().flatten())
                .is_some_and(|spec| spec.x.is_some() || spec.y.is_some());
            if !has_position {
                if let Some(window_ref) = self.window.as_ref() {
                    if let Some(monitor) =
                        select_geometry_monitor(event_loop, window_ref, self.screen_index)
                    {
                        let size = window_ref.inner_size();
                        let geometry = state
                            .geometry
                            .as_deref()
                            .and_then(|value| parse_geometry(value).ok().flatten());
                        window_ref.set_outer_position(resolve_geometry_position(
                            GeometrySpec {
                                width: geometry.map(|spec| spec.width).unwrap_or(size.width),
                                height: geometry.map(|spec| spec.height).unwrap_or(size.height),
                                x: None,
                                y: None,
                            },
                            &monitor,
                        ));
                    }
                }
            }
        }
        self.initial_placement_done = true;
        if let Err(error) = self.initialize_graphics(&window) {
            self.window = None;
            return Err(error);
        }
        #[cfg(windows)]
        self.attach_smtc_window(&window);
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn reconfigure_surface(&mut self) -> bool {
        self.current_frame_presented = false;
        self.surface_cleared = false;
        #[cfg(test)]
        if let Some(ok) = self.test_reconfigure_result {
            return ok;
        }
        let (reconfigured, device_lost) = {
            let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
            else {
                return false;
            };
            let width = surface.width();
            let height = surface.height();
            let format = surface.format();
            let color_space = surface.color_space();
            if let Err(error) = surface.reconfigure(renderer, width, height, format, color_space) {
                tracing::warn!(%error, "D3D11 surface の再構成に失敗");
                (false, renderer.is_device_lost())
            } else {
                (true, false)
            }
        };
        if device_lost {
            self.handle_device_lost();
        }
        reconfigured
    }

    #[cfg(any(windows, test))]
    pub(super) fn apply_device_recovery_failure(&mut self, now: Instant, reason: String) {
        self.force_repaint = false;
        self.scheduled_frame_redraw = false;
        let (_, _, generation) = self.link.playback();
        match self.device_recovery.record_failure(now, generation, reason) {
            DeviceRecoveryDecision::RetryAt(next_retry_at) => {
                let wait_ms = next_retry_at.saturating_duration_since(now).as_millis();
                tracing::warn!(
                    wait_ms,
                    "D3D11 デバイス再構築に失敗したためバックオフ後に再試行します"
                );
            }
            DeviceRecoveryDecision::Exhausted(exhausted_reason) => {
                let sanitized = exhausted_reason.replace('=', ": ");
                tracing::error!(
                    reason = %sanitized,
                    "D3D11 デバイスロスト復旧の上限回数に到達しました"
                );
                self.link.set_renderer_unavailable();
                self.link.report_render_failure(format!(
                    "[stage: render, reason: {sanitized}] D3D11 デバイスロスト復旧の上限回数に到達しました"
                ));
            }
        }
    }

    #[cfg(windows)]
    fn recreate_d3d11_device_and_surface(
        &self,
    ) -> Result<(GpuYuvRenderer, crate::render::D3d11WindowSurface), YtbError> {
        let Some(window) = self.window.as_ref() else {
            return Err(YtbError::Render(
                "ウィンドウが存在しないため再構築できません".into(),
            ));
        };
        let hwnd = match window
            .window_handle()
            .map_err(|error| YtbError::Render(format!("window handle 取得失敗: {error}")))?
            .as_raw()
        {
            RawWindowHandle::Win32(handle) => handle.hwnd.get(),
            _ => return Err(YtbError::Render("Win32 HWND を取得できませんでした".into())),
        };
        let size = window.inner_size();
        GpuYuvRenderer::new_for_hwnd(hwnd, size.width, size.height)
    }

    #[cfg(windows)]
    pub(super) fn attempt_device_recovery(&mut self, now: Instant) {
        match self.recreate_d3d11_device_and_surface() {
            Ok((renderer, surface)) => {
                let renderer = Arc::new(renderer);
                self.link.set_renderer_ready(Arc::clone(&renderer));
                self.surface = Some(surface);
                self.renderer = Some(renderer);
                self.device_recovery.record_success();
                self.current_frame_presented = false;
                self.surface_cleared = false;
                self.force_repaint = true;
                tracing::info!("D3D11 デバイスとスワップチェーンの再構築に成功しました");
                if !self.is_window_hidden() {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            Err(error) => {
                let raw_reason = error.to_string().replace('=', ": ");
                self.apply_device_recovery_failure(now, raw_reason);
            }
        }
    }

    #[cfg(windows)]
    pub(super) fn handle_device_lost(&mut self) {
        let reason_hresult = self
            .renderer
            .as_ref()
            .and_then(|renderer| renderer.device_removed_reason().err());
        if let Some(hr) = reason_hresult {
            tracing::warn!(
                reason_hresult = format_args!("0x{:08X}", hr),
                "D3D11 デバイスロストを検知したため再構築を開始します"
            );
        } else {
            tracing::warn!("D3D11 デバイスロストを検知したため再構築を開始します");
        }

        if let Some(renderer) = self.renderer.as_ref() {
            renderer.invalidate_device();
        }
        self.link.set_renderer_recovering();
        self.current_frame = None;
        self.current_frame_presented = false;
        self.surface_cleared = false;
        self.force_repaint = false;
        self.scheduled_frame_redraw = false;
        self.last_drawn_overlay_keys_gen = None;
        self.cached_overlay_keys_stamp = None;
        if let (Some(video), _, _) = self.link.playback() {
            video.evict_gpu_frames_on_device_lost();
        }
        // 同一 HWND へ新しいスワップチェーンを生成する前に旧 swapchain を必ず先に Drop し、
        // 続けて旧 renderer（ID3D11Device / Context / シェーダ・オーバーレイ GPU リソース）を破棄する。
        self.surface = None;
        self.renderer = None;

        self.attempt_device_recovery(Instant::now());
    }

    #[cfg(not(windows))]
    pub(super) fn reconfigure_surface(&mut self) -> bool {
        self.current_frame_presented = false;
        self.surface_cleared = false;
        #[cfg(test)]
        if let Some(ok) = self.test_reconfigure_result {
            return ok;
        }
        let (Some(surface), Some(config), Some(renderer)) = (
            self.surface.as_ref(),
            self.surface_config.as_ref(),
            self.renderer.as_ref(),
        ) else {
            return false;
        };
        surface.configure(renderer.device(), config);
        true
    }

    /// `Outdated | Lost` 発生時に再構成成功・可視・復旧健全の全条件を満たす場合のみ再描画を予約する。
    pub(super) fn handle_surface_outdated_or_lost(&mut self) {
        if self.reconfigure_surface()
            && !self.is_window_hidden()
            && self.is_device_recovery_healthy()
        {
            self.force_repaint = true;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            #[cfg(test)]
            {
                self.test_redraw_request_count += 1;
            }
        }
    }

    pub(super) fn handle_clear_result(&mut self, result: SurfaceDrawResult) {
        match result {
            SurfaceDrawResult::Presented => self.surface_cleared = true,
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => {
                self.surface_cleared = false;
                self.handle_surface_outdated_or_lost();
            }
            SurfaceDrawResult::DeviceLost => {
                self.surface_cleared = false;
                #[cfg(windows)]
                self.handle_device_lost();
            }
            SurfaceDrawResult::Skipped => self.surface_cleared = false,
            SurfaceDrawResult::Failed(error) => {
                self.surface_cleared = false;
                tracing::warn!(%error, "surface の黒画面クリアに失敗");
            }
        }
    }

    pub(super) fn clear_surface_once(&mut self, sync_interval: u32) {
        let dims = self.surface_dimensions();
        self.ensure_overlay_visual_keys_for_dims(dims);
        let surface_height = dims.map(|(_, h)| h).unwrap_or(0);
        let top_overlay = self
            .cached_overlay_keys
            .title_bar
            .as_ref()
            .and_then(|key| self.overlay_cache.ensure_rendered_ref(key))
            .map(|r| OverlayQuad {
                slot: OverlaySlot::TopBar,
                x: 0,
                y: 0,
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let bottom_overlay = self
            .cached_overlay_keys
            .control_bar
            .as_ref()
            .and_then(|key| self.control_bar_cache.ensure_rendered_ref(key))
            .map(|r| OverlayQuad {
                slot: OverlaySlot::BottomBar,
                x: 0,
                y: surface_height.saturating_sub(r.height) as i32,
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let popover_overlay = self.cached_overlay_keys.popover.as_ref().and_then(|key| {
            let x = key.x_px;
            let y = key.y_px;
            self.popover_cache
                .ensure_rendered_ref(key)
                .map(|r| OverlayQuad {
                    slot: OverlaySlot::Popover,
                    x,
                    y,
                    width: r.width,
                    height: r.height,
                    rgba: r.rgba,
                    revision: r.revision,
                })
        });
        let (overlays_buf, overlays_len) =
            pack_overlay_quads(top_overlay, bottom_overlay, popover_overlay);
        let overlays: &[OverlayQuad<'_>] = overlays_buf
            .as_ref()
            .map(|buf| &buf[..overlays_len])
            .unwrap_or(&[]);
        let result = {
            #[cfg(windows)]
            {
                let (Some(renderer), Some(surface)) =
                    (self.renderer.as_ref(), self.surface.as_ref())
                else {
                    return;
                };
                renderer.clear_surface_with_overlay_and_sync(surface, overlays, sync_interval)
            }
            #[cfg(not(windows))]
            {
                let _ = sync_interval;
                let (Some(renderer), Some(surface), Some(config)) = (
                    self.renderer.as_ref(),
                    self.surface.as_ref(),
                    self.surface_config.as_ref(),
                ) else {
                    return;
                };
                let output_kind = surface_output_kind(
                    wgpu_format_to_render_target_format(config.format)
                        .unwrap_or(RenderTargetFormat::Bgra8Unorm),
                    wgpu_color_space_to_kind(config.color_space),
                );
                renderer.clear_surface_with_overlay(surface, config, overlays, output_kind)
            }
        };
        if matches!(result, SurfaceDrawResult::Presented) {
            self.last_drawn_overlay_visible = self.cached_overlay_keys.title_bar.is_some()
                || self.cached_overlay_keys.control_bar.is_some()
                || self.cached_overlay_keys.popover.is_some();
            self.last_drawn_overlay_keys_gen = Some(self.cached_overlay_keys_gen);
        }
        self.handle_clear_result(result);
    }

    #[cfg(windows)]
    pub(super) fn configure_color_output(
        &mut self,
        metadata: crate::hdr::VideoColorMetadata,
    ) -> Option<HdrSurfaceOutput> {
        let mut device_lost = false;
        let output = 'configure: {
            let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
            else {
                break 'configure None;
            };
            let width = surface.width();
            let height = surface.height();
            if metadata.is_hdr() {
                while let Some(selection) =
                    select_hdr_surface(surface.capabilities(), metadata.transfer)
                {
                    if surface.format() == selection.format
                        && surface.color_space() == selection.color_space
                    {
                        break 'configure Some(selection.output);
                    }
                    match surface.reconfigure(
                        renderer,
                        width,
                        height,
                        selection.format,
                        selection.color_space,
                    ) {
                        Ok(()) => {
                            self.current_frame_presented = false;
                            break 'configure Some(selection.output);
                        }
                        Err(error) => {
                            if renderer.is_device_lost() {
                                tracing::warn!(%error, "HDR surface 切替中に D3D11 デバイスロストを検知");
                                device_lost = true;
                                break 'configure None;
                            }
                            // 失敗した候補は reconfigure 内で capabilities から除外済みのため、
                            // 残余の別 HDR 候補（例: Rgba16Float）があれば続けて試行し、なければ SDR へ退避する。
                            tracing::warn!(%error, "HDR surface 切替に失敗したため次候補または SDR 変換へ退避");
                        }
                    }
                }
            }
            if surface.format() != RenderTargetFormat::Bgra8Unorm
                || surface.color_space() != SurfaceColorSpaceKind::Srgb
            {
                self.current_frame_presented = false;
                if let Err(error) = surface.reconfigure(
                    renderer,
                    width,
                    height,
                    RenderTargetFormat::Bgra8Unorm,
                    SurfaceColorSpaceKind::Srgb,
                ) {
                    if renderer.is_device_lost() {
                        tracing::warn!(%error, "SDR surface 復帰中に D3D11 デバイスロストを検知");
                        device_lost = true;
                    } else {
                        tracing::warn!(%error, "SDR surface 復帰に失敗");
                    }
                }
            }
            None
        };
        if device_lost {
            self.handle_device_lost();
            return None;
        }
        output
    }

    #[cfg(not(windows))]
    pub(super) fn configure_color_output(
        &mut self,
        metadata: crate::hdr::VideoColorMetadata,
    ) -> Option<HdrSurfaceOutput> {
        let selection = metadata
            .is_hdr()
            .then(|| {
                self.surface_capabilities.as_ref().and_then(|capabilities| {
                    let info = surface_capabilities_to_info(capabilities);
                    select_hdr_surface(&info, metadata.transfer)
                })
            })
            .flatten();
        let (Some(surface), Some(renderer), Some(config)) = (
            self.surface.as_ref(),
            self.renderer.as_ref(),
            self.surface_config.as_mut(),
        ) else {
            return None;
        };
        if let Some(selection) = selection {
            let wgpu_format = render_target_format_to_wgpu(selection.format);
            let wgpu_color_space = surface_color_space_to_wgpu(selection.color_space);
            if config.format != wgpu_format || config.color_space != wgpu_color_space {
                config.format = wgpu_format;
                config.color_space = wgpu_color_space;
                surface.configure(renderer.device(), config);
                self.current_frame_presented = false;
            }
            return Some(selection.output);
        }
        if let Some(sdr_format) = self.sdr_surface_format {
            if config.format != sdr_format || config.color_space != wgpu::SurfaceColorSpace::Auto {
                config.format = sdr_format;
                config.color_space = wgpu::SurfaceColorSpace::Auto;
                surface.configure(renderer.device(), config);
                self.current_frame_presented = false;
            }
        }
        None
    }

    pub(super) fn sync_current_frame_generation(&mut self, generation: u64) -> bool {
        if self.current_generation != Some(generation) {
            self.current_generation = Some(generation);
            self.current_frame_presented = false;
            self.last_consumed_seek_revision = None;
            self.last_logged_video_error = None;
            self.lag_log_tracker.reset();
            if self.current_frame.take().is_some() {
                self.surface_cleared = false;
            }
            return true;
        }
        false
    }

    pub(super) fn is_window_hidden(&self) -> bool {
        #[cfg(test)]
        if let Some(hidden) = self.test_window_hidden_override {
            return hidden;
        }
        self.window.as_ref().is_some_and(|window| {
            window.is_minimized() == Some(true)
                || window.inner_size().width == 0
                || window.inner_size().height == 0
        })
    }

    pub(super) fn is_surface_ready(&self) -> bool {
        #[cfg(windows)]
        {
            self.renderer.is_some() && self.surface.is_some()
        }
        #[cfg(not(windows))]
        {
            self.renderer.is_some() && self.surface.is_some() && self.surface_config.is_some()
        }
    }

    pub(super) fn is_sdr_surface_srgb(&self) -> bool {
        #[cfg(windows)]
        {
            self.surface.as_ref().is_some_and(|surface| {
                matches!(
                    surface.format(),
                    RenderTargetFormat::Bgra8UnormSrgb | RenderTargetFormat::Rgba8UnormSrgb
                )
            })
        }
        #[cfg(not(windows))]
        {
            self.surface_config
                .as_ref()
                .is_some_and(|config| config.format.is_srgb())
        }
    }

    pub(super) fn present_frame(
        &mut self,
        frame: &crate::model::Yuv420Frame,
        options: &RenderColorOptions,
        sync_interval: u32,
    ) -> SurfaceDrawResult {
        let dims = self.surface_dimensions();
        self.ensure_overlay_visual_keys_for_dims(dims);
        let surface_height = dims.map(|(_, h)| h).unwrap_or(0);
        let top_overlay = self
            .cached_overlay_keys
            .title_bar
            .as_ref()
            .and_then(|key| self.overlay_cache.ensure_rendered_ref(key))
            .map(|r| OverlayQuad {
                slot: OverlaySlot::TopBar,
                x: 0,
                y: 0,
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let bottom_overlay = self
            .cached_overlay_keys
            .control_bar
            .as_ref()
            .and_then(|key| self.control_bar_cache.ensure_rendered_ref(key))
            .map(|r| OverlayQuad {
                slot: OverlaySlot::BottomBar,
                x: 0,
                y: surface_height.saturating_sub(r.height) as i32,
                width: r.width,
                height: r.height,
                rgba: r.rgba,
                revision: r.revision,
            });
        let popover_overlay = self.cached_overlay_keys.popover.as_ref().and_then(|key| {
            let x = key.x_px;
            let y = key.y_px;
            self.popover_cache
                .ensure_rendered_ref(key)
                .map(|r| OverlayQuad {
                    slot: OverlaySlot::Popover,
                    x,
                    y,
                    width: r.width,
                    height: r.height,
                    rgba: r.rgba,
                    revision: r.revision,
                })
        });
        let (overlays_buf, overlays_len) =
            pack_overlay_quads(top_overlay, bottom_overlay, popover_overlay);
        let overlays: &[OverlayQuad<'_>] = overlays_buf
            .as_ref()
            .map(|buf| &buf[..overlays_len])
            .unwrap_or(&[]);
        let present_started = crate::model::perf_stages::start();
        let result = {
            #[cfg(windows)]
            {
                let (Some(renderer), Some(surface)) =
                    (self.renderer.as_ref(), self.surface.as_ref())
                else {
                    return SurfaceDrawResult::Skipped;
                };
                renderer.render_to_surface_with_options_and_overlay_and_sync(
                    surface,
                    frame,
                    options,
                    overlays,
                    sync_interval,
                )
            }
            #[cfg(not(windows))]
            {
                let _ = sync_interval;
                let (Some(renderer), Some(surface), Some(config)) = (
                    self.renderer.as_ref(),
                    self.surface.as_ref(),
                    self.surface_config.as_ref(),
                ) else {
                    return SurfaceDrawResult::Skipped;
                };
                renderer.render_to_surface_with_options_and_overlay(
                    frame, surface, config, options, overlays,
                )
            }
        };
        if matches!(result, SurfaceDrawResult::Presented) {
            crate::model::perf_stages::record_present(present_started);
            self.last_drawn_overlay_visible = self.cached_overlay_keys.title_bar.is_some()
                || self.cached_overlay_keys.control_bar.is_some()
                || self.cached_overlay_keys.popover.is_some();
            self.last_drawn_overlay_keys_gen = Some(self.cached_overlay_keys_gen);
        }
        result
    }

    pub(super) fn resize_surface(&mut self, width: u32, height: u32) {
        self.current_frame_presented = false;
        self.surface_cleared = false;
        #[cfg(windows)]
        {
            let mut device_lost = false;
            if let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref())
            {
                if let Err(error) = surface.resize(renderer, width, height) {
                    tracing::warn!(%error, "D3D11 surface リサイズに失敗");
                    device_lost = renderer.is_device_lost();
                }
            }
            if device_lost {
                self.handle_device_lost();
            }
        }
        #[cfg(not(windows))]
        {
            let width = width.max(1);
            let height = height.max(1);
            if let (Some(config), Some(surface), Some(renderer)) = (
                self.surface_config.as_mut(),
                self.surface.as_ref(),
                self.renderer.as_ref(),
            ) {
                if config.width != width || config.height != height {
                    config.width = width;
                    config.height = height;
                    surface.configure(renderer.device(), config);
                }
            }
        }
    }

    pub(super) fn accept_due_frame_for_seek_revision(
        &mut self,
        frame: crate::model::TimedYuv420Frame,
        seek_revision: u64,
    ) -> bool {
        #[cfg(windows)]
        if self
            .renderer
            .as_ref()
            .is_some_and(|renderer| !renderer.is_frame_compatible(&frame.frame))
        {
            return false;
        }
        self.current_frame = Some(frame);
        self.current_frame_presented = false;
        self.last_consumed_seek_revision = Some(seek_revision);
        true
    }

    #[cfg(all(test, windows))]
    pub(super) fn accept_due_frame(&mut self, frame: crate::model::TimedYuv420Frame) -> bool {
        let seek_revision = self.link.seek_revision();
        self.accept_due_frame_for_seek_revision(frame, seek_revision)
    }

    pub(super) fn prune_incompatible_current_frame(&mut self) {
        #[cfg(windows)]
        if self.current_frame.as_ref().is_some_and(|frame| {
            self.renderer
                .as_ref()
                .is_some_and(|renderer| !renderer.is_frame_compatible(&frame.frame))
        }) {
            self.current_frame = None;
            self.current_frame_presented = false;
        }
    }

    pub(super) fn redraw(&mut self) {
        if self.link.is_shutdown() || !self.is_surface_ready() {
            return;
        }
        let is_fullscreen = self.link.window_control_flags().fullscreen
            || self
                .window
                .as_ref()
                .is_some_and(|window| window.fullscreen().is_some());
        #[cfg(windows)]
        if self.pending_resize.is_some() && !is_fullscreen {
            let now = Instant::now();
            let slot_acquired = self
                .surface
                .as_ref()
                .is_none_or(|surface| surface.try_acquire_frame_latency_slot());
            if let ResizeWaitableDecision::Defer { next_deadline } = decide_resize_waitable_step(
                now,
                slot_acquired,
                self.pending_resize_since,
                self.resize_retry_deadline,
            ) {
                self.resize_retry_deadline = Some(next_deadline);
                return;
            }
        }
        self.sync_window_title();
        let scheduled_only = self.scheduled_frame_redraw && !self.force_repaint;
        self.scheduled_frame_redraw = false;
        self.force_repaint = false;
        let mut resized = false;
        if let Some((width, height)) = self.pending_resize.take() {
            #[cfg(windows)]
            {
                self.pending_resize_since = None;
            }
            self.resize_retry_deadline = None;
            self.resize_surface(width, height);
            if !self.is_surface_ready() {
                return;
            }
            resized = true;
        }
        let sync_interval = if resized && !is_fullscreen { 0 } else { 1 };
        let (video, audio, generation) = self.link.playback();
        let Some(video) = video else {
            let had_frame =
                self.current_frame.take().is_some() || self.current_generation.take().is_some();
            self.current_frame_presented = false;
            self.last_consumed_seek_revision = None;
            self.last_logged_video_error = None;
            self.lag_log_tracker.reset();
            if had_frame {
                self.surface_cleared = false;
            }
            if !self.surface_cleared {
                self.clear_surface_once(sync_interval);
            }
            return;
        };
        let generation_changed = self.sync_current_frame_generation(generation);
        let video_error = video.error();
        if should_log_video_decode_error(
            &mut self.last_logged_video_error,
            generation,
            video_error.as_deref(),
        ) {
            if let Some(error) = video_error.as_deref() {
                tracing::warn!(%error, "映像 decode スレッドでエラー");
            }
        }
        let read_master = || {
            audio
                .as_ref()
                .map(|playback| playback.pacing_position_seconds())
                .unwrap_or_else(|| self.link.fallback_seconds())
        };
        let initial_master_seconds = read_master();
        let paused = self.link.playback_paused();
        let audio_starved = audio
            .as_ref()
            .and_then(|playback| playback.streaming_buffer())
            .is_some_and(|stream| stream.is_starved());
        let clock_paused = paused || audio_starved || self.link.session_eof_reached();
        video.update_master_clock(initial_master_seconds, clock_paused);
        let seek_revision = self.link.seek_revision();
        let seek_frame_pending = self.last_consumed_seek_revision != Some(seek_revision);
        let step_pending = video.has_step_frame();
        let (has_new_frame, master_seconds) = if should_consume_due_frame(
            paused,
            self.current_frame.is_some(),
            seek_frame_pending,
            step_pending,
        ) {
            #[cfg(windows)]
            let (frame, refreshed_master) = {
                let wait_for_slot = !paused
                    && !resized
                    && self.surface.is_some()
                    && video.has_due_frame(initial_master_seconds);
                let (frame, refreshed_master) = consume_due_frame_with_slot_wait(
                    initial_master_seconds,
                    wait_for_slot,
                    || {
                        if let Some(surface) = self.surface.as_ref() {
                            surface.ensure_frame_latency_slot();
                        }
                    },
                    read_master,
                    |master| video.take_due_frame(master),
                );
                if wait_for_slot {
                    video.update_master_clock(refreshed_master, clock_paused);
                }
                (frame, refreshed_master)
            };
            #[cfg(not(windows))]
            let (frame, refreshed_master) = (
                video.take_due_frame(initial_master_seconds),
                initial_master_seconds,
            );
            let accepted =
                frame.is_some_and(|f| self.accept_due_frame_for_seek_revision(f, seek_revision));
            (accepted, refreshed_master)
        } else {
            (false, initial_master_seconds)
        };
        if !paused {
            if let Some(frame) = self.current_frame.as_ref() {
                if let Some(event) =
                    self.lag_log_tracker
                        .observe(Instant::now(), master_seconds, frame.pts_seconds)
                {
                    match event {
                        VideoLagLogEvent::Lag {
                            lag_seconds,
                            suppressed,
                        } => {
                            tracing::warn!(
                                target: "yb_av_sync",
                                master_seconds,
                                frame_pts_seconds = frame.pts_seconds,
                                lag_ms = lag_seconds * 1000.0,
                                dropped_frames = video.dropped_frames(),
                                suppressed,
                                "映像提示が音声マスタークロックより遅延"
                            );
                        }
                        VideoLagLogEvent::Recovered {
                            lag_seconds,
                            suppressed,
                        } => {
                            tracing::info!(
                                target: "yb_av_sync",
                                master_seconds,
                                frame_pts_seconds = frame.pts_seconds,
                                lag_ms = lag_seconds * 1000.0,
                                suppressed,
                                "映像提示遅延が回復"
                            );
                        }
                    }
                }
            }
        }
        self.prune_incompatible_current_frame();
        if should_skip_redundant_present(
            scheduled_only && !resized && !generation_changed,
            has_new_frame,
            self.current_frame_presented,
            self.surface_cleared,
        ) {
            return;
        }
        let Some(frame) = self.current_frame.clone() else {
            if !self.surface_cleared {
                self.clear_surface_once(sync_interval);
            }
            return;
        };
        // 動画切替による DAR 変化時は reference_area_px を不変のまま新寸法へ追従させる。
        let frame_dar = sanitize_dar(frame.frame.display_aspect_ratio());
        let dar_changed = self
            .last_video_dar
            .is_none_or(|prev| (prev - frame_dar).abs() > 0.005);
        if dar_changed {
            self.last_video_dar = Some(frame_dar);
            let flags = self.link.window_control_flags();
            if !flags.fullscreen && !flags.maximized && !self.is_dragging() {
                if let Some(window) = self.window.clone() {
                    let inner = window.inner_size();
                    let current_aspect = if inner.height > 0 {
                        f64::from(inner.width) / f64::from(inner.height)
                    } else {
                        frame_dar
                    };
                    if (current_aspect - frame_dar).abs() > 0.01 {
                        self.apply_dar_size_for_current_area(&window, frame_dar, None);
                    }
                }
            }
        }
        let metadata = video.color_metadata();
        let surface_output = self.configure_color_output(metadata);
        if !self.is_surface_ready() || self.current_frame.is_none() {
            return;
        }
        let (tone_mapping, hdr_compute_peak) = self.link.hdr_options();
        let measured_peak_nits = {
            #[cfg(windows)]
            if hdr_compute_peak && frame.frame.is_gpu_zero_copy() {
                if let Some(cached) = frame.measured_peak_nits() {
                    Some(cached)
                } else if self.link.playback_paused() {
                    // 一時停止中（シーク直後を含む）は ControlFlow::Wait へ入るため
                    // 非同期計測の回収用再描画が発火しない。静止フレーム 1 枚だけ同期計測して即キャッシュする。
                    let measured = self
                        .renderer
                        .as_ref()
                        .and_then(|r| r.measure_gpu_peak_nits(&frame.frame, &metadata));
                    if let Some(exact) = measured {
                        frame.set_measured_peak_nits(Some(exact));
                    }
                    measured
                } else {
                    let timeline_generation = (
                        generation,
                        video.decode_generation(),
                        frame.transfer_epoch(),
                    );
                    let measured = self.renderer.as_ref().map(|r| {
                        // 直後に Present() が実行されてコマンドバッファが送信されるため、
                        // 窓描画経路では不要な中間 Flush() を抑止する。
                        r.measure_gpu_peak_nits_async(
                            &frame.frame,
                            &metadata,
                            frame.frame_id(),
                            timeline_generation,
                            false,
                        )
                    });
                    // 対象フレーム自身の計測結果だけが確定したときにフレームキャッシュへ保存する。
                    // 連続再生時の 1 フレーム遅延近似値（display_peak_nits）は今回描画と
                    // 世代・伝達特性エポック紐付けの IPC フォールバックのみに使い、一時停止中や
                    // シーク・伝達特性切替直後に別シーンのピーク値が残留するのを防ぐ。
                    if let Some(exact) = measured.and_then(|m| m.exact_for_frame) {
                        frame.set_measured_peak_nits(Some(exact));
                    }
                    let display_peak = measured.and_then(|m| m.display_peak_nits);
                    if let Some(nits) = display_peak {
                        video.record_gpu_async_peak_nits(
                            timeline_generation.1,
                            timeline_generation.2,
                            nits,
                        );
                    }
                    display_peak
                }
            } else {
                video.ensure_measured_peak_nits(&frame)
            }
            #[cfg(not(windows))]
            {
                video.ensure_measured_peak_nits(&frame)
            }
        };
        let options = RenderColorOptions {
            metadata,
            tone_mapping,
            hdr_compute_peak,
            measured_peak_nits,
            surface_output,
            sdr_output_is_srgb: self.is_sdr_surface_srgb(),
        };
        match self.present_frame(&frame.frame, &options, sync_interval) {
            SurfaceDrawResult::Presented => {
                self.surface_cleared = false;
                self.current_frame_presented = true;
            }
            SurfaceDrawResult::Skipped => {
                self.current_frame_presented = false;
            }
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => {
                self.current_frame_presented = false;
                self.handle_surface_outdated_or_lost();
            }
            SurfaceDrawResult::DeviceLost => {
                self.current_frame_presented = false;
                #[cfg(windows)]
                self.handle_device_lost();
            }
            SurfaceDrawResult::Failed(error) => {
                self.current_frame_presented = false;
                tracing::warn!(%error, "surface への映像描画に失敗");
            }
        }
    }
}

#[cfg(not(windows))]
fn surface_capabilities_to_info(
    capabilities: &wgpu::SurfaceCapabilities,
) -> SurfaceCapabilitiesInfo {
    let format_capabilities = capabilities
        .format_capabilities
        .iter()
        .filter_map(|entry| {
            let format = match entry.format {
                wgpu::TextureFormat::Bgra8Unorm => RenderTargetFormat::Bgra8Unorm,
                wgpu::TextureFormat::Bgra8UnormSrgb => RenderTargetFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Rgba8Unorm => RenderTargetFormat::Rgba8Unorm,
                wgpu::TextureFormat::Rgba8UnormSrgb => RenderTargetFormat::Rgba8UnormSrgb,
                wgpu::TextureFormat::Rgb10a2Unorm => RenderTargetFormat::Rgb10a2Unorm,
                wgpu::TextureFormat::Rgba16Float => RenderTargetFormat::Rgba16Float,
                _ => return None,
            };
            let mut color_spaces = Vec::new();
            if entry.color_spaces.contains(wgpu::SurfaceColorSpaces::SRGB) {
                color_spaces.push(SurfaceColorSpaceKind::Srgb);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::BT2100_PQ)
            {
                color_spaces.push(SurfaceColorSpaceKind::Bt2100Pq);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::BT2100_HLG)
            {
                color_spaces.push(SurfaceColorSpaceKind::Bt2100Hlg);
            }
            if entry
                .color_spaces
                .contains(wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR)
            {
                color_spaces.push(SurfaceColorSpaceKind::ExtendedSrgbLinear);
            }
            Some(SurfaceFormatCapability {
                format,
                color_spaces,
            })
        })
        .collect();
    SurfaceCapabilitiesInfo {
        format_capabilities,
    }
}

#[cfg(not(windows))]
fn render_target_format_to_wgpu(format: RenderTargetFormat) -> wgpu::TextureFormat {
    match format {
        RenderTargetFormat::Bgra8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        RenderTargetFormat::Bgra8UnormSrgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        RenderTargetFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        RenderTargetFormat::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderTargetFormat::Rgb10a2Unorm => wgpu::TextureFormat::Rgb10a2Unorm,
        RenderTargetFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
    }
}

#[cfg(not(windows))]
fn surface_color_space_to_wgpu(color_space: SurfaceColorSpaceKind) -> wgpu::SurfaceColorSpace {
    match color_space {
        SurfaceColorSpaceKind::Srgb => wgpu::SurfaceColorSpace::Srgb,
        SurfaceColorSpaceKind::Bt2100Pq => wgpu::SurfaceColorSpace::Bt2100Pq,
        SurfaceColorSpaceKind::Bt2100Hlg => wgpu::SurfaceColorSpace::Bt2100Hlg,
        SurfaceColorSpaceKind::ExtendedSrgbLinear => wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
    }
}

#[cfg(not(windows))]
fn wgpu_format_to_render_target_format(format: wgpu::TextureFormat) -> Option<RenderTargetFormat> {
    match format {
        wgpu::TextureFormat::Bgra8Unorm => Some(RenderTargetFormat::Bgra8Unorm),
        wgpu::TextureFormat::Bgra8UnormSrgb => Some(RenderTargetFormat::Bgra8UnormSrgb),
        wgpu::TextureFormat::Rgba8Unorm => Some(RenderTargetFormat::Rgba8Unorm),
        wgpu::TextureFormat::Rgba8UnormSrgb => Some(RenderTargetFormat::Rgba8UnormSrgb),
        wgpu::TextureFormat::Rgb10a2Unorm => Some(RenderTargetFormat::Rgb10a2Unorm),
        wgpu::TextureFormat::Rgba16Float => Some(RenderTargetFormat::Rgba16Float),
        _ => None,
    }
}

#[cfg(not(windows))]
fn wgpu_color_space_to_kind(color_space: wgpu::SurfaceColorSpace) -> SurfaceColorSpaceKind {
    match color_space {
        wgpu::SurfaceColorSpace::Bt2100Pq => SurfaceColorSpaceKind::Bt2100Pq,
        wgpu::SurfaceColorSpace::Bt2100Hlg => SurfaceColorSpaceKind::Bt2100Hlg,
        wgpu::SurfaceColorSpace::ExtendedSrgbLinear => SurfaceColorSpaceKind::ExtendedSrgbLinear,
        _ => SurfaceColorSpaceKind::Srgb,
    }
}
