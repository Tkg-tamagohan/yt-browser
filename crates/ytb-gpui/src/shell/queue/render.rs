//! 統合 QueuePanel（一時キュー・プレイリストキュー・待機タブ・ブックマークタブ）描画。

use gpui::{div, prelude::*, px, Context, IntoElement, SharedString};

use crate::components::button::{button, ButtonVariant};
use crate::components::scrollbar::{wrap_scroll_flex1, ScrollTargetKey, ScrollbarSource};
use crate::components::tooltip::text_tooltip;
use crate::components::virtual_list::virtual_list;
use crate::i18n::t;
use crate::logic::bookmark::{bookmark_title, fmt_bookmark_sec_i64};
use crate::logic::livewait::wait_start_display;
use crate::logic::queue::{next_rand_unit, QueueKey, QueuePanelSideTab, QueueStore};

use super::super::ShellView;

/// 統合 `QueuePanel` キュー項目 1 行の固定高さ（`uniform_list` 用、px）。
/// カード内パディング（6×2）・上下罫線（1×2）・タイトル行（16）・行間（2）・
/// チャンネル行（16）・行間下余白（4）をクリップせず収める。
pub(in crate::shell) const QUEUE_PANEL_ROW_HEIGHT_PX: f32 = 52.0;

/// 描画範囲をキュー総件数へ安全にクランプする。
fn clamp_queue_render_range(range: std::ops::Range<usize>, total: usize) -> std::ops::Range<usize> {
    let start = range.start.min(total);
    let end = range.end.min(total).max(start);
    start..end
}

/// `QueueStore::meta_ref` でゼロクローン参照から表示用 `(title, channel_title)` を取り出す。
fn resolve_queue_row_labels<'a>(
    store: &'a QueueStore,
    video_id: &'a str,
) -> (&'a str, Option<&'a str>) {
    match store.meta_ref(video_id) {
        Some(meta) => (meta.title.as_str(), meta.channel_title.as_deref()),
        None => (video_id, None),
    }
}

impl ShellView {
    // =========================================================================
    // 統合 QueuePanel（一時キュー・プレイリストキュー・待機タブ・ブックマークタブ）
    // =========================================================================

    pub(in crate::shell) fn render_queue_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let sel_key = self.queue_store.selected_queue_key();
        let side_tab = self.queue_store.panel_side_tab;

        // 上部タブバー（一時キュー・プレイリストキュー群・待機・ブックマーク + 閉じる）
        let mut tabs = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1();

        let temp_active = side_tab.is_none() && sel_key.is_none();
        tabs = tabs.child(
            div()
                .id("qp-tab-temp")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if temp_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if temp_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if temp_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_queue_panel_tab(None, cx);
                    cx.notify();
                }))
                .child(t(lang, "queue.tab.temp").to_string()),
        );

        for (&key, q) in self.queue_store.queues() {
            let Some(pid) = key else { continue };
            let active = side_tab.is_none() && sel_key == key;
            let name = q.playlist_name.clone();
            let tooltip_name = name.clone();
            tabs = tabs.child(
                div()
                    .id(("qp-tab-pl", pid as usize))
                    .max_w(px(140.0))
                    .truncate()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_xs()
                    .bg(if active { theme.bg_selected } else { theme.bg })
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .text_color(if active {
                        theme.accent_bright
                    } else {
                        theme.fg_muted
                    })
                    .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                    .active(move |s| s.bg(theme.bg_active))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_queue_panel_tab(Some(pid), cx);
                        cx.notify();
                    }))
                    .tooltip(text_tooltip(tooltip_name, theme))
                    .child(name),
            );
        }

        let waits_active = side_tab == Some(QueuePanelSideTab::Waits);
        let waits_label = if self.live_waits.is_empty() {
            t(lang, "livewait.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "livewait.tab"), self.live_waits.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-waits")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if waits_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if waits_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if waits_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_autoscroll(cx);
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Waits);
                    this.close_save_playlist_input(cx);
                    this.cancel_bookmark_label_edit(cx);
                    cx.notify();
                }))
                .child(waits_label),
        );

        let bm_active = side_tab == Some(QueuePanelSideTab::Bookmarks);
        let bm_label = if self.bookmarks.is_empty() {
            t(lang, "bookmark.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "bookmark.tab"), self.bookmarks.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-bookmarks")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if bm_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if bm_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if bm_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_autoscroll(cx);
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Bookmarks);
                    this.close_save_playlist_input(cx);
                    cx.notify();
                }))
                .child(bm_label),
        );

        let top_bar = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(theme.border)
            .child(tabs)
            .child(
                button(
                    "qp-close",
                    "×",
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.close_queue_panel(cx);
                        cx.notify();
                    }),
                )
                .flex_shrink_0()
                .tooltip(text_tooltip(t(lang, "queue.panel.close.tooltip"), theme)),
            );

        let panel_body = match side_tab {
            Some(QueuePanelSideTab::Waits) => self.render_queue_waits_body(cx).into_any_element(),
            Some(QueuePanelSideTab::Bookmarks) => {
                self.render_queue_bookmarks_body(cx).into_any_element()
            }
            None => self.render_queue_items_body(sel_key, cx).into_any_element(),
        };

        div()
            .id("ytb-queue-panel")
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .bg(theme.bg_panel)
            .border_l_1()
            .border_color(theme.border)
            .p(px(metrics.row_pad_y + 2.0))
            .flex()
            .flex_col()
            .gap_2()
            .child(top_bar)
            .child(panel_body)
    }

    fn render_queue_items_body(
        &self,
        sel_key: QueueKey,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let sel = self.queue_store.queue_at(sel_key);
        let item_count = sel.map_or(0, |q| q.items.len());
        let is_running = sel.is_some_and(|q| q.instance_id.is_some());
        let starting = self.queue_starting.contains(&sel_key);
        let can_shuffle = sel.is_some_and(|q| q.items.len().saturating_sub(q.index + 1) >= 2);

        let mut controls = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.fg)
                .child(format!("{} ({item_count})", t(lang, "queue.panel.title"))),
        );

        if is_running {
            controls = controls.child(button(
                "qp-stop",
                t(lang, "library.playlist.queueStop"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_stop(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));
        } else {
            controls = controls.child(button(
                "qp-play",
                t(lang, "queue.play"),
                ButtonVariant::Primary,
                item_count == 0 || starting,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.queue_play_start(sel_key, cx);
                }),
            ));
        }

        controls = controls
            .child(button(
                "qp-shuffle",
                t(lang, "queue.shuffle"),
                ButtonVariant::Default,
                !can_shuffle,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_shuffle_rest(sel_key, next_rand_unit);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-save-pl-toggle",
                t(lang, "queue.saveAsPlaylist"),
                ButtonVariant::Default,
                item_count == 0 || self.save_playlist.busy,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.toggle_save_playlist_input(window, cx);
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-clear",
                t(lang, "queue.clear"),
                ButtonVariant::Danger,
                item_count == 0,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.discard_queue(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));

        let mut container = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(controls);

        if self.save_playlist.open && item_count > 0 {
            let name_empty = self.save_playlist_input.read(cx).text().trim().is_empty();
            container = container.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.save_playlist_input.clone()),
                    )
                    .child(button(
                        "qp-save-pl-submit",
                        t(lang, "library.playlist.create"),
                        ButtonVariant::Primary,
                        name_empty || self.save_playlist.busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.submit_save_queue_as_playlist(cx);
                        }),
                    )),
            );
        }

        if let Some(q) = sel.filter(|q| !q.items.is_empty()) {
            let total = q.items.len();
            let scroll_handle = self.queue_items_scroll_handle.clone();
            let vlist = virtual_list(
                "qp-items-virtual-list",
                total,
                QUEUE_PANEL_ROW_HEIGHT_PX,
                &scroll_handle,
                cx,
                move |this, range, _window, cx| {
                    let Some(q) = this.queue_store.queue_at(sel_key) else {
                        return Vec::new();
                    };
                    let total = q.items.len();
                    let clamped = clamp_queue_render_range(range, total);
                    let theme = this.theme;
                    let lang = this.lang;
                    let mut out = Vec::with_capacity(clamped.len());
                    for i in clamped {
                        let Some(item) = q.items.get(i) else {
                            continue;
                        };
                        let (title_ref, channel_ref) =
                            resolve_queue_row_labels(&this.queue_store, &item.video_id);
                        let title = SharedString::from(title_ref.to_string());
                        let channel_title = channel_ref.map(|s| SharedString::from(s.to_string()));
                        let is_playing =
                            q.instance_id.is_some() && q.playing_current && i == q.index;
                        let uid = item.uid as usize;
                        let row_card = div()
                            .id(("qp-item", uid))
                            .w_full()
                            .h_full()
                            .overflow_hidden()
                            .p_1p5()
                            .rounded_sm()
                            .bg(if is_playing {
                                theme.bg_selected
                            } else {
                                theme.bg
                            })
                            .border_1()
                            .border_color(if is_playing {
                                theme.accent
                            } else {
                                theme.border
                            })
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .justify_center()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .line_height(px(16.0))
                                                    .text_color(theme.fg_muted)
                                                    .child(format!("{}.", i + 1)),
                                            )
                                            .when(is_playing, |el| {
                                                el.child(
                                                    div()
                                                        .px_1()
                                                        .rounded_sm()
                                                        .bg(theme.accent)
                                                        .text_xs()
                                                        .line_height(px(14.0))
                                                        .text_color(theme.on_accent)
                                                        .child(
                                                            t(lang, "queue.playingBadge")
                                                                .to_string(),
                                                        ),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .line_height(px(16.0))
                                                    .text_color(theme.fg)
                                                    .child(title),
                                            ),
                                    )
                                    .when_some(channel_title, |el, ch| {
                                        el.child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .line_height(px(16.0))
                                                .text_color(theme.fg_muted)
                                                .child(ch),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_0p5()
                                    .flex_shrink_0()
                                    .child(
                                        button(
                                            ("qp-up", uid),
                                            "↑",
                                            ButtonVariant::Ghost,
                                            i == 0,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                if i > 0 {
                                                    let fx = this.queue_store.queue_move(
                                                        sel_key,
                                                        i,
                                                        i - 1,
                                                    );
                                                    this.apply_queue_effects(fx, cx);
                                                    cx.notify();
                                                }
                                            }),
                                        )
                                        .tooltip(
                                            text_tooltip(t(lang, "queue.moveUp.tooltip"), theme),
                                        ),
                                    )
                                    .child(
                                        button(
                                            ("qp-down", uid),
                                            "↓",
                                            ButtonVariant::Ghost,
                                            i + 1 >= total,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                let fx =
                                                    this.queue_store.queue_move(sel_key, i, i + 1);
                                                this.apply_queue_effects(fx, cx);
                                                cx.notify();
                                            }),
                                        )
                                        .tooltip(
                                            text_tooltip(t(lang, "queue.moveDown.tooltip"), theme),
                                        ),
                                    )
                                    .child(
                                        button(
                                            ("qp-rm", uid),
                                            "×",
                                            ButtonVariant::Danger,
                                            false,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                let fx =
                                                    this.queue_store.queue_remove_at(sel_key, i);
                                                this.apply_queue_effects(fx, cx);
                                                cx.notify();
                                            }),
                                        )
                                        .tooltip(text_tooltip(t(lang, "queue.remove"), theme)),
                                    ),
                            );
                        out.push(
                            div()
                                .w_full()
                                .h(px(QUEUE_PANEL_ROW_HEIGHT_PX))
                                .pb(px(4.0))
                                // 右端スクロールバーの 10px ヒット帯と操作ボタンの物理干渉を避ける
                                .pr(px(10.0))
                                .child(row_card),
                        );
                    }
                    out
                },
            )
            .size_full();
            let items_source = ScrollbarSource::Uniform(scroll_handle);
            container = container.child(wrap_scroll_flex1(
                vlist,
                "qp-items-scroll-scrollbar",
                items_source,
                self.queue_items_scrollbar.clone(),
                self.queue_items_pane.clone(),
                theme,
                Some(self.autoscroll_bind(ScrollTargetKey::QueueItems, cx)),
                cx,
            ));
        } else {
            container = container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "queue.empty").to_string()),
            );
        }

        container
    }

    fn render_queue_waits_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "livewait.tab"),
                self.live_waits.len()
            )),
        );

        if self.live_waits.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "livewait.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-waits-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.queue_waits_scroll_handle)
            .pr(px(10.0))
            .flex()
            .flex_col()
            .gap_1();

        for (idx, w) in self.live_waits.iter().enumerate() {
            let vid = w.video_id.clone();
            let start_text = wait_start_display(w.scheduled_start_ms, self.tz_offset_minutes, lang);
            list = list.child(
                div()
                    .id(("qp-wait", idx))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.fg)
                                    .child(w.title.clone()),
                            )
                            .when_some(w.channel_title.clone(), |el, ch| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .child(ch),
                                )
                            })
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.accent)
                                    .child(start_text),
                            ),
                    )
                    .child(
                        button(
                            SharedString::from(format!("qp-wait-rm-{idx}")),
                            "×",
                            ButtonVariant::Danger,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.remove_live_wait(vid.clone(), cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "livewait.remove"), theme)),
                    ),
            );
        }
        let waits_source = ScrollbarSource::Scroll(self.queue_waits_scroll_handle.clone());
        container = container.child(wrap_scroll_flex1(
            list,
            "qp-waits-scroll-scrollbar",
            waits_source,
            self.queue_waits_scrollbar.clone(),
            self.queue_waits_pane.clone(),
            theme,
            Some(self.autoscroll_bind(ScrollTargetKey::QueueWaits, cx)),
            cx,
        ));
        container
    }

    fn render_queue_bookmarks_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "bookmark.tab"),
                self.bookmarks.len()
            )),
        );

        if self.bookmarks.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "bookmark.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-bookmarks-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.queue_bookmarks_scroll_handle)
            .pr(px(10.0))
            .flex()
            .flex_col()
            .gap_1();

        for b in &self.bookmarks {
            let id = b.id;
            let vid = b.video_id.clone();
            let pos_sec = b.position_sec;
            let pos_label = fmt_bookmark_sec_i64(pos_sec);
            let title = bookmark_title(b).to_string();
            let label = b.label.clone();
            let editing = self.bookmark_edit.editing_id == Some(id);

            let mut text_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().truncate().text_xs().text_color(theme.fg).child(title));
            if editing {
                text_col = text_col.child(self.bookmark_label_input.clone());
            } else {
                text_col = text_col.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(label.clone()),
                );
            }

            let mut actions = div().flex().items_center().gap_0p5().flex_shrink_0();
            if editing {
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-save-{id}")),
                    t(lang, "bookmark.labelSave"),
                    ButtonVariant::Primary,
                    self.bookmark_edit.saving,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.commit_bookmark_label_edit(cx);
                    }),
                ));
            } else {
                let edit_label = label;
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-edit-{id}")),
                    t(lang, "bookmark.edit"),
                    ButtonVariant::Ghost,
                    self.bookmark_edit.saving,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        this.begin_bookmark_label_edit(id, edit_label.clone(), window, cx);
                        cx.notify();
                    }),
                ));
            }
            actions = actions.child(
                button(
                    SharedString::from(format!("qp-bm-rm-{id}")),
                    "×",
                    ButtonVariant::Danger,
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.remove_bookmark(id, cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "bookmark.remove"), theme)),
            );

            list = list.child(
                div()
                    .id(("qp-bm", id as usize))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        button(
                            SharedString::from(format!("qp-bm-play-{id}")),
                            pos_label,
                            ButtonVariant::Ghost,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.play_bookmark(vid.clone(), pos_sec, cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "bookmark.play"), theme)),
                    )
                    .child(text_col)
                    .child(actions),
            );
        }

        let bm_source = ScrollbarSource::Scroll(self.queue_bookmarks_scroll_handle.clone());
        container = container.child(wrap_scroll_flex1(
            list,
            "qp-bookmarks-scroll-scrollbar",
            bm_source,
            self.queue_bookmarks_scrollbar.clone(),
            self.queue_bookmarks_pane.clone(),
            theme,
            Some(self.autoscroll_bind(ScrollTargetKey::QueueBookmarks, cx)),
            cx,
        ));
        container
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::virtual_list::{visible_range_with_overscan, DEFAULT_OVERSCAN_ROWS};
    use crate::logic::queue::MAX_QUEUE_ITEMS;
    use ytb_core::model::VideoRef;

    /// QP-VL-01: 上限 1,000 件キューで固定行高 `QUEUE_PANEL_ROW_HEIGHT_PX`（52px）による
    /// 可視範囲描画が定数件数に収まり、先頭・中間・末尾でクランプされる。
    #[test]
    fn qp_vl_01_row_height_and_visible_range_for_max_queue() {
        assert_eq!(QUEUE_PANEL_ROW_HEIGHT_PX, 52.0);
        // パディング(6*2) + 上下罫線(1*2) + タイトル(16) + 間隔(2) + チャンネル(16) + 行間下余白(4)
        let required_h = 12.0 + 2.0 + 16.0 + 2.0 + 16.0 + 4.0;
        assert!(QUEUE_PANEL_ROW_HEIGHT_PX >= required_h);
        // 右側ボタン(py_1p5=12 + border=2 + line_height=18 = 32)も内側高(48)に収まる
        const {
            assert!(QUEUE_PANEL_ROW_HEIGHT_PX - 4.0 >= 32.0);
        }

        let top = visible_range_with_overscan(
            MAX_QUEUE_ITEMS,
            QUEUE_PANEL_ROW_HEIGHT_PX,
            0.0,
            600.0,
            DEFAULT_OVERSCAN_ROWS,
        );
        assert_eq!(top.start, 0);
        assert!(top.len() < 30);

        let mid = visible_range_with_overscan(
            MAX_QUEUE_ITEMS,
            QUEUE_PANEL_ROW_HEIGHT_PX,
            500.0 * QUEUE_PANEL_ROW_HEIGHT_PX,
            600.0,
            DEFAULT_OVERSCAN_ROWS,
        );
        assert_eq!(mid.start, 496);
        assert!(mid.end <= MAX_QUEUE_ITEMS);
        assert!(mid.len() < 30);

        let tail = visible_range_with_overscan(
            MAX_QUEUE_ITEMS,
            QUEUE_PANEL_ROW_HEIGHT_PX,
            (MAX_QUEUE_ITEMS as f32) * QUEUE_PANEL_ROW_HEIGHT_PX,
            600.0,
            DEFAULT_OVERSCAN_ROWS,
        );
        assert_eq!(tail.end, MAX_QUEUE_ITEMS);
    }

    /// QP-VL-02: `clamp_queue_render_range` と `resolve_queue_row_labels` が
    /// 境界外レンジをクランプし、`meta_ref` 経由でゼロクローン参照（未登録時は `video_id` フォールバック）を返す。
    #[test]
    fn qp_vl_02_clamp_range_and_meta_ref_resolution() {
        assert_eq!(clamp_queue_render_range(0..10, 0), 0..0);
        assert_eq!(clamp_queue_render_range(5..10, 3), 3..3);
        assert_eq!(clamp_queue_render_range(2..10, 5), 2..5);
        assert_eq!(clamp_queue_render_range(2..4, 10), 2..4);

        let mut store = QueueStore::new();
        let vid = "dQw4w9WgXcQ";
        assert_eq!(resolve_queue_row_labels(&store, vid), (vid, None));

        let _ = store.remember_meta(&VideoRef {
            video_id: vid.to_string(),
            title: "Resolved Title".to_string(),
            channel_id: Some("UC1".to_string()),
            channel_title: Some("Channel A".to_string()),
            thumbnail_url: None,
        });
        let (title, channel) = resolve_queue_row_labels(&store, vid);
        assert_eq!(title, "Resolved Title");
        assert_eq!(channel, Some("Channel A"));
        let meta = store.meta_ref(vid).unwrap();
        assert_eq!(title.as_ptr(), meta.title.as_ptr());
        assert_eq!(
            channel.unwrap().as_ptr(),
            meta.channel_title.as_deref().unwrap().as_ptr()
        );
    }
}
