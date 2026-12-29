//! プレイヤーカード内の関連動画パネル（`src/lib/RelatedPanel.svelte` 準拠）。
//!
//! - 開く立ち上がりごとに `get_related` を再取得する（キャッシュなし）。
//! - インスタンスごとの世代カウンタ `generation` で開閉連打競合を排除し、
//!   閉じた後に遅れて届いた失敗応答では通知を抑止する。
//! - パネルが開いている間に再生中動画が切り替わっても自動再取得しない現行仕様を維持する。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, IntoElement, SharedString,
    UniformListScrollHandle,
};
use ytb_core::model::{SearchResult, VideoRef};

use crate::components::scrollbar::{ScrollablePane, VerticalScrollbarView};
use crate::components::video_actions::{
    compact_action_chip, video_actions, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbSize, ThumbnailTracker, VideoRowProps, VideoRowSlots,
};
use crate::i18n::{t, Language};
use crate::image_cache::ImageCache;
use crate::logic::feed::PrefetchGuard;
use crate::logic::video_actions::{video_ref_from_search, VideoActionState};
use crate::theme::{Density, DensityMetrics, Theme};

/// 関連動画パネルの仮想リスト最大高さ（px）。
pub const RELATED_PANEL_MAX_HEIGHT_PX: f32 = 320.0;

/// 関連動画パネルのサムネイル先読みウィンドウ上限件数。
pub const RELATED_THUMB_PREFETCH_WINDOW: usize = 24;

/// 関連動画パネルのサムネイル先読み発火バケット幅（行数）。
pub const RELATED_PREFETCH_BUCKET_SIZE: usize = 8;

/// 関連動画パネル仮想リスト 1 行の固定高さ（`uniform_list` 用、px）。
///
/// `ThumbSize::Md`・`dense: true`・最大 2 行タイトル（32px）・1 行補足行（22px）・
/// 行下余白（2px）に加え、最小幅 600px かつ `QueuePanel`（340px）展開時でも
/// `compact_action_chip` 統一の操作列（再生＋ブロック 1 段 + `video_actions` 折り返し最大 2 段 = 計 3 段 74px）が
/// 切れない高さを確保する。
pub const fn related_panel_row_height(
    actions_placement: ActionsPlacement,
    density: Density,
) -> f32 {
    match (actions_placement, density) {
        (ActionsPlacement::Below, Density::Comfortable | Density::Compact) => 148.0,
        (ActionsPlacement::FullWidthBelow, Density::Comfortable) => 164.0,
        (ActionsPlacement::FullWidthBelow, Density::Compact) => 150.0,
        (ActionsPlacement::Side, _) => 84.0,
    }
}

/// 関連動画パネルの仮想リスト表示領域高さ（px、上限 `RELATED_PANEL_MAX_HEIGHT_PX`）。
pub fn related_panel_list_height(item_count: usize, row_height: f32) -> f32 {
    if item_count == 0 || !row_height.is_finite() || row_height <= 0.0 {
        return 0.0;
    }
    (item_count as f32 * row_height).min(RELATED_PANEL_MAX_HEIGHT_PX)
}

/// プレイヤーインスタンス 1 台分の関連動画パネル状態。
pub struct RelatedPanelState {
    pub open: bool,
    pub loading: bool,
    pub items: Vec<SearchResult>,
    pub generation: u64,
    pub video_actions: VideoActionState,
    pub scroll_handle: UniformListScrollHandle,
    pub prefetch_guard: PrefetchGuard,
    pub scrollbar: Option<Entity<VerticalScrollbarView>>,
    pub pane: Option<Entity<ScrollablePane>>,
}

impl Default for RelatedPanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl RelatedPanelState {
    pub fn new() -> Self {
        Self {
            open: false,
            loading: false,
            items: Vec::new(),
            generation: 0,
            // 他ページでの編集を取り込むため resync_on_change = true（RelatedPanel.svelte 準拠）
            video_actions: VideoActionState::new(true),
            scroll_handle: UniformListScrollHandle::new(),
            prefetch_guard: PrefetchGuard::default(),
            scrollbar: None,
            pane: None,
        }
    }

    pub fn new_with_scrollbar(cx: &mut App) -> Self {
        let mut this = Self::new();
        this.scrollbar = Some(cx.new(|_| VerticalScrollbarView::new()));
        this.pane = Some(cx.new(|_| ScrollablePane::new()));
        this
    }

    /// パネルの開閉を切り替える。開いた場合は新世代番号を返して取得を促し、
    /// 閉じた場合は世代を進めて進行中の応答を無効化し `None` を返す。
    pub fn toggle_open(&mut self) -> Option<u64> {
        self.open = !self.open;
        self.generation = self.generation.wrapping_add(1);
        self.prefetch_guard.clear();
        if self.open {
            self.loading = true;
            self.items.clear();
            self.scroll_handle = UniformListScrollHandle::new();
            Some(self.generation)
        } else {
            self.loading = false;
            None
        }
    }

    /// 取得成功応答を反映する。閉鎖済み・旧世代なら破棄して `false` を返す。
    pub fn apply_fetch_ok(&mut self, gen: u64, items: Vec<SearchResult>) -> bool {
        if !self.open || gen != self.generation {
            return false;
        }
        self.items = items;
        self.loading = false;
        self.prefetch_guard.clear();
        true
    }

    /// 取得失敗応答を反映する。
    /// 同一世代かつ現在パネルが開いている場合のみ失敗通知を出すべきとして `true` を返す。
    pub fn apply_fetch_err(&mut self, gen: u64) -> bool {
        if gen != self.generation {
            return false;
        }
        self.items.clear();
        self.loading = false;
        self.prefetch_guard.clear();
        self.open
    }

    /// チャンネルブロック成功時に該当チャンネルの行を一覧から即時除外する。
    pub fn remove_channel(&mut self, channel_id: &str) {
        let prev_len = self.items.len();
        self.items
            .retain(|item| item.channel_id.as_deref() != Some(channel_id));
        if self.items.len() != prev_len {
            self.prefetch_guard.clear();
        }
    }
}

pub type PlayVideoCallback = Rc<dyn Fn(String, &mut gpui::Window, &mut App) + 'static>;
pub type BlockChannelCallback = Rc<dyn Fn(String, String, &mut gpui::Window, &mut App) + 'static>;
pub type VideoToggleCallback = Rc<dyn Fn(VideoRef, bool, &mut gpui::Window, &mut App) + 'static>;
pub type VideoActionCallback = Rc<dyn Fn(VideoRef, &mut gpui::Window, &mut App) + 'static>;
pub type PlaylistButtonMenuCallback =
    Rc<dyn Fn(String, VideoRef, f32, f32, &mut gpui::Window, &mut App) + 'static>;
pub type ContextMenuOpenCallback =
    Rc<dyn Fn(VideoRef, f32, f32, &mut gpui::Window, &mut App) + 'static>;
pub type RelatedHoverCallback = Rc<dyn Fn(String, bool, &mut gpui::Window, &mut App) + 'static>;

/// 関連動画パネル内の行操作コールバック群。
pub struct RelatedPanelCallbacks {
    pub on_play: PlayVideoCallback,
    pub on_block: BlockChannelCallback,
    pub on_toggle_fav: VideoToggleCallback,
    pub on_toggle_playlist_menu: PlaylistButtonMenuCallback,
    pub on_open_context_menu: ContextMenuOpenCallback,
    pub on_toggle_watch_later: VideoToggleCallback,
    pub on_queue_add: VideoActionCallback,
    pub on_queue_play_next: VideoActionCallback,
    pub on_toggle_live_wait: VideoToggleCallback,
    pub on_hover: RelatedHoverCallback,
}

/// 関連動画パネルの 1 行分を描画する（呼び出し側の `virtual_list` から利用）。
#[allow(clippy::too_many_arguments)]
pub fn render_related_row(
    instance_id: u32,
    idx: usize,
    item: &SearchResult,
    state: &RelatedPanelState,
    image_cache: &ImageCache,
    thumbs: &ThumbnailTracker,
    waiting_ids: &HashSet<String>,
    active_menu_trigger_key: Option<&str>,
    selected: bool,
    actions_placement: ActionsPlacement,
    row_height: f32,
    metrics: DensityMetrics,
    theme: Theme,
    lang: Language,
    callbacks: &RelatedPanelCallbacks,
) -> AnyElement {
    let vref = Rc::new(video_ref_from_search(item));
    let vid = item.video_id.clone();
    let faved = state.video_actions.is_faved(&vid);
    let watch_later = state.video_actions.is_watch_later(&vid);
    let waiting = waiting_ids.contains(&vid);
    let trigger_key = format!("rel-{instance_id}-{idx}-{vid}");
    let menu_open_here = active_menu_trigger_key == Some(trigger_key.as_str());

    let thumb = match thumbs.resolve(image_cache, &vid, item.thumbnail_url.as_deref()) {
        crate::components::video_row::ThumbResolve::Ready(img) => Some(img),
        _ => None,
    };

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_btn = vid.clone();

    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = Rc::clone(&vref);

    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&vref);
    let on_pl_menu = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&vref);
    let trigger_for_menu = trigger_key.clone();
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&vref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&vref);
    let on_lw = Rc::clone(&callbacks.on_toggle_live_wait);
    let vref_lw = vref;

    let mut actions_el = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(compact_action_chip(
            SharedString::from(format!("rel-{instance_id}-{idx}-play")),
            SharedString::new_static(t(lang, "search.play")),
            false,
            false,
            false,
            theme,
            move |_, win, cx| on_play_btn(vid_btn.clone(), win, cx),
        ));

    if let Some(ch_id) = item.channel_id.clone() {
        let ch_title = item.channel_title.clone().unwrap_or_else(|| ch_id.clone());
        let on_block = Rc::clone(&callbacks.on_block);
        actions_el = actions_el.child(compact_action_chip(
            SharedString::from(format!("rel-{instance_id}-{idx}-block")),
            SharedString::new_static(t(lang, "search.block")),
            false,
            true,
            false,
            theme,
            move |_, win, cx| on_block(ch_id.clone(), ch_title.clone(), win, cx),
        ));
    }

    actions_el = actions_el.child(video_actions(
        VideoActionsProps {
            id_prefix: SharedString::from(format!("rel-{instance_id}-{idx}")),
            faved,
            watch_later,
            livewait: true,
            waiting,
            menu_open_here,
            theme,
            lang,
        },
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl_menu(trigger_for_menu.clone(), (*vref_pl).clone(), x, y, win, cx);
            }),
            on_toggle_watch_later: Box::new(move |_, win, cx| {
                on_wl((*vref_wl).clone(), watch_later, win, cx);
            }),
            on_queue_add: Box::new(move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx)),
            on_queue_play_next: Box::new(move |_, win, cx| {
                on_qnext((*vref_qnext).clone(), win, cx);
            }),
            on_toggle_live_wait: Some(Box::new(move |_, win, cx| {
                on_lw((*vref_lw).clone(), waiting, win, cx);
            })),
        },
    ));

    let sub_text = item.channel_title.clone().unwrap_or_default();
    let on_hover_row = (item.duration_sec != Some(0)).then(|| {
        let on_hover = Rc::clone(&callbacks.on_hover);
        let vid_hover = item.video_id.clone();
        Box::new(
            move |hovered: &bool, win: &mut gpui::Window, cx: &mut App| {
                on_hover(vid_hover.clone(), *hovered, win, cx);
            },
        ) as crate::components::video_row::RowHoverCallback
    });
    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("rel-{instance_id}-row-{idx}")).into(),
            title: SharedString::from(item.title.clone()),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: true,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: false,
            service_badge: crate::components::video_row::service_badge_for_video_id(
                &item.video_id,
                lang,
            ),
            metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: div()
                .min_w_0()
                .truncate()
                .child(sub_text)
                .into_any_element(),
            actions: actions_el.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref_ctx).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: on_hover_row,
        },
    );

    div()
        .w_full()
        .h(px(row_height))
        .pb(px(2.0))
        .pr(px(10.0))
        .overflow_hidden()
        .child(row)
        .into_any_element()
}

/// 関連動画パネルを描画する。
///
/// `list_el` は `!state.loading && !state.items.is_empty()` のときに
/// 呼び出し側（`ShellView`）が構築した `virtual_list` を受け取る（C-07 層方向遵守）。
pub fn render_related_panel(
    instance_id: u32,
    state: &RelatedPanelState,
    list_el: Option<AnyElement>,
    theme: Theme,
    lang: Language,
) -> impl IntoElement {
    let panel = div()
        .id(("ytb-related-panel", instance_id as usize))
        .p_3()
        .rounded_md()
        .bg(theme.bg_inset)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(SharedString::new_static(t(lang, "related.title"))),
        );

    if state.loading {
        return panel.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(SharedString::new_static(t(lang, "related.loading"))),
        );
    }

    if state.items.is_empty() {
        return panel.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(SharedString::new_static(t(lang, "related.empty"))),
        );
    }

    if let Some(el) = list_el {
        panel.child(el)
    } else {
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_result(video_id: &str, channel_id: Option<&str>) -> SearchResult {
        SearchResult {
            video_id: video_id.to_string(),
            title: format!("Title {video_id}"),
            channel_id: channel_id.map(str::to_string),
            uploader_id: None,
            channel_title: channel_id.map(|c| format!("Ch {c}")),
            duration_sec: Some(60),
            view_count: Some(100),
            thumbnail_url: None,
        }
    }

    /// RP-01: 開閉連打時に旧世代応答を破棄し、閉鎖後に遅れた失敗応答は通知を抑止する。
    #[test]
    fn rp_01_generation_guard_and_closed_error_suppression() {
        let mut st = RelatedPanelState::new();
        assert!(!st.open);
        assert!(st.video_actions.resync_on_change);

        let gen1 = st.toggle_open().expect("opened");
        assert!(st.open);
        assert!(st.loading);

        // 開いた直後に閉じる → 世代が進むため gen1 の成功も失敗も無視・通知抑止
        assert!(st.toggle_open().is_none());
        assert!(!st.open);
        assert!(!st.loading);
        assert!(!st.apply_fetch_ok(gen1, vec![sample_result("jNQXAC9IVRw", Some("UC1"))]));
        assert!(!st.apply_fetch_err(gen1));
        assert!(st.items.is_empty());

        // 再度開く → gen2 のみ反映され、gen2 失敗時は開いているので通知対象 true
        let gen2 = st.toggle_open().expect("reopened");
        assert_ne!(gen1, gen2);
        assert!(st.apply_fetch_ok(gen2, vec![sample_result("dQw4w9WgXcQ", Some("UC2"))]));
        assert_eq!(st.items.len(), 1);
        assert!(!st.loading);

        let gen3 = {
            assert!(st.toggle_open().is_none());
            st.toggle_open().expect("opened again")
        };
        assert!(st.apply_fetch_err(gen3));
        assert!(!st.loading);
        assert!(st.items.is_empty());
    }

    /// RP-02: チャンネルブロックで該当チャンネル行のみ一覧から即時除外される。
    #[test]
    fn rp_02_remove_channel_filters_matching_items_only() {
        let mut st = RelatedPanelState::new();
        let gen = st.toggle_open().unwrap();
        st.apply_fetch_ok(
            gen,
            vec![
                sample_result("vid00000001", Some("UC_BLOCK")),
                sample_result("vid00000002", Some("UC_KEEP")),
                sample_result("vid00000003", Some("UC_BLOCK")),
                sample_result("vid00000004", None),
            ],
        );

        st.remove_channel("UC_BLOCK");
        let remaining: Vec<&str> = st.items.iter().map(|i| i.video_id.as_str()).collect();
        assert_eq!(remaining, vec!["vid00000002", "vid00000004"]);
    }

    /// 保守的なチップ幅見積もり（`px_1p5`×2 + `border_1`×2 = 14px、非 ASCII 13px/文字、ASCII 8.5px/文字）。
    fn estimate_chip_width_px(label: &str) -> f32 {
        let text_w: f32 = label
            .chars()
            .map(|c| if c.is_ascii() { 8.5 } else { 13.0 })
            .sum();
        14.0 + text_w
    }

    fn count_wrapped_rows(widths: &[f32], max_width: f32, gap: f32) -> usize {
        let mut rows = 1usize;
        let mut line_w = 0.0_f32;
        for &w in widths {
            if line_w == 0.0 {
                line_w = w;
            } else if line_w + gap + w <= max_width {
                line_w += gap + w;
            } else {
                rows += 1;
                line_w = w;
            }
        }
        rows
    }

    /// 再生・ブロックのチップ群と、子フレックス要素 `video_actions` の折り返し総段数を計算する。
    fn related_action_total_rows(
        available_width: f32,
        has_channel: bool,
        waiting: bool,
        lang: Language,
    ) -> usize {
        const GAP: f32 = 4.0;
        let mut lead_widths = vec![estimate_chip_width_px(t(lang, "search.play"))];
        if has_channel {
            lead_widths.push(estimate_chip_width_px(t(lang, "search.block")));
        }
        let chip_labels = [
            "★",
            "+",
            t(lang, "videoActions.watchLater.short"),
            "Q+",
            "Q▶",
            if waiting {
                t(lang, "livewait.waiting")
            } else {
                t(lang, "videoActions.liveWait.short")
            },
        ];
        let chip_widths: Vec<f32> = chip_labels
            .iter()
            .map(|s| estimate_chip_width_px(s))
            .collect();
        let chips_single_w: f32 =
            chip_widths.iter().sum::<f32>() + GAP * (chip_widths.len().saturating_sub(1) as f32);
        let lead_rows = count_wrapped_rows(&lead_widths, available_width, GAP);
        let last_lead_w = if lead_rows == 1 {
            lead_widths.iter().sum::<f32>() + GAP * (lead_widths.len().saturating_sub(1) as f32)
        } else {
            lead_widths.last().copied().unwrap_or(0.0)
        };
        let chip_rows = count_wrapped_rows(&chip_widths, available_width, GAP);
        if last_lead_w + GAP + chips_single_w <= available_width {
            lead_rows
        } else {
            lead_rows + chip_rows
        }
    }

    /// RP-VL-01: 最小幅 600px・キュー展開時（340px）を含む各配置×密度×言語×待機状態で
    /// 操作チップ全体が固定行高内に収まり、最大高さクランプ・可視範囲計算も定数件数に収まる。
    #[test]
    fn rp_vl_01_row_height_list_height_and_visible_range() {
        use crate::logic::player::{
            PLAYER_NARROW_CONTROLS_BREAKPOINT_PX, PLAYER_QUEUE_PANEL_WIDTH_PX,
        };

        let below_comf = related_panel_row_height(ActionsPlacement::Below, Density::Comfortable);
        let below_comp = related_panel_row_height(ActionsPlacement::Below, Density::Compact);
        let full_comf =
            related_panel_row_height(ActionsPlacement::FullWidthBelow, Density::Comfortable);
        let full_comp =
            related_panel_row_height(ActionsPlacement::FullWidthBelow, Density::Compact);

        // 最小ウィンドウ幅 600px + キュー展開時（FullWidthBelow）および Below 最狭幅（420px）を全組み合わせ検証
        let cases = [
            (
                ActionsPlacement::FullWidthBelow,
                600.0 - PLAYER_QUEUE_PANEL_WIDTH_PX,
            ),
            (
                ActionsPlacement::Below,
                PLAYER_NARROW_CONTROLS_BREAKPOINT_PX,
            ),
        ];
        for (placement, eff_w) in cases {
            for density in [Density::Comfortable, Density::Compact] {
                let m = density.metrics();
                // main(2*(row_pad_y+4)) + card(2*(row_pad_y+4)+2) + panel(24+2) + slot(pr=10) + row(px=12)
                let chrome_w = 2.0 * (m.row_pad_y + 4.0)
                    + (2.0 * (m.row_pad_y + 4.0) + 2.0)
                    + 26.0
                    + 10.0
                    + 12.0;
                let thumb_w = ThumbSize::Md.width_px(m);
                let thumb_h = ThumbSize::Md.height_px(m);
                let actions_w = match placement {
                    ActionsPlacement::FullWidthBelow => eff_w - chrome_w,
                    ActionsPlacement::Below => eff_w - chrome_w - thumb_w - 10.0,
                    ActionsPlacement::Side => unreachable!(),
                };
                let row_h = related_panel_row_height(placement, density);

                for lang in [Language::Ja, Language::En] {
                    for has_channel in [false, true] {
                        for waiting in [false, true] {
                            let action_rows =
                                related_action_total_rows(actions_w, has_channel, waiting, lang);
                            assert!(
                                action_rows <= 3,
                                "placement={placement:?} density={density:?} lang={lang:?} has_channel={has_channel} waiting={waiting} actions_w={actions_w} rows={action_rows}"
                            );
                            let actions_h = action_rows as f32 * 22.0
                                + (action_rows.saturating_sub(1)) as f32 * 4.0;
                            let required_h = match placement {
                                ActionsPlacement::Below => {
                                    let meta_h = 32.0 + 22.0 + actions_h;
                                    12.0 + thumb_h.max(meta_h) + 2.0
                                }
                                ActionsPlacement::FullWidthBelow => {
                                    let top_h = thumb_h.max(32.0 + 22.0);
                                    12.0 + top_h + 4.0 + actions_h + 2.0
                                }
                                ActionsPlacement::Side => unreachable!(),
                            };
                            assert!(
                                row_h >= required_h,
                                "placement={placement:?} density={density:?} lang={lang:?} has_channel={has_channel} waiting={waiting}: row_h={row_h} < required_h={required_h} (actions_w={actions_w}, action_rows={action_rows})"
                            );
                        }
                    }
                }
            }
        }

        // 0 件・非有限値は 0.0、少数件は実高、多数件は RELATED_PANEL_MAX_HEIGHT_PX で頭打ち
        assert_eq!(related_panel_list_height(0, below_comf), 0.0);
        assert_eq!(related_panel_list_height(10, f32::NAN), 0.0);
        assert_eq!(related_panel_list_height(1, below_comf), below_comf);
        assert_eq!(related_panel_list_height(2, below_comf), 2.0 * below_comf);
        assert_eq!(
            related_panel_list_height(100, below_comf),
            RELATED_PANEL_MAX_HEIGHT_PX
        );
        assert_eq!(
            related_panel_list_height(2, full_comf),
            RELATED_PANEL_MAX_HEIGHT_PX
        );
        assert_eq!(related_panel_list_height(2, full_comp), 2.0 * full_comp);
        assert_eq!(below_comf, below_comp);

        let vis = crate::components::virtual_list::visible_range_with_overscan(
            100,
            below_comf,
            0.0,
            RELATED_PANEL_MAX_HEIGHT_PX,
            crate::components::virtual_list::DEFAULT_OVERSCAN_ROWS,
        );
        assert_eq!(vis.start, 0);
        assert!(vis.len() < 15);
    }

    /// RP-VL-02: `RelatedPanelState::prefetch_guard` が開閉・成功/失敗反映・
    /// チャンネルブロックによる行除外で確実にクリアされる。
    #[test]
    fn rp_vl_02_prefetch_guard_resets_on_lifecycle_and_remove_channel() {
        let mut st = RelatedPanelState::new();
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());

        let gen1 = st.toggle_open().unwrap();
        st.prefetch_guard
            .record(0..3, RELATED_PREFETCH_BUCKET_SIZE, 0..10);
        assert!(st.apply_fetch_ok(
            gen1,
            vec![
                sample_result("vid00000001", Some("UC_BLOCK")),
                sample_result("vid00000002", Some("UC_KEEP")),
            ],
        ));
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());

        // 無関係なチャンネル削除ではガードを維持する
        st.prefetch_guard
            .record(0..2, RELATED_PREFETCH_BUCKET_SIZE, 0..2);
        st.remove_channel("UC_NONE");
        assert_eq!(st.prefetch_guard.last_bucket(), Some(0));

        // 行が実際に削除されたときはインデックスがずれるためガードをクリアする
        st.remove_channel("UC_BLOCK");
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());

        // 閉じる・失敗時もクリアされる
        st.prefetch_guard
            .record(0..1, RELATED_PREFETCH_BUCKET_SIZE, 0..1);
        assert!(st.toggle_open().is_none());
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());

        let gen2 = st.toggle_open().unwrap();
        st.prefetch_guard
            .record(0..1, RELATED_PREFETCH_BUCKET_SIZE, 0..1);
        assert!(st.apply_fetch_err(gen2));
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());
    }
}
