use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::dpi::PhysicalPosition;
#[cfg(windows)]
use winit::dpi::PhysicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::monitor::MonitorHandle;
use winit::window::{CursorIcon, Window};

use crate::model::PlaybackStatusBadge;
#[cfg(any(not(windows), test))]
use crate::overlay::{is_pos_in_window, TITLE_BAR_HEIGHT_LOGICAL};
use crate::overlay::{HitZone, ResizeEdge};

use super::link::GeometrySpec;

pub(super) fn select_geometry_monitor(
    event_loop: &ActiveEventLoop,
    window: &Window,
    screen_index: Option<usize>,
) -> Option<MonitorHandle> {
    let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    resolve_preferred_monitor(
        false,
        window.current_monitor(),
        screen_index.and_then(|index| monitors.get(index).cloned()),
        monitors.into_iter().next(),
    )
}

/// 実行時のフルスクリーン切替や geometry 再適用（一括整列等）向けのモニター選択。
/// 起動時指定（`--screen`）より現在ウィンドウが表示中のモニターを優先し、
/// 取得できない場合のみ起動時指定・先頭モニターへフォールバックする。
pub(super) fn select_current_monitor(
    event_loop: &ActiveEventLoop,
    window: &Window,
    screen_index: Option<usize>,
) -> Option<MonitorHandle> {
    let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    resolve_preferred_monitor(
        true,
        window.current_monitor(),
        screen_index.and_then(|index| monitors.get(index).cloned()),
        monitors.into_iter().next(),
    )
}

/// 初期配置か実行時操作かに応じて優先するモニターを選ぶ純粋ヘルパ。
pub(super) fn resolve_preferred_monitor<T>(
    prefer_current: bool,
    current_monitor: Option<T>,
    configured_monitor: Option<T>,
    fallback_monitor: Option<T>,
) -> Option<T> {
    if prefer_current {
        current_monitor.or(configured_monitor).or(fallback_monitor)
    } else {
        configured_monitor.or(current_monitor).or(fallback_monitor)
    }
}

pub(super) fn resolve_geometry_position(
    spec: GeometrySpec,
    monitor: &MonitorHandle,
) -> PhysicalPosition<i32> {
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let width = i64::from(spec.width);
    let height = i64::from(spec.height);
    let monitor_x = i64::from(monitor_position.x);
    let monitor_y = i64::from(monitor_position.y);
    let monitor_width = i64::from(monitor_size.width);
    let monitor_height = i64::from(monitor_size.height);
    let x = match spec.x {
        Some(x) if x >= 0 => monitor_x + i64::from(x),
        Some(x) => monitor_x + monitor_width - width + i64::from(x),
        None => monitor_x + (monitor_width - width).max(0) / 2,
    };
    let y = match spec.y {
        Some(y) if y >= 0 => monitor_y + i64::from(y),
        Some(y) => monitor_y + monitor_height - height + i64::from(y),
        None => monitor_y + (monitor_height - height).max(0) / 2,
    };
    PhysicalPosition::new(
        x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    )
}

#[cfg(windows)]
pub(super) fn apply_geometry_to_window(
    window: &Window,
    spec: GeometrySpec,
    monitor: Option<&MonitorHandle>,
) {
    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
    if spec.x.is_some() || spec.y.is_some() {
        if let Some(monitor) = monitor {
            window.set_outer_position(resolve_geometry_position(spec, monitor));
        }
    }
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "64"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    window
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "32"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    u64::from(window)
}

pub(super) fn numeric_window_id(window: &Window) -> Option<u64> {
    let raw = window.window_handle().ok()?.as_raw();
    match raw {
        #[cfg(windows)]
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as u64),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xlib(handle) => Some(xlib_window_id(handle.window)),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xcb(handle) => Some(u64::from(handle.window.get())),
        _ => None,
    }
}

/// ボーダーレス再生窓の最小短辺（論理 px）。
pub const MIN_SHORT_EDGE_LOGICAL: f64 = 160.0;

/// 物理スクリーン座標上の矩形（左上座標と幅高さ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub(super) fn sanitize_dar(dar: f64) -> f64 {
    if dar.is_finite() && dar > 0.01 && dar < 100.0 {
        dar
    } else {
        16.0 / 9.0
    }
}

pub(super) fn sanitize_scale(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.1 {
        scale_factor
    } else {
        1.0
    }
}

fn dar_client_height_bounds(
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
    frame_extra: (i32, i32),
) -> (f64, f64) {
    let dar = sanitize_dar(dar);
    let scale = sanitize_scale(scale_factor);
    let min_short = (MIN_SHORT_EDGE_LOGICAL * scale).round().max(1.0);
    let mut min_h = if dar >= 1.0 {
        min_short
    } else {
        min_short / dar
    };
    let max_h = if let Some(work) = work_area {
        let avail_w = f64::from((work.width - frame_extra.0.max(0)).max(1));
        let avail_h = f64::from((work.height - frame_extra.1.max(0)).max(1));
        avail_h.min(avail_w / dar).max(1.0)
    } else {
        f64::MAX
    };
    if min_h > max_h {
        min_h = max_h;
    }
    (min_h, max_h)
}

/// 比例アンカー方式による非モーダル移動のウィンドウ左上座標を算出する。
/// 異 DPI モニター跨ぎで OS がウィンドウ寸法を変更しても、開始時の掴み比率を維持してピンポンを防ぐ。
pub fn compute_proportional_move_position(
    cursor_px: (i32, i32),
    grab_ratio: (f64, f64),
    current_window_size_px: (i32, i32),
) -> (i32, i32) {
    let rx = grab_ratio.0.clamp(0.0, 1.0);
    let ry = grab_ratio.1.clamp(0.0, 1.0);
    let new_x = (f64::from(cursor_px.0) - rx * f64::from(current_window_size_px.0)).round() as i32;
    let new_y = (f64::from(cursor_px.1) - ry * f64::from(current_window_size_px.1)).round() as i32;
    (new_x, new_y)
}

/// 8 方向 DAR 固定リサイズの新しい外枠矩形を算出する。
///
/// - 4 辺（East / West / North / South）: 対向辺を固定し直交軸の中心を維持する。
/// - 4 隅（NE / NW / SE / SW）: 対向角を固定し `(raw_w, raw_h)` を DAR 対角ベクトル `(dar, 1.0)` へ直交射影する。
/// - 最小短辺 `MIN_SHORT_EDGE_LOGICAL` と作業領域内接上限へクランプし、`--border=yes` 時は外枠差分を加減算する。
#[allow(clippy::too_many_arguments)]
pub fn compute_dar_resize_rect(
    edge: ResizeEdge,
    start_outer: PixelRect,
    frame_extra: (i32, i32),
    start_cursor: (i32, i32),
    cursor: (i32, i32),
    dar: f64,
    scale_factor: f64,
    work_area: PixelRect,
) -> PixelRect {
    let dar = sanitize_dar(dar);
    let extra_w = f64::from(frame_extra.0.max(0));
    let extra_h = f64::from(frame_extra.1.max(0));
    let start_cw = (f64::from(start_outer.width) - extra_w).max(1.0);
    let start_ch = (f64::from(start_outer.height) - extra_h).max(1.0);
    let dx = f64::from(cursor.0 - start_cursor.0);
    let dy = f64::from(cursor.1 - start_cursor.1);

    let raw_ch = match edge {
        ResizeEdge::East => (start_cw + dx) / dar,
        ResizeEdge::West => (start_cw - dx) / dar,
        ResizeEdge::South => start_ch + dy,
        ResizeEdge::North => start_ch - dy,
        ResizeEdge::SouthEast => {
            let rw = start_cw + dx;
            let rh = start_ch + dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::SouthWest => {
            let rw = start_cw - dx;
            let rh = start_ch + dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::NorthEast => {
            let rw = start_cw + dx;
            let rh = start_ch - dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
        ResizeEdge::NorthWest => {
            let rw = start_cw - dx;
            let rh = start_ch - dy;
            (rw * dar + rh) / (dar * dar + 1.0)
        }
    };

    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, Some(work_area), frame_extra);
    let ch = raw_ch.clamp(min_h, max_h);
    let cw = ch * dar;

    let out_w = (cw + extra_w).round().max(1.0) as i32;
    let out_h = (ch + extra_h).round().max(1.0) as i32;

    let start_right = start_outer.x + start_outer.width;
    let start_bottom = start_outer.y + start_outer.height;
    let cx = f64::from(start_outer.x) + f64::from(start_outer.width) * 0.5;
    let cy = f64::from(start_outer.y) + f64::from(start_outer.height) * 0.5;

    let (x, y) = match edge {
        ResizeEdge::East => (start_outer.x, (cy - f64::from(out_h) * 0.5).round() as i32),
        ResizeEdge::West => (
            start_right - out_w,
            (cy - f64::from(out_h) * 0.5).round() as i32,
        ),
        ResizeEdge::South => ((cx - f64::from(out_w) * 0.5).round() as i32, start_outer.y),
        ResizeEdge::North => (
            (cx - f64::from(out_w) * 0.5).round() as i32,
            start_bottom - out_h,
        ),
        ResizeEdge::SouthEast => (start_outer.x, start_outer.y),
        ResizeEdge::SouthWest => (start_right - out_w, start_outer.y),
        ResizeEdge::NorthEast => (start_outer.x, start_bottom - out_h),
        ResizeEdge::NorthWest => (start_right - out_w, start_bottom - out_h),
    };

    PixelRect {
        x,
        y,
        width: out_w,
        height: out_h,
    }
}

/// 基準面積 `reference_area_px` と対象 DAR からクライアント寸法 `(w, h)` を算出する。
pub fn compute_size_for_reference_area(
    reference_area_px: f64,
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
    frame_extra: (i32, i32),
) -> (u32, u32) {
    let dar = sanitize_dar(dar);
    let area = if reference_area_px.is_finite() && reference_area_px > 1.0 {
        reference_area_px
    } else {
        480.0 * 270.0
    };
    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, work_area, frame_extra);
    let ch = (area / dar).sqrt().clamp(min_h, max_h);
    let cw = ch * dar;
    (cw.round().max(1.0) as u32, ch.round().max(1.0) as u32)
}

/// 現在左上座標を基準に、作業領域の右端・下端はみ出しのみをクランプする。
pub fn clamp_position_right_bottom(
    pos: (i32, i32),
    outer_size: (i32, i32),
    work_area: PixelRect,
) -> (i32, i32) {
    let max_x = work_area.x + work_area.width - outer_size.0;
    let max_y = work_area.y + work_area.height - outer_size.1;
    let x = if pos.0 > max_x {
        max_x.max(work_area.x)
    } else {
        pos.0
    };
    let y = if pos.1 > max_y {
        max_y.max(work_area.y)
    } else {
        pos.1
    };
    (x, y)
}

/// 非 Windows 環境の `WindowEvent::Resized` 用 DAR 補正寸法を算出する。
///
/// 変更された軸（水平辺のみ・垂直辺のみ・両軸同時）に応じて基準軸を選び、
/// 最小短辺 `MIN_SHORT_EDGE_LOGICAL` および作業領域内接上限へクランプした `(cw, ch)` を返す。
/// 既に DAR と上下限を満たす場合は `None` を返す。
pub fn compute_non_windows_dar_corrected_size(
    prev_size: Option<(u32, u32)>,
    new_size: (u32, u32),
    dar: f64,
    scale_factor: f64,
    work_area: Option<PixelRect>,
) -> Option<(u32, u32)> {
    if new_size.0 == 0 || new_size.1 == 0 {
        return None;
    }
    let dar = sanitize_dar(dar);
    let (min_h, max_h) = dar_client_height_bounds(dar, scale_factor, work_area, (0, 0));
    let expected_w = (f64::from(new_size.1) * dar).round().max(1.0) as u32;
    let h_f = f64::from(new_size.1);
    let within_bounds = h_f + 1.0 >= min_h && h_f - 1.0 <= max_h;
    if expected_w.abs_diff(new_size.0) <= 2 && within_bounds {
        return None;
    }
    let raw_ch = match prev_size {
        Some((pw, ph)) => {
            let dw = new_size.0.abs_diff(pw);
            let dh = new_size.1.abs_diff(ph);
            if dw > 0 && dh == 0 {
                f64::from(new_size.0) / dar
            } else if dh > 0 && dw == 0 {
                f64::from(new_size.1)
            } else {
                (f64::from(new_size.0) * dar + f64::from(new_size.1)) / (dar * dar + 1.0)
            }
        }
        None => (f64::from(new_size.0) * dar + f64::from(new_size.1)) / (dar * dar + 1.0),
    };
    let ch = raw_ch.clamp(min_h, max_h);
    let cw = (ch * dar).round().max(1.0) as u32;
    let ch = ch.round().max(1.0) as u32;
    ((cw, ch) != new_size).then_some((cw, ch))
}

/// フルスクリーン解除時に `ontop` が有効なままなら `window.set_window_level` の再適用対象とする。
pub(super) fn should_apply_window_level(
    previous_ontop: bool,
    desired_ontop: bool,
    exiting_fullscreen: bool,
) -> bool {
    previous_ontop != desired_ontop || (exiting_fullscreen && desired_ontop)
}

#[cfg(any(not(windows), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NonWindowsResizeAction {
    /// プログラム側リサイズに対する期待 `Resized` を消費完了（`reference_area_px` 不変、`last_inner_size` 更新）。
    ConsumeProgrammatic,
    /// 全画面・最大化・モード遷移中の `Resized` を無視（`pending_dar_correction`・`last_inner_size`・`reference_area_px` すべて不変）。
    IgnoreModeTransition,
    /// 映像 DAR 未確定（未ロード）時の `Resized` をそのまま受理（`reference_area_px` 不変、`last_inner_size` 更新）。
    RecordWithoutDarCorrection,
    /// ユーザー手動リサイズとして DAR 補正と `reference_area_px` 更新を行う。
    ApplyUserResize,
}

#[cfg(any(not(windows), test))]
pub(super) fn decide_non_windows_resize_action(
    pending_programmatic: Option<(u32, u32)>,
    new_size: (u32, u32),
    in_fullscreen_or_maximized: bool,
    mode_change_pending: bool,
    has_known_video_dar: bool,
) -> NonWindowsResizeAction {
    let matched_pending = pending_programmatic
        .is_some_and(|exp| exp.0.abs_diff(new_size.0) <= 2 && exp.1.abs_diff(new_size.1) <= 2);
    if matched_pending {
        return NonWindowsResizeAction::ConsumeProgrammatic;
    }
    if in_fullscreen_or_maximized || mode_change_pending {
        return NonWindowsResizeAction::IgnoreModeTransition;
    }
    if !has_known_video_dar {
        return NonWindowsResizeAction::RecordWithoutDarCorrection;
    }
    NonWindowsResizeAction::ApplyUserResize
}

#[cfg(any(not(windows), test))]
pub(super) fn should_clear_hover_after_geometry_change(
    mode_changed: bool,
    last_cursor_logical: Option<(f64, f64)>,
    win_size_logical: (f64, f64),
    button_pressed: bool,
) -> bool {
    if button_pressed {
        return false;
    }
    if mode_changed {
        return true;
    }
    match last_cursor_logical {
        Some(pos) => !is_pos_in_window(pos, win_size_logical) || pos.1 > TITLE_BAR_HEIGHT_LOGICAL,
        None => true,
    }
}

/// フルスクリーン解除後に最前面（Windows は `HWND_TOPMOST` 直接再適用）を再適用すべきか判定する。
/// `winit 0.30` の Windows 実装は内部 `WindowFlags` 差分が空だと `SetWindowPos` を省略するため、
/// `ontop` が既に有効なフルスクリーン解除では Win32 API での直接再適用が必要になる。
pub(super) fn should_reapply_topmost_on_fullscreen_exit(
    desired_ontop: bool,
    exiting_fullscreen: bool,
) -> bool {
    exiting_fullscreen && desired_ontop
}

/// 予定起床由来の再描画で新規フレームが未到達かつ現行フレームが既にサーフェスへ提示済みの場合、
/// 同一フレームの重複 `Present`（1 VBlank 占有による次フレーム遅延）を抑止すべきか判定する。
pub(super) fn should_skip_redundant_present(
    scheduled_only: bool,
    has_new_frame: bool,
    current_frame_presented: bool,
    surface_cleared: bool,
) -> bool {
    scheduled_only && !has_new_frame && current_frame_presented && !surface_cleared
}

pub(super) fn cursor_icon_for_hit(hit: HitZone) -> CursorIcon {
    match hit {
        HitZone::Resize(ResizeEdge::North | ResizeEdge::South) => CursorIcon::NsResize,
        HitZone::Resize(ResizeEdge::East | ResizeEdge::West) => CursorIcon::EwResize,
        HitZone::Resize(ResizeEdge::NorthEast | ResizeEdge::SouthWest) => CursorIcon::NeswResize,
        HitZone::Resize(ResizeEdge::NorthWest | ResizeEdge::SouthEast) => CursorIcon::NwseResize,
        HitZone::TitleBarButton(_) | HitZone::ControlBarWidget(_) | HitZone::PopoverItem(_) => {
            CursorIcon::Pointer
        }
        HitZone::TitleBarDrag
        | HitZone::ControlBarBackground
        | HitZone::PopoverBackground
        | HitZone::VideoCanvas => CursorIcon::Default,
    }
}

/// 映像領域上でカーソルが静止してからオーバーレイを自動非表示にするまでの待機時間。
pub(super) const OVERLAY_AUTO_HIDE_DELAY: Duration = Duration::from_millis(2500);

/// シークバードラッグ中の連続 `SeekAbsolute` 送出を間引く最小間隔。
pub(super) const SEEK_DRAG_THROTTLE_INTERVAL: Duration = Duration::from_millis(60);

/// リサイズ時の非ブロッキング `FRAME_LATENCY_WAITABLE_OBJECT` 延期の上限時間。
/// この上限に達したら GPU 待機へフォールバックして確実にリサイズを完了させる。
#[cfg(any(windows, test))]
pub(super) const RESIZE_WAITABLE_FALLBACK_MAX: Duration = Duration::from_millis(32);

/// リサイズ延期時の次回再試行までの最小間隔。
#[cfg(any(windows, test))]
pub(super) const RESIZE_RETRY_INTERVAL: Duration = Duration::from_millis(2);

/// 非モーダルドラッグ（移動・リサイズ）中の高頻度カーソル移動イベントを
/// `about_to_wait` / `Released` 単位の 1 回へコアレスし、同値矩形の再適用を抑止する状態器。
#[cfg(any(windows, test))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct DragCoalescer {
    pending: bool,
    last_applied: Option<PixelRect>,
}

#[cfg(any(windows, test))]
impl DragCoalescer {
    pub(super) fn start(&mut self, initial_rect: Option<PixelRect>) {
        self.pending = false;
        self.last_applied = initial_rect;
    }

    pub(super) fn mark_pending(&mut self) {
        self.pending = true;
    }

    pub(super) fn reset(&mut self) {
        self.pending = false;
        self.last_applied = None;
    }

    /// 保留中のドラッグ更新を評価する。
    /// `force == false` かつ未保留なら何もしない。
    /// 保留を消費した上で `compute_rect()` を呼び、直前適用矩形と異なる場合のみ `Some(rect)` を返す。
    pub(super) fn take_update<F>(&mut self, force: bool, compute_rect: F) -> Option<PixelRect>
    where
        F: FnOnce() -> Option<PixelRect>,
    {
        if !force && !self.pending {
            return None;
        }
        self.pending = false;
        let next_rect = compute_rect()?;
        if self.last_applied == Some(next_rect) {
            return None;
        }
        self.last_applied = Some(next_rect);
        Some(next_rect)
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResizeWaitableDecision {
    /// リサイズを今すぐ実行して描画へ進む（slot 取得成功、または 32 ms 上限到達）。
    Proceed,
    /// `pending_resize` を保持して次回起床まで延期する（既存の未期限切れ deadline は後ろ倒ししない）。
    Defer { next_deadline: Instant },
}

#[cfg(any(windows, test))]
pub(super) fn decide_resize_waitable_step(
    now: Instant,
    slot_acquired: bool,
    pending_since: Option<Instant>,
    existing_deadline: Option<Instant>,
) -> ResizeWaitableDecision {
    if slot_acquired {
        return ResizeWaitableDecision::Proceed;
    }
    let elapsed =
        pending_since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
    if elapsed >= RESIZE_WAITABLE_FALLBACK_MAX {
        return ResizeWaitableDecision::Proceed;
    }
    let next_deadline = match existing_deadline {
        Some(deadline) if deadline > now => deadline,
        _ => now + RESIZE_RETRY_INTERVAL,
    };
    ResizeWaitableDecision::Defer { next_deadline }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowWakeSchedule {
    Wait,
    WakeAt(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResizeRetryScheduleMerge {
    pub(super) schedule: WindowWakeSchedule,
    pub(super) remaining_deadline: Option<Instant>,
    pub(super) trigger_resize_redraw: bool,
}

/// 通常の再生起床スケジュールへリサイズリトライ期限を合流する。
/// - `hidden == true` では再描画抑止・高頻度タイマー抑止の不変条件を守るためスケジュールも期限も変更しない。
/// - `!hidden` かつ期限到達時は期限を消費して `trigger_resize_redraw = true` を返し、
///   元のスケジュール（一時停止中なら `Wait`）を維持することで消化後に即 `Wait` + `timeEndPeriod(1)` へ収束させる。
/// - `!hidden` かつ未到達時は、直前の `redraw()` で DXGI waitable スロットがビジー（`take_due_frame` 前で
///   早期 return する状態）と判明しているため、`base_schedule` が `WakeAt(now)` 等でも 0 ms 間隔の
///   `request_redraw` ビジースピンを起こさず `WakeAt(retry_at)` までクールダウンする。
pub(super) fn merge_resize_retry_schedule(
    now: Instant,
    hidden: bool,
    base_schedule: WindowWakeSchedule,
    retry_deadline: Option<Instant>,
) -> ResizeRetryScheduleMerge {
    if hidden {
        return ResizeRetryScheduleMerge {
            schedule: base_schedule,
            remaining_deadline: retry_deadline,
            trigger_resize_redraw: false,
        };
    }
    let Some(retry_at) = retry_deadline else {
        return ResizeRetryScheduleMerge {
            schedule: base_schedule,
            remaining_deadline: None,
            trigger_resize_redraw: false,
        };
    };
    if retry_at <= now {
        return ResizeRetryScheduleMerge {
            schedule: base_schedule,
            remaining_deadline: None,
            trigger_resize_redraw: true,
        };
    }
    ResizeRetryScheduleMerge {
        schedule: WindowWakeSchedule::WakeAt(retry_at),
        remaining_deadline: Some(retry_at),
        trigger_resize_redraw: false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OverlayHideScheduleMerge {
    pub(super) schedule: WindowWakeSchedule,
    pub(super) remaining_deadline: Option<Instant>,
    pub(super) expired: bool,
}

/// フレーム／リサイズ起床スケジュール（1ms タイマー判定対象）の後段で、
/// オーバーレイ 2.5 秒自動非表示期限を最終 `ControlFlow` へ合流する。
/// - `hidden == true` では期限を破棄し、`frame_or_resize_schedule` を維持する（再描画要求を発行しない）。
/// - `deadline <= now` なら `expired = true` と `remaining_deadline = None` を返し、元のスケジュールへ戻す。
/// - `deadline > now` なら 1ms タイマーを起動しない最終 `WakeAt` を合流する。
pub(super) fn merge_overlay_hide_schedule(
    now: Instant,
    hidden: bool,
    frame_or_resize_schedule: WindowWakeSchedule,
    hide_deadline: Option<Instant>,
) -> OverlayHideScheduleMerge {
    if hidden {
        return OverlayHideScheduleMerge {
            schedule: frame_or_resize_schedule,
            remaining_deadline: None,
            expired: false,
        };
    }
    let Some(deadline) = hide_deadline else {
        return OverlayHideScheduleMerge {
            schedule: frame_or_resize_schedule,
            remaining_deadline: None,
            expired: false,
        };
    };
    if deadline <= now {
        return OverlayHideScheduleMerge {
            schedule: frame_or_resize_schedule,
            remaining_deadline: None,
            expired: true,
        };
    }
    let schedule = match frame_or_resize_schedule {
        WindowWakeSchedule::Wait => WindowWakeSchedule::WakeAt(deadline),
        WindowWakeSchedule::WakeAt(frame_at) => WindowWakeSchedule::WakeAt(frame_at.min(deadline)),
    };
    OverlayHideScheduleMerge {
        schedule,
        remaining_deadline: Some(deadline),
        expired: false,
    }
}

/// 一時的な状態バッジ（`Buffering` / `Reconnecting`）の表示開始遅延（デバウンス）。
pub(super) const STATUS_BADGE_SHOW_DELAY: Duration = Duration::from_millis(400);

/// 確定表示された一時的な状態バッジの最小表示時間。
pub(super) const STATUS_BADGE_MIN_VISIBLE_DURATION: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusBadgeContext {
    pub(super) window_hidden: bool,
    pub(super) suppress_transient: bool,
    pub(super) boundary_reset: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusBadgeUpdate {
    pub(super) displayed: PlaybackStatusBadge,
    pub(super) next_deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum StatusBadgeState {
    #[default]
    Hidden,
    PendingShow {
        badge: PlaybackStatusBadge,
        show_at: Instant,
    },
    Visible {
        badge: PlaybackStatusBadge,
        hold_until: Instant,
    },
}

/// 状態バッジの短周期明滅を抑止するデバウンス・最小表示時間の状態機械。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StatusBadgeStabilizer {
    state: StatusBadgeState,
}

impl StatusBadgeStabilizer {
    pub(super) fn update(
        &mut self,
        now: Instant,
        raw: PlaybackStatusBadge,
        ctx: StatusBadgeContext,
    ) -> StatusBadgeUpdate {
        if ctx.window_hidden {
            self.state = StatusBadgeState::Hidden;
            return StatusBadgeUpdate {
                displayed: PlaybackStatusBadge::None,
                next_deadline: None,
            };
        }
        if raw == PlaybackStatusBadge::Error {
            self.state = StatusBadgeState::Visible {
                badge: PlaybackStatusBadge::Error,
                hold_until: now,
            };
            return StatusBadgeUpdate {
                displayed: PlaybackStatusBadge::Error,
                next_deadline: None,
            };
        }
        if ctx.suppress_transient {
            self.state = StatusBadgeState::Hidden;
            return StatusBadgeUpdate {
                displayed: PlaybackStatusBadge::None,
                next_deadline: None,
            };
        }
        if ctx.boundary_reset {
            self.state = StatusBadgeState::Hidden;
        }
        match (self.state, raw) {
            (StatusBadgeState::Hidden, PlaybackStatusBadge::None) => StatusBadgeUpdate {
                displayed: PlaybackStatusBadge::None,
                next_deadline: None,
            },
            (StatusBadgeState::Hidden, badge) => {
                let show_at = now + STATUS_BADGE_SHOW_DELAY;
                self.state = StatusBadgeState::PendingShow { badge, show_at };
                StatusBadgeUpdate {
                    displayed: PlaybackStatusBadge::None,
                    next_deadline: Some(show_at),
                }
            }
            (StatusBadgeState::PendingShow { .. }, PlaybackStatusBadge::None) => {
                self.state = StatusBadgeState::Hidden;
                StatusBadgeUpdate {
                    displayed: PlaybackStatusBadge::None,
                    next_deadline: None,
                }
            }
            (
                StatusBadgeState::PendingShow {
                    badge: cur,
                    show_at,
                },
                badge,
            ) => {
                if now >= show_at {
                    let hold_until = now + STATUS_BADGE_MIN_VISIBLE_DURATION;
                    self.state = StatusBadgeState::Visible { badge, hold_until };
                    StatusBadgeUpdate {
                        displayed: badge,
                        next_deadline: None,
                    }
                } else {
                    if cur != badge {
                        // 昇格・変化しても show_at は後ろ倒ししない。
                        self.state = StatusBadgeState::PendingShow { badge, show_at };
                    }
                    StatusBadgeUpdate {
                        displayed: PlaybackStatusBadge::None,
                        next_deadline: Some(show_at),
                    }
                }
            }
            (
                StatusBadgeState::Visible {
                    badge: cur,
                    hold_until,
                },
                PlaybackStatusBadge::None,
            ) => {
                if cur == PlaybackStatusBadge::Error || now >= hold_until {
                    self.state = StatusBadgeState::Hidden;
                    StatusBadgeUpdate {
                        displayed: PlaybackStatusBadge::None,
                        next_deadline: None,
                    }
                } else {
                    StatusBadgeUpdate {
                        displayed: cur,
                        next_deadline: Some(hold_until),
                    }
                }
            }
            (
                StatusBadgeState::Visible {
                    badge: cur,
                    hold_until,
                },
                badge,
            ) => {
                if cur == PlaybackStatusBadge::Error {
                    // Error 解除直後は下位状態へ即座に再評価する。
                    let show_at = now + STATUS_BADGE_SHOW_DELAY;
                    self.state = StatusBadgeState::PendingShow { badge, show_at };
                    StatusBadgeUpdate {
                        displayed: PlaybackStatusBadge::None,
                        next_deadline: Some(show_at),
                    }
                } else {
                    if cur != badge {
                        self.state = StatusBadgeState::Visible { badge, hold_until };
                    }
                    // 継続中は next_deadline = None として ControlFlow::Wait (0.0 Hz) へ収束させる。
                    StatusBadgeUpdate {
                        displayed: badge,
                        next_deadline: None,
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusBadgeScheduleMerge {
    pub(super) schedule: WindowWakeSchedule,
    pub(super) remaining_deadline: Option<Instant>,
    pub(super) expired: bool,
}

/// 状態バッジのデバウンス／最小表示期限を 1ms タイマー対象外の最終 `ControlFlow` へワンショット合流する。
pub(super) fn merge_status_badge_schedule(
    now: Instant,
    hidden: bool,
    base_schedule: WindowWakeSchedule,
    badge_deadline: Option<Instant>,
) -> StatusBadgeScheduleMerge {
    let merged = merge_overlay_hide_schedule(now, hidden, base_schedule, badge_deadline);
    StatusBadgeScheduleMerge {
        schedule: merged.schedule,
        remaining_deadline: merged.remaining_deadline,
        expired: merged.expired,
    }
}
