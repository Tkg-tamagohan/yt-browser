//! プレイヤーカード内の関連動画パネル（`src/lib/RelatedPanel.svelte` 準拠）。
//!
//! - 開く立ち上がりごとに `get_related` を再取得する（キャッシュなし）。
//! - インスタンスごとの世代カウンタ `generation` で開閉連打競合を排除し、
//!   閉じた後に遅れて届いた失敗応答では通知を抑止する。
//! - パネルが開いている間に再生中動画が切り替わっても自動再取得しない現行仕様を維持する。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{div, prelude::*, px, App, Entity, IntoElement, ScrollHandle, SharedString, Window};
use ytb_core::model::{SearchResult, VideoRef};

use crate::components::button::{button, ButtonVariant};
use crate::components::scrollbar::{
    wrap_scroll_fit, AutoScrollBind, ScrollablePane, ScrollbarSource, VerticalScrollbarView,
};
use crate::components::video_actions::{video_actions, VideoActionsCallbacks, VideoActionsProps};
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbSize, ThumbnailTracker, VideoRowProps, VideoRowSlots,
};
use crate::i18n::{t, Language};
use crate::image_cache::ImageCache;
use crate::logic::video_actions::{video_ref_from_search, VideoActionState};
use crate::theme::{DensityMetrics, Theme};

/// プレイヤーインスタンス 1 台分の関連動画パネル状態。
pub struct RelatedPanelState {
    pub open: bool,
    pub loading: bool,
    pub items: Vec<SearchResult>,
    pub generation: u64,
    pub video_actions: VideoActionState,
    pub scroll_handle: ScrollHandle,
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
            scroll_handle: ScrollHandle::new(),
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
        if self.open {
            self.loading = true;
            self.items.clear();
            self.scroll_handle = ScrollHandle::new();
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
        self.open
    }

    /// チャンネルブロック成功時に該当チャンネルの行を一覧から即時除外する。
    pub fn remove_channel(&mut self, channel_id: &str) {
        self.items
            .retain(|item| item.channel_id.as_deref() != Some(channel_id));
    }
}

pub type PlayVideoCallback = Rc<dyn Fn(String, &mut Window, &mut App) + 'static>;
pub type BlockChannelCallback = Rc<dyn Fn(String, String, &mut Window, &mut App) + 'static>;
pub type VideoToggleCallback = Rc<dyn Fn(VideoRef, bool, &mut Window, &mut App) + 'static>;
pub type VideoActionCallback = Rc<dyn Fn(VideoRef, &mut Window, &mut App) + 'static>;
pub type PlaylistButtonMenuCallback =
    Rc<dyn Fn(String, VideoRef, f32, f32, &mut Window, &mut App) + 'static>;
pub type ContextMenuOpenCallback = Rc<dyn Fn(VideoRef, f32, f32, &mut Window, &mut App) + 'static>;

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
    pub autoscroll: Option<AutoScrollBind>,
}

/// 関連動画パネルを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_related_panel(
    instance_id: u32,
    state: &RelatedPanelState,
    image_cache: &ImageCache,
    thumbs: &ThumbnailTracker,
    waiting_ids: &HashSet<String>,
    active_menu_trigger_key: Option<&str>,
    selected_row_in_panel: Option<usize>,
    actions_placement: ActionsPlacement,
    metrics: DensityMetrics,
    theme: Theme,
    lang: Language,
    callbacks: RelatedPanelCallbacks,
    cx: &mut App,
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

    let mut list = div()
        .id(("ytb-related-list", instance_id as usize))
        .max_h(px(320.0))
        .overflow_y_scroll()
        .track_scroll(&state.scroll_handle)
        .flex()
        .flex_col()
        .gap_0p5();

    for (idx, item) in state.items.iter().enumerate() {
        let vref = Rc::new(video_ref_from_search(item));
        let vid = item.video_id.clone();
        let faved = state.video_actions.is_faved(&vid);
        let watch_later = state.video_actions.is_watch_later(&vid);
        let waiting = waiting_ids.contains(&vid);
        let trigger_key = format!("rel-{instance_id}-{idx}-{vid}");
        let menu_open_here = active_menu_trigger_key == Some(trigger_key.as_str());
        let selected = selected_row_in_panel == Some(idx);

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
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(button(
                SharedString::from(format!("rel-{instance_id}-{idx}-play")),
                SharedString::new_static(t(lang, "search.play")),
                ButtonVariant::Default,
                false,
                theme,
                move |_, win, cx| on_play_btn(vid_btn.clone(), win, cx),
            ));

        if let Some(ch_id) = item.channel_id.clone() {
            let ch_title = item.channel_title.clone().unwrap_or_else(|| ch_id.clone());
            let on_block = Rc::clone(&callbacks.on_block);
            actions_el = actions_el.child(button(
                SharedString::from(format!("rel-{instance_id}-{idx}-block")),
                SharedString::new_static(t(lang, "search.block")),
                ButtonVariant::Danger,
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
                on_toggle_fav: Box::new(move |_, win, cx| {
                    on_fav((*vref_fav).clone(), faved, win, cx)
                }),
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
        list = list.child(video_row(
            VideoRowProps {
                id: SharedString::from(format!("rel-{instance_id}-row-{idx}")).into(),
                title: SharedString::from(item.title.clone()),
                thumb,
                thumb_size: ThumbSize::Md,
                dimmed: false,
                dense: true,
                actions_placement,
                selected,
                max_title_lines: None,
                hide_bottom_border: false,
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
            },
        ));
    }

    if let (Some(sb), Some(pane)) = (state.scrollbar.clone(), state.pane.clone()) {
        let source = ScrollbarSource::Scroll(state.scroll_handle.clone());
        let wrapped = wrap_scroll_fit(
            list,
            ("ytb-related-list-scrollbar", instance_id as usize),
            source,
            sb,
            pane,
            theme,
            callbacks.autoscroll,
            cx,
        );
        panel.child(wrapped)
    } else {
        panel.child(list)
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
}
