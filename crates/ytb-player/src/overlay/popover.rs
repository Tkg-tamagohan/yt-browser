//! 単一 `Popover` 階層メニュー（設定ルート・再生速度・字幕・音声出力先）の
//! 視覚キー構築、RGBA8 ラスタライズ、および差分キャッシュ。

use fontdue::Font;

use crate::model::{
    OverlayAudioDevice, OverlayLang, OverlayLoopMode, OverlayQualityOption, OverlaySubTrack,
    SidSelection,
};
use crate::subtitle::shared_system_font_for_overlay;

use super::control_bar::{format_speed_label, format_timestamp_seconds, quantize_speed_centi};
use super::layout::{
    effective_overlay_scale, quantize_scale_milli, PopoverItemId, PopoverKind, PopoverLayout,
    POPOVER_PADDING_Y_LOGICAL, POPOVER_ROW_HEIGHT_LOGICAL, POPOVER_SCROLLBAR_MARGIN_LOGICAL,
    POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL, POPOVER_SCROLLBAR_WIDTH_LOGICAL,
};
use super::raster::{
    draw_checkmark_icon, draw_chevron_icon, draw_rounded_rect_sdf, draw_text_in_box,
    truncate_title_with_ellipsis, TextAlign,
};
use super::RenderedOverlay;

/// 再生速度ポップオーバーのプリセット一覧（`ytb-gpui` の速度一覧と一致）。
pub const SPEED_PRESETS: &[f64] = &[0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// `overlay` 層から `window::WindowOverlaySnapshot` を逆参照せずにメニュー構築するための借用ビュー。
#[derive(Debug, Clone, Copy)]
pub struct PopoverData<'a> {
    pub lang: OverlayLang,
    pub is_live: bool,
    pub speed_centi: u16,
    pub sid: SidSelection,
    pub sub_tracks: &'a [OverlaySubTrack],
    pub audio_device: &'a str,
    pub audio_devices: &'a [OverlayAudioDevice],
    pub audio_devices_rev: u64,
    pub audio_devices_loading: bool,
    pub quality_options: &'a [OverlayQualityOption],
    pub quality_options_rev: u64,
    pub loop_mode: OverlayLoopMode,
    pub can_bookmark: bool,
    pub can_chat_popout: bool,
    pub ab_loop_a: Option<f64>,
    pub ab_loop_b: Option<f64>,
}

/// 字幕トラックの表示ラベルを表示言語に応じて生成する。
pub fn format_subtitle_track_label_for_lang(track: &OverlaySubTrack, lang: OverlayLang) -> String {
    let raw_lang = track.language.trim();
    let auto_suffix = match lang {
        OverlayLang::Ja => " (自動)",
        OverlayLang::En => " (Auto)",
    };
    if raw_lang.is_empty() {
        let base = match lang {
            OverlayLang::Ja => format!("トラック {}", track.id),
            OverlayLang::En => format!("Track {}", track.id),
        };
        if track.automatic {
            format!("{base}{auto_suffix}")
        } else {
            base
        }
    } else if track.automatic {
        format!("{raw_lang}{auto_suffix}")
    } else {
        raw_lang.to_string()
    }
}

/// 字幕トラックの表示ラベルを生成する（既定は日本語表記）。
pub fn format_subtitle_track_label(track: &OverlaySubTrack) -> String {
    format_subtitle_track_label_for_lang(track, OverlayLang::Ja)
}

/// ポップオーバー種別と現在の再生メタ情報から全アイテム ID 一覧を構築する。
pub fn build_popover_item_ids(kind: PopoverKind, data: &PopoverData<'_>) -> Vec<PopoverItemId> {
    match kind {
        PopoverKind::SettingsRoot => {
            let mut ids = Vec::with_capacity(9);
            if !data.quality_options.is_empty() {
                ids.push(PopoverItemId::OpenQuality);
            }
            ids.push(PopoverItemId::OpenSpeed);
            ids.push(PopoverItemId::OpenSubtitle);
            ids.push(PopoverItemId::OpenAudioDevice);
            ids.push(PopoverItemId::CycleLoop);
            if !data.is_live {
                ids.push(PopoverItemId::CycleAbLoop);
            }
            ids.push(PopoverItemId::CopyLink);
            if data.can_bookmark {
                ids.push(PopoverItemId::AddBookmark);
            }
            if data.can_chat_popout {
                ids.push(PopoverItemId::ChatPopout);
            }
            ids
        }
        PopoverKind::Quality => {
            if data.quality_options.is_empty() {
                return Vec::new();
            }
            let opt_count = data.quality_options.len().min(u16::MAX as usize);
            let mut ids = Vec::with_capacity(opt_count + 1);
            ids.push(PopoverItemId::BackToSettings);
            for idx in 0..opt_count {
                ids.push(PopoverItemId::QualityOption {
                    rev: data.quality_options_rev,
                    index: idx as u16,
                });
            }
            ids
        }
        PopoverKind::Speed => {
            let mut ids = Vec::with_capacity(SPEED_PRESETS.len() + 1);
            ids.push(PopoverItemId::BackToSettings);
            for &s in SPEED_PRESETS {
                ids.push(PopoverItemId::Speed(quantize_speed_centi(s)));
            }
            ids
        }
        PopoverKind::Subtitle => {
            let mut ids = Vec::with_capacity(data.sub_tracks.len() + 3);
            ids.push(PopoverItemId::BackToSettings);
            ids.push(PopoverItemId::SubtitleNo);
            ids.push(PopoverItemId::SubtitleAuto);
            for track in data.sub_tracks {
                ids.push(PopoverItemId::SubtitleTrack(track.id));
            }
            ids
        }
        PopoverKind::AudioDevice => {
            let dev_count = data.audio_devices.len().min(u16::MAX as usize);
            let mut ids = Vec::with_capacity(dev_count + 3);
            ids.push(PopoverItemId::BackToSettings);
            ids.push(PopoverItemId::AudioDeviceRefresh);
            ids.push(PopoverItemId::AudioDeviceAuto);
            for idx in 0..dev_count {
                ids.push(PopoverItemId::AudioDevice {
                    rev: data.audio_devices_rev,
                    index: idx as u16,
                });
            }
            ids
        }
    }
}

/// 現在の再生速度または `SidSelection` に対応する選択済みポップオーバー項目を返す。
pub fn selected_popover_item(
    kind: PopoverKind,
    speed_centi: u16,
    sid: SidSelection,
) -> Option<PopoverItemId> {
    match kind {
        PopoverKind::Speed => SPEED_PRESETS
            .iter()
            .map(|&s| quantize_speed_centi(s))
            .min_by_key(|&preset| preset.abs_diff(speed_centi))
            .filter(|&preset| preset.abs_diff(speed_centi) <= 1)
            .map(PopoverItemId::Speed),
        PopoverKind::Subtitle => Some(match sid {
            SidSelection::No => PopoverItemId::SubtitleNo,
            SidSelection::Auto => PopoverItemId::SubtitleAuto,
            SidSelection::Track(id) => PopoverItemId::SubtitleTrack(id),
        }),
        PopoverKind::SettingsRoot | PopoverKind::Quality | PopoverKind::AudioDevice => None,
    }
}

fn subtitle_summary_label(data: &PopoverData<'_>) -> String {
    match data.sid {
        SidSelection::No => match data.lang {
            OverlayLang::Ja => "なし".to_string(),
            OverlayLang::En => "Off".to_string(),
        },
        SidSelection::Auto => match data.lang {
            OverlayLang::Ja => "自動".to_string(),
            OverlayLang::En => "Auto".to_string(),
        },
        SidSelection::Track(id) => data
            .sub_tracks
            .iter()
            .find(|t| t.id == id)
            .map(|t| format_subtitle_track_label_for_lang(t, data.lang))
            .unwrap_or_else(|| match data.lang {
                OverlayLang::Ja => format!("トラック {id}"),
                OverlayLang::En => format!("Track {id}"),
            }),
    }
}

fn format_loop_mode_label(lang: OverlayLang, mode: OverlayLoopMode) -> &'static str {
    match (lang, mode) {
        (OverlayLang::Ja, OverlayLoopMode::None) => "ループ: なし",
        (OverlayLang::Ja, OverlayLoopMode::All) => "ループ: 全体",
        (OverlayLang::Ja, OverlayLoopMode::One) => "ループ: 1 項目",
        (OverlayLang::En, OverlayLoopMode::None) => "Loop: off",
        (OverlayLang::En, OverlayLoopMode::All) => "Loop: all",
        (OverlayLang::En, OverlayLoopMode::One) => "Loop: one",
    }
}

fn format_ab_loop_label(
    lang: OverlayLang,
    ab_loop_a: Option<f64>,
    ab_loop_b: Option<f64>,
) -> String {
    match (ab_loop_a, ab_loop_b) {
        (None, _) => match lang {
            OverlayLang::Ja => "A-B リピート: A 点を設定".to_string(),
            OverlayLang::En => "A-B Loop: Set A".to_string(),
        },
        (Some(a), None) => {
            let ts = format_timestamp_seconds(a.max(0.0).floor() as u64);
            match lang {
                OverlayLang::Ja => format!("A-B リピート: B 点を設定 ({ts})"),
                OverlayLang::En => format!("A-B Loop: Set B ({ts})"),
            }
        }
        (Some(a), Some(b)) => {
            let ts_a = format_timestamp_seconds(a.max(0.0).floor() as u64);
            let ts_b = format_timestamp_seconds(b.max(0.0).floor() as u64);
            match lang {
                OverlayLang::Ja => format!("A-B リピート: 解除 ({ts_a}-{ts_b})"),
                OverlayLang::En => format!("A-B Loop: Clear ({ts_a}-{ts_b})"),
            }
        }
    }
}

/// ポップオーバー内に現在可視表示される 1 行分の視覚情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopoverVisibleItem {
    pub id: PopoverItemId,
    pub label: String,
    pub selected: bool,
    pub leading_back: bool,
    pub trailing_chevron: bool,
}

/// ポップオーバー描画内容の一意キー（可視行のみを保持して比較コストを有界化する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopoverVisualKey {
    pub kind: PopoverKind,
    pub x_px: i32,
    pub y_px: i32,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_milli: u32,
    pub total_items: usize,
    pub scroll_offset: usize,
    pub items: Vec<PopoverVisibleItem>,
    pub hovered_item: Option<PopoverItemId>,
    pub pressed_item: Option<PopoverItemId>,
}

/// 計算済み `PopoverLayout` と現在状態から `PopoverVisualKey` を構築する。
#[allow(clippy::too_many_arguments)]
pub fn build_popover_visual_key(
    layout: &PopoverLayout,
    surface_width: u32,
    surface_height: u32,
    scale: f64,
    data: &PopoverData<'_>,
    hovered_item: Option<PopoverItemId>,
    pressed_item: Option<PopoverItemId>,
) -> Option<PopoverVisualKey> {
    if surface_width == 0 || surface_height == 0 || layout.items.is_empty() {
        return None;
    }
    let scale_milli = quantize_scale_milli(scale);
    let scale = effective_overlay_scale(scale);
    let x_px = (layout.rect.x * scale)
        .round()
        .clamp(0.0, surface_width.saturating_sub(1) as f64) as i32;
    let y_px = (layout.rect.y * scale)
        .round()
        .clamp(0.0, surface_height.saturating_sub(1) as f64) as i32;
    let max_w = (surface_width as i32 - x_px).max(0) as f64;
    let max_h = (surface_height as i32 - y_px).max(0) as f64;
    let width_px = (layout.rect.width * scale).round().clamp(0.0, max_w) as u32;
    let height_px = (layout.rect.height * scale).round().clamp(0.0, max_h) as u32;
    if width_px == 0 || height_px == 0 {
        return None;
    }

    let selected = selected_popover_item(layout.kind, data.speed_centi, data.sid);
    let mut visible_items = Vec::with_capacity(layout.items.len());
    for item in &layout.items {
        let (label, item_selected, leading_back, trailing_chevron) = match item.id {
            PopoverItemId::BackToSettings => {
                let text = match data.lang {
                    OverlayLang::Ja => "戻る",
                    OverlayLang::En => "Back",
                };
                (text.to_string(), false, true, false)
            }
            PopoverItemId::OpenQuality => {
                let summary = data
                    .quality_options
                    .iter()
                    .find(|opt| opt.selected)
                    .map(|opt| opt.label.as_str());
                let text = match (data.lang, summary) {
                    (OverlayLang::Ja, Some(label)) => format!("画質 ({label})"),
                    (OverlayLang::Ja, None) => "画質".to_string(),
                    (OverlayLang::En, Some(label)) => format!("Quality ({label})"),
                    (OverlayLang::En, None) => "Quality".to_string(),
                };
                (text, false, false, true)
            }
            PopoverItemId::QualityOption { index, .. } => {
                let opt = data.quality_options.get(index as usize);
                let text = match opt {
                    Some(o) => o.label.clone(),
                    None => match data.lang {
                        OverlayLang::Ja => "不明な画質".to_string(),
                        OverlayLang::En => "Unknown quality".to_string(),
                    },
                };
                let is_sel = opt.is_some_and(|o| o.selected);
                (text, is_sel, false, false)
            }
            PopoverItemId::OpenSpeed => {
                let speed = format_speed_label(data.speed_centi);
                let text = match data.lang {
                    OverlayLang::Ja => format!("再生速度 ({speed})"),
                    OverlayLang::En => format!("Speed ({speed})"),
                };
                (text, false, false, true)
            }
            PopoverItemId::OpenSubtitle => {
                let summary = subtitle_summary_label(data);
                let text = match data.lang {
                    OverlayLang::Ja => format!("字幕 ({summary})"),
                    OverlayLang::En => format!("Subtitles ({summary})"),
                };
                (text, false, false, true)
            }
            PopoverItemId::OpenAudioDevice => {
                let text = match data.lang {
                    OverlayLang::Ja => "音声出力先",
                    OverlayLang::En => "Audio output",
                };
                (text.to_string(), false, false, true)
            }
            PopoverItemId::CycleLoop => (
                format_loop_mode_label(data.lang, data.loop_mode).to_string(),
                data.loop_mode != OverlayLoopMode::None,
                false,
                false,
            ),
            PopoverItemId::CycleAbLoop => (
                format_ab_loop_label(data.lang, data.ab_loop_a, data.ab_loop_b),
                data.ab_loop_a.is_some(),
                false,
                false,
            ),
            PopoverItemId::CopyLink => {
                let text = match data.lang {
                    OverlayLang::Ja => "リンクコピー",
                    OverlayLang::En => "Copy link",
                };
                (text.to_string(), false, false, false)
            }
            PopoverItemId::AddBookmark => {
                let text = match data.lang {
                    OverlayLang::Ja => "ブックマーク追加",
                    OverlayLang::En => "Add bookmark",
                };
                (text.to_string(), false, false, false)
            }
            PopoverItemId::ChatPopout => {
                let text = match data.lang {
                    OverlayLang::Ja => "チャットをポップアウト",
                    OverlayLang::En => "Pop out chat",
                };
                (text.to_string(), false, false, false)
            }
            PopoverItemId::Speed(centi) => (
                format_speed_label(centi),
                selected == Some(item.id),
                false,
                false,
            ),
            PopoverItemId::SubtitleNo => {
                let text = match data.lang {
                    OverlayLang::Ja => "なし",
                    OverlayLang::En => "Off",
                };
                (text.to_string(), selected == Some(item.id), false, false)
            }
            PopoverItemId::SubtitleAuto => {
                let text = match data.lang {
                    OverlayLang::Ja => "自動",
                    OverlayLang::En => "Auto",
                };
                (text.to_string(), selected == Some(item.id), false, false)
            }
            PopoverItemId::SubtitleTrack(id) => {
                let text = data
                    .sub_tracks
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| format_subtitle_track_label_for_lang(t, data.lang))
                    .unwrap_or_else(|| match data.lang {
                        OverlayLang::Ja => format!("トラック {id}"),
                        OverlayLang::En => format!("Track {id}"),
                    });
                (text, selected == Some(item.id), false, false)
            }
            PopoverItemId::AudioDeviceRefresh => {
                let text = match (data.lang, data.audio_devices_loading) {
                    (OverlayLang::Ja, true) => "読み込み中...",
                    (OverlayLang::Ja, false) => "再読み込み",
                    (OverlayLang::En, true) => "Loading...",
                    (OverlayLang::En, false) => "Reload",
                };
                (text.to_string(), false, false, false)
            }
            PopoverItemId::AudioDeviceAuto => {
                let text = match data.lang {
                    OverlayLang::Ja => "自動 (既定)",
                    OverlayLang::En => "Auto (default)",
                };
                let is_sel = data.audio_device.is_empty() || data.audio_device == "auto";
                (text.to_string(), is_sel, false, false)
            }
            PopoverItemId::AudioDevice { index, .. } => {
                let dev = data.audio_devices.get(index as usize);
                let text = match dev {
                    Some(d) if !d.description.trim().is_empty() => d.description.clone(),
                    Some(d) => d.name.clone(),
                    None => match data.lang {
                        OverlayLang::Ja => "不明なデバイス".to_string(),
                        OverlayLang::En => "Unknown device".to_string(),
                    },
                };
                let is_sel = dev.is_some_and(|d| d.name == data.audio_device);
                (text, is_sel, false, false)
            }
        };
        visible_items.push(PopoverVisibleItem {
            id: item.id,
            label,
            selected: item_selected,
            leading_back,
            trailing_chevron,
        });
    }

    Some(PopoverVisualKey {
        kind: layout.kind,
        x_px,
        y_px,
        width_px,
        height_px,
        scale_milli,
        total_items: layout.total_items,
        scroll_offset: layout.scroll_offset,
        items: visible_items,
        hovered_item,
        pressed_item,
    })
}

/// ポップオーバーの RGBA8 CPU ラスタライズ結果と差分キャッシュを保持する。
#[derive(Debug, Default)]
pub struct PopoverOverlayCache {
    last_key: Option<PopoverVisualKey>,
    last_font_ready: bool,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    revision: u64,
    rasterize_count: u64,
}

impl PopoverOverlayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 累計再ラスタライズ回数を返す（キャッシュ検証用）。
    pub fn rasterize_count(&self) -> u64 {
        self.rasterize_count
    }

    /// 最後に描画した視覚キーを返す。
    pub fn last_key(&self) -> Option<&PopoverVisualKey> {
        self.last_key.as_ref()
    }

    /// キーが一致すればキャッシュを返し、変化時のみ RGBA8 バッファを再生成して `revision` を進める。
    pub fn ensure_rendered(&mut self, key: PopoverVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Owned(key))
    }

    /// 参照渡し版。キャッシュ命中時は `PopoverVisualKey` のクローンなしで既存バッファを返す。
    pub fn ensure_rendered_ref(&mut self, key: &PopoverVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Borrowed(key))
    }

    fn ensure_rendered_impl(
        &mut self,
        key: std::borrow::Cow<'_, PopoverVisualKey>,
    ) -> Option<RenderedOverlay<'_>> {
        if key.width_px == 0 || key.height_px == 0 || key.items.is_empty() {
            return None;
        }
        let font = shared_system_font_for_overlay();
        let font_ready = font.is_some();
        if self.last_key.as_ref() == Some(key.as_ref())
            && self.last_font_ready == font_ready
            && !self.rgba.is_empty()
        {
            return Some(RenderedOverlay {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
                revision: self.revision,
            });
        }
        let width = key.width_px;
        let height = key.height_px;
        let byte_len = width as usize * height as usize * 4;
        self.rgba.resize(byte_len, 0);
        rasterize_popover(&mut self.rgba, key.as_ref(), font.as_deref());
        self.width = width;
        self.height = height;
        self.revision = self.revision.wrapping_add(1).max(1);
        self.rasterize_count += 1;
        self.last_font_ready = font_ready;
        self.last_key = Some(key.into_owned());
        Some(RenderedOverlay {
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
            revision: self.revision,
        })
    }
}

fn rasterize_popover(buf: &mut [u8], key: &PopoverVisualKey, font: Option<&Font>) {
    buf.fill(0);
    let w = key.width_px as usize;
    let h = key.height_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let s = scale as f32;

    // 1) 角丸ダークパネル背景 + 細線枠
    let radius = (6.0 * s).min(w as f32 * 0.25).min(h as f32 * 0.25);
    draw_rounded_rect_sdf(
        buf,
        w,
        h,
        0.0,
        0.0,
        w as f32,
        h as f32,
        radius,
        [1.0, 1.0, 1.0, 0.16],
    );
    let border = (1.0 * s).max(1.0);
    if (w as f32) > border * 2.0 && (h as f32) > border * 2.0 {
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            border,
            border,
            w as f32 - border * 2.0,
            h as f32 - border * 2.0,
            (radius - border).max(1.0),
            [20.0 / 255.0, 20.0 / 255.0, 24.0 / 255.0, 0.95],
        );
    }

    let pad_y = (POPOVER_PADDING_Y_LOGICAL * scale) as f32;
    let row_h = (POPOVER_ROW_HEIGHT_LOGICAL * scale) as f32;
    let visible_count = key.items.len();
    let has_scrollbar = key.total_items > visible_count && visible_count > 0;
    let sb_w = (POPOVER_SCROLLBAR_WIDTH_LOGICAL * scale) as f32;
    let sb_margin = (POPOVER_SCROLLBAR_MARGIN_LOGICAL * scale) as f32;
    let sb_x = (w as f32 - sb_margin - sb_w).max(0.0);

    // 2) スクロールバー（全件数 > 可視件数のときのみ右端へ描画）
    if has_scrollbar {
        let track_y = pad_y + 2.0 * s;
        let track_h = (h as f32 - track_y * 2.0).max(8.0 * s);
        let sb_r = sb_w * 0.5;
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            sb_x,
            track_y,
            sb_w,
            track_h,
            sb_r,
            [1.0, 1.0, 1.0, 0.10],
        );
        let max_scroll = key.total_items.saturating_sub(visible_count).max(1);
        let ratio = (visible_count as f32 / key.total_items as f32).clamp(0.05, 1.0);
        let thumb_h = (track_h * ratio).max(14.0 * s).min(track_h);
        let scroll_t =
            (key.scroll_offset.min(max_scroll) as f32 / max_scroll as f32).clamp(0.0, 1.0);
        let thumb_y = track_y + (track_h - thumb_h) * scroll_t;
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            sb_x,
            thumb_y,
            sb_w,
            thumb_h,
            sb_r,
            [1.0, 1.0, 1.0, 0.52],
        );
    }

    // 3) 可視アイテム行の描画（ホバー / 押下 / 選択チェックマーク / 末尾 … 省略）
    let font_size = (12.0 * s).clamp(10.0, 28.0);
    let row_x = 4.0 * s;
    let content_right = if has_scrollbar {
        (sb_x - (POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL * scale) as f32).max(row_x)
    } else {
        (w as f32 - 4.0 * s).max(row_x)
    };
    let row_w = (content_right - row_x).max(0.0);

    for (idx, item) in key.items.iter().enumerate() {
        let row_y = pad_y + idx as f32 * row_h;
        let hovered = key.hovered_item == Some(item.id);
        let pressed = key.pressed_item == Some(item.id);

        if pressed {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [1.0, 1.0, 1.0, 0.24],
            );
        } else if hovered {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [1.0, 1.0, 1.0, 0.14],
            );
        } else if item.selected {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.22],
            );
        }

        if item.leading_back {
            draw_chevron_icon(
                buf,
                w,
                h,
                row_x + 11.0 * s,
                row_y + row_h * 0.5,
                s,
                true,
                if hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [228.0 / 255.0, 228.0 / 255.0, 236.0 / 255.0, 0.92]
                },
            );
        } else if item.selected {
            draw_checkmark_icon(
                buf,
                w,
                h,
                row_x + 11.0 * s,
                row_y + row_h * 0.5,
                s,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.98],
            );
        }

        let chevron_reserve = if item.trailing_chevron { 16.0 * s } else { 0.0 };
        if item.trailing_chevron {
            draw_chevron_icon(
                buf,
                w,
                h,
                content_right - 9.0 * s,
                row_y + row_h * 0.5,
                s,
                false,
                if hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [200.0 / 255.0, 200.0 / 255.0, 212.0 / 255.0, 0.85]
                },
            );
        }

        if let Some(font) = font {
            let text_x = row_x + 22.0 * s;
            let text_w = (content_right - chevron_reserve - text_x - 6.0 * s).max(0.0);
            if text_w > 0.0 {
                let display = truncate_title_with_ellipsis(font, &item.label, font_size, text_w);
                let text_color = if item.selected || hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [228.0 / 255.0, 228.0 / 255.0, 236.0 / 255.0, 0.92]
                };
                draw_text_in_box(
                    buf,
                    w,
                    h,
                    font,
                    &display,
                    font_size,
                    text_x,
                    row_y,
                    text_w,
                    row_h,
                    TextAlign::Left,
                    text_color,
                );
            }
        }
    }
}
