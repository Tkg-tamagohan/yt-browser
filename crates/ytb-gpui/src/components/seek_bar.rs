//! 自前シークバー（ドラッグプレビュー・キーボード 5s/Home/End・SponsorBlock 区間帯とツールチップ）。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    canvas, div, prelude::*, px, relative, rgb, App, Context, EventEmitter, FocusHandle, Focusable,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    Window,
};

use crate::i18n::{sponsor_action_label, sponsor_category_label, t, Language};
use crate::logic::format::fmt_duration;
use crate::logic::seek::{
    position_for_ratio, ratio_for_position, ratio_from_pointer_x, seek_target_for_key,
    segment_at_position, segment_band, sponsor_category_color, visible_segments, SponsorSegment,
};
use crate::theme::{ResolvedTheme, Theme};

/// シークバー全体の固定高（行 1: 16px + 行間: 4px + トラック: 14px = 34px）。
pub const SEEK_BAR_TOTAL_HEIGHT_PX: f32 = 34.0;
const SEEK_BAR_LABEL_ROW_HEIGHT_PX: f32 = 16.0;
const SEEK_BAR_GAP_PX: f32 = 4.0;
const SEEK_BAR_TRACK_HEIGHT_PX: f32 = 14.0;

/// シークバーからの発火イベント。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SeekBarEvent {
    Seek(f64),
    Focus,
}

/// プレイヤー 1 台分のシークバー Entity。
pub struct SeekBar {
    focus_handle: FocusHandle,
    theme: Theme,
    lang: Language,
    position: f64,
    /// 最後に通知・描画した再生位置（累積サブピクセル変化の判定基準）。
    last_rendered_position: f64,
    duration: f64,
    segments: Vec<SponsorSegment>,
    show_segments: bool,
    dragging: bool,
    drag_ratio: f64,
    hover_ratio: Option<f64>,
    track_bounds: Rc<Cell<Option<(f32, f32)>>>,
}

impl EventEmitter<SeekBarEvent> for SeekBar {}

impl Focusable for SeekBar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SeekBar {
    pub fn new(cx: &mut Context<Self>, theme: Theme, lang: Language, show_segments: bool) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            theme,
            lang,
            position: 0.0,
            last_rendered_position: 0.0,
            duration: 0.0,
            segments: Vec::new(),
            show_segments,
            dragging: false,
            drag_ratio: 0.0,
            hover_ratio: None,
            track_bounds: Rc::new(Cell::new(None)),
        }
    }

    /// 非表示タブ時の無通知状態同期（`GPUI-OPT-04`）。
    pub fn update_state_silent(
        &mut self,
        position: f64,
        duration: f64,
        theme: Theme,
        show_segments: bool,
    ) {
        self.position = position;
        self.duration = duration;
        self.theme = theme;
        self.show_segments = show_segments;
    }

    /// 非表示タブ時の無通知 SponsorBlock 区間同期（`GPUI-OPT-04`）。
    pub fn set_segments_silent(&mut self, segments: Vec<SponsorSegment>) {
        self.segments = segments;
    }

    pub fn update_state(
        &mut self,
        position: f64,
        duration: f64,
        theme: Theme,
        show_segments: bool,
        cx: &mut Context<Self>,
    ) {
        if self.position.to_bits() == position.to_bits()
            && self.duration.to_bits() == duration.to_bits()
            && self.theme.kind == theme.kind
            && self.show_segments == show_segments
        {
            return;
        }
        let should_notify = seek_bar_should_notify(
            self.last_rendered_position,
            self.duration,
            self.theme.kind,
            self.show_segments,
            position,
            duration,
            theme.kind,
            show_segments,
            self.dragging,
            self.track_bounds.get(),
        );
        self.position = position;
        self.duration = duration;
        self.theme = theme;
        self.show_segments = show_segments;
        if should_notify {
            self.last_rendered_position = position;
            cx.notify();
        }
    }

    pub fn set_lang(&mut self, lang: Language, cx: &mut Context<Self>) {
        self.lang = lang;
        cx.notify();
    }

    pub fn set_segments(&mut self, segments: Vec<SponsorSegment>, cx: &mut Context<Self>) {
        self.segments = segments;
        cx.notify();
    }

    fn has_valid_duration(&self) -> bool {
        is_valid_duration(self.duration)
    }

    fn pointer_ratio(&self, x: f32) -> Option<f64> {
        pointer_ratio_from_bounds(x, self.track_bounds.get())
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.focus(&self.focus_handle, cx);
        cx.emit(SeekBarEvent::Focus);
        if !self.has_valid_duration() {
            return;
        }
        if let Some(ratio) = self.pointer_ratio(f32::from(ev.position.x)) {
            self.dragging = true;
            self.drag_ratio = ratio;
            self.hover_ratio = Some(ratio);
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        // ドラッグ中は window.on_mouse_event 側で一括追従するため二重通知を抑止する
        if self.dragging {
            return;
        }
        if let Some(ratio) = self.pointer_ratio(f32::from(ev.position.x)) {
            if self.hover_ratio != Some(ratio) {
                self.hover_ratio = Some(ratio);
                cx.notify();
            }
        }
    }

    fn finish_drag(&mut self, ev: &MouseUpEvent, clear_hover: bool, cx: &mut Context<Self>) {
        if self.dragging {
            self.dragging = false;
            if let Some(ratio) = self.pointer_ratio(f32::from(ev.position.x)) {
                self.drag_ratio = ratio;
            }
            if clear_hover {
                self.hover_ratio = None;
            }
            if self.has_valid_duration() {
                let target = position_for_ratio(self.drag_ratio, self.duration);
                self.position = target;
                cx.emit(SeekBarEvent::Seek(target));
            }
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.finish_drag(ev, false, cx);
    }

    fn on_mouse_up_out(&mut self, ev: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.finish_drag(ev, true, cx);
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = seek_target_for_key(&ev.keystroke.key, self.position, self.duration) {
            self.position = target;
            cx.emit(SeekBarEvent::Seek(target));
            cx.notify();
        }
    }
}

impl Render for SeekBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.last_rendered_position = self.position;
        let theme = self.theme;
        let is_focused = self.focus_handle.is_focused(window);
        let ratio = if self.dragging {
            self.drag_ratio
        } else {
            ratio_for_position(self.position, self.duration)
        };
        let shown_pos = if self.dragging {
            position_for_ratio(self.drag_ratio, self.duration)
        } else {
            self.position
        };

        // ホバー中またはドラッグ中のツールチップ（時刻 + SponsorBlock 区間情報）
        let tooltip_text: Option<String> = if self.has_valid_duration() {
            let inspect_ratio = if self.dragging {
                Some(self.drag_ratio)
            } else {
                self.hover_ratio
            };
            inspect_ratio.map(|r| {
                let sec = position_for_ratio(r, self.duration);
                if self.show_segments {
                    if let Some(seg) = segment_at_position(&self.segments, sec) {
                        return format!(
                            "{} · SponsorBlock: {} ({}–{}, {})",
                            fmt_duration(sec),
                            sponsor_category_label(self.lang, &seg.category),
                            fmt_duration(seg.start),
                            fmt_duration(seg.end),
                            sponsor_action_label(self.lang, &seg.action)
                        );
                    }
                }
                fmt_duration(sec)
            })
        } else {
            None
        };

        let bounds_cell = Rc::clone(&self.track_bounds);
        let is_dragging = self.dragging;
        let entity_for_drag = cx.entity().clone();
        let bounds_probe = canvas(
            move |bounds, _, _| {
                bounds_cell.set(Some((
                    f32::from(bounds.origin.x),
                    f32::from(bounds.size.width),
                )));
            },
            move |_, _, window, _cx| {
                // ドラッグ中は 14px トラック上下外へポインタが出てもプレビュー追従を維持する
                if is_dragging {
                    let entity = entity_for_drag.clone();
                    window.on_mouse_event(move |ev: &MouseMoveEvent, _, _, cx| {
                        entity.update(cx, |this, cx| {
                            if this.dragging {
                                if let Some(ratio) = this.pointer_ratio(f32::from(ev.position.x)) {
                                    if (this.drag_ratio - ratio).abs() > f64::EPSILON
                                        || this.hover_ratio != Some(ratio)
                                    {
                                        this.drag_ratio = ratio;
                                        this.hover_ratio = Some(ratio);
                                        cx.notify();
                                    }
                                }
                            }
                        });
                    });
                }
            },
        )
        .absolute()
        .inset_0();

        let mut track = div()
            .id("ytb-seek-track")
            .relative()
            .w_full()
            .h(px(SEEK_BAR_TRACK_HEIGHT_PX))
            .flex()
            .items_center()
            .track_focus(&self.focus_handle)
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered && !this.dragging && this.hover_ratio.is_some() {
                    this.hover_ratio = None;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_out))
            .on_key_down(cx.listener(Self::on_key_down))
            // ベースレール
            .child(
                div()
                    .w_full()
                    .h(px(6.0))
                    .rounded_sm()
                    .bg(theme.bg_inset)
                    .border_1()
                    .border_color(if is_focused {
                        theme.accent
                    } else {
                        theme.border
                    })
                    .overflow_hidden()
                    .relative()
                    // 進捗バー
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(relative(ratio as f32))
                            .bg(theme.accent),
                    ),
            );

        // SponsorBlock 区間帯
        if self.show_segments && self.has_valid_duration() {
            let mut band_layer = div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(4.0))
                .h(px(6.0))
                .overflow_hidden();
            for seg in visible_segments(&self.segments) {
                if let Some(band) = segment_band(seg.start, seg.end, self.duration) {
                    band_layer = band_layer.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative((band.left_pct / 100.0) as f32))
                            .w(relative((band.width_pct / 100.0) as f32))
                            .bg(rgb(sponsor_category_color(&seg.category))),
                    );
                }
            }
            track = track.child(band_layer);
        }

        // つまみ（Thumb）
        track = track
            .child(
                div()
                    .absolute()
                    .left(relative(ratio as f32))
                    .ml(px(-6.0))
                    .w(px(12.0))
                    .h(px(12.0))
                    .rounded_full()
                    .bg(theme.fg)
                    .border_1()
                    .border_color(theme.accent),
            )
            .child(bounds_probe);

        div()
            .w_full()
            .h(px(SEEK_BAR_TOTAL_HEIGHT_PX))
            .flex()
            .flex_col()
            .gap(px(SEEK_BAR_GAP_PX))
            .child(
                div()
                    .w_full()
                    .h(px(SEEK_BAR_LABEL_ROW_HEIGHT_PX))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(div().flex_shrink_0().whitespace_nowrap().child(format!(
                        "{} / {}",
                        fmt_duration(shown_pos),
                        if self.has_valid_duration() {
                            fmt_duration(self.duration)
                        } else {
                            t(self.lang, "player.noDuration").to_string()
                        }
                    )))
                    .when_some(tooltip_text, |el, tip| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.accent)
                                .child(tip),
                        )
                    }),
            )
            .child(track)
    }
}

const SEEK_BAR_MIN_PIXEL_DELTA: f64 = 0.5;

/// `SeekBar::update_state` で `cx.notify()` を発火すべきか判定する純粋関数（`GPUI-OPT-04`）。
///
/// `!dragging` かつ `duration` / `theme` / `show_segments` が不変のとき、
/// `track_bounds` が計測済みなら表示ピクセル変化 `< 0.5 px` で通知を抑止し、
/// 未計測時は `position` 同値比較のみで抑止する。
#[allow(clippy::too_many_arguments)]
fn seek_bar_should_notify(
    prev_rendered_pos: f64,
    prev_duration: f64,
    prev_theme: ResolvedTheme,
    prev_show_segments: bool,
    next_pos: f64,
    next_duration: f64,
    next_theme: ResolvedTheme,
    next_show_segments: bool,
    dragging: bool,
    track_bounds: Option<(f32, f32)>,
) -> bool {
    if dragging
        || prev_duration.to_bits() != next_duration.to_bits()
        || prev_theme != next_theme
        || prev_show_segments != next_show_segments
    {
        return true;
    }
    if prev_rendered_pos.to_bits() == next_pos.to_bits() {
        return false;
    }
    let Some((_, width)) = track_bounds else {
        // track_bounds 未計測時は position 同値比較のみ
        return true;
    };
    if !width.is_finite() || width <= 0.0 || !is_valid_duration(next_duration) {
        return true;
    }
    let prev_ratio = ratio_for_position(prev_rendered_pos, next_duration);
    let next_ratio = ratio_for_position(next_pos, next_duration);
    let px_delta = (next_ratio - prev_ratio).abs() * (width as f64);
    px_delta >= SEEK_BAR_MIN_PIXEL_DELTA
}

fn is_valid_duration(duration: f64) -> bool {
    duration.is_finite() && duration > 0.0
}

fn pointer_ratio_from_bounds(x: f32, bounds: Option<(f32, f32)>) -> Option<f64> {
    let (left, width) = bounds?;
    if !x.is_finite() || !left.is_finite() || !width.is_finite() || width <= 0.0 {
        return None;
    }
    Some(ratio_from_pointer_x(x as f64, left as f64, width as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SB-04: `SeekBar` の非有限 `duration` および非有限・ゼロ幅 `track_bounds` 防御を検証する。
    #[test]
    fn sb_04_seek_bar_non_finite_duration_and_bounds_guards() {
        assert!(!is_valid_duration(0.0));
        assert!(!is_valid_duration(-10.0));
        assert!(!is_valid_duration(f64::NAN));
        assert!(!is_valid_duration(f64::INFINITY));
        assert!(!is_valid_duration(f64::NEG_INFINITY));
        assert!(is_valid_duration(120.0));

        assert_eq!(pointer_ratio_from_bounds(50.0, None), None);
        assert_eq!(pointer_ratio_from_bounds(50.0, Some((10.0, 0.0))), None);
        assert_eq!(pointer_ratio_from_bounds(50.0, Some((10.0, -5.0))), None);
        assert_eq!(
            pointer_ratio_from_bounds(50.0, Some((10.0, f32::NAN))),
            None
        );
        assert_eq!(
            pointer_ratio_from_bounds(50.0, Some((10.0, f32::INFINITY))),
            None
        );
        assert_eq!(
            pointer_ratio_from_bounds(f32::NAN, Some((10.0, 100.0))),
            None
        );
        assert_eq!(
            pointer_ratio_from_bounds(50.0, Some((f32::NEG_INFINITY, 100.0))),
            None
        );
        assert_eq!(
            pointer_ratio_from_bounds(60.0, Some((10.0, 100.0))),
            Some(0.5)
        );
    }

    /// GPUI-OPT-04: `SeekBar` の差分通知ガード（0.5px 閾値・未計測時フォールバック・メタ変更通知）を検証する。
    #[test]
    fn gpui_opt_04_seek_bar_diff_notify_guard() {
        // 全フィールド同値は通知しない
        assert!(!seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            false,
            Some((0.0, 600.0)),
        ));

        // 600px 幅・600s 動画（1s = 1px）: 0.25px 変化は < 0.5px のため抑止
        assert!(!seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.25,
            600.0,
            ResolvedTheme::Dark,
            true,
            false,
            Some((0.0, 600.0)),
        ));

        // 累積変化が 0.5px に達したら通知
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.5,
            600.0,
            ResolvedTheme::Dark,
            true,
            false,
            Some((0.0, 600.0)),
        ));

        // track_bounds 未計測時は position が異なれば通知、同値なら抑止
        assert!(!seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            false,
            None,
        ));
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.1,
            600.0,
            ResolvedTheme::Dark,
            true,
            false,
            None,
        ));

        // duration / theme / show_segments / dragging 変更時はピクセル変化 < 0.5px でも通知
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.1,
            601.0,
            ResolvedTheme::Dark,
            true,
            false,
            Some((0.0, 600.0)),
        ));
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.1,
            600.0,
            ResolvedTheme::Light,
            true,
            false,
            Some((0.0, 600.0)),
        ));
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.1,
            600.0,
            ResolvedTheme::Dark,
            false,
            false,
            Some((0.0, 600.0)),
        ));
        assert!(seek_bar_should_notify(
            10.0,
            600.0,
            ResolvedTheme::Dark,
            true,
            10.1,
            600.0,
            ResolvedTheme::Dark,
            true,
            true,
            Some((0.0, 600.0)),
        ));
    }

    /// SB-LAYOUT-01: `Entity<SeekBar>::cached()` 用の固定高契約（16px + 4px + 14px = 34px）を検証する。
    #[test]
    fn sb_layout_01_fixed_total_height_matches_rows_and_gap() {
        assert_eq!(SEEK_BAR_TOTAL_HEIGHT_PX, 34.0);
        assert_eq!(SEEK_BAR_LABEL_ROW_HEIGHT_PX, 16.0);
        assert_eq!(SEEK_BAR_GAP_PX, 4.0);
        assert_eq!(SEEK_BAR_TRACK_HEIGHT_PX, 14.0);
        assert_eq!(
            SEEK_BAR_LABEL_ROW_HEIGHT_PX + SEEK_BAR_GAP_PX + SEEK_BAR_TRACK_HEIGHT_PX,
            SEEK_BAR_TOTAL_HEIGHT_PX
        );
    }
}
