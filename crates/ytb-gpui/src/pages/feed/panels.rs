//! `/feed` 画面の左列（購読管理）・右列（フィード一覧）・ドロップダウンオーバーレイ描画。

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, App, Div, FontWeight, SharedString};

use crate::components::button::{button, ButtonVariant};
use crate::components::dropdown::{render_dropdown_overlay, DropdownOption};
use crate::components::scrollbar::{
    wrap_scroll_fit, wrap_scroll_flex1, AutoScrollBind, ScrollbarSource,
};
use crate::components::toggle::toggle;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::feed::{should_show_empty_load_more, FeedKindFilter, FeedServiceFilter};
use crate::theme::Theme;

use super::layout::{
    feed_channel_row_is_stacked, FeedDropdownKind, FeedDropdownState, FEED_DROPDOWN_WIDTH,
    FEED_LEFT_COL_WIDTH_PX,
};
use super::rows::{category_label, feed_dropdown_trigger};
use super::state::FeedPageState;
use super::{FeedDropdownCallbacks, FeedPageCallbacks, FeedRowRenderCtx};

/// 左列（購読管理: 購読フォーム・カテゴリ追加・購読チャンネル一覧）を描画する。
#[allow(clippy::too_many_arguments)]
pub(super) fn render_feed_left_col(
    ctx: &FeedRowRenderCtx<'_>,
    sub_input_non_empty: bool,
    new_cat_non_empty: bool,
    viewport_width: f32,
    queue_open: bool,
    narrow: bool,
    callbacks: &FeedPageCallbacks,
    channels_autoscroll: Option<AutoScrollBind>,
    cx: &mut App,
) -> Div {
    let state = ctx.state;
    let theme = ctx.theme;
    let lang = ctx.lang;
    let open_dd = state.dropdown.as_ref().map(|d| &d.kind);

    let sub_cat_label = category_label(state.sub_category, false, &state.categories, lang);
    let sub_cb = Rc::clone(&callbacks.on_subscribe);
    let create_cat_cb = Rc::clone(&callbacks.on_create_category);

    let subscribe_panel = div()
        .p_3()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(SharedString::new_static(t(lang, "feed.subscribe.title"))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(div().w_full().min_w_0().child(state.sub_input.clone()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .child(feed_dropdown_trigger(
                            "feed-sub-cat-btn",
                            sub_cat_label,
                            open_dd == Some(&FeedDropdownKind::SubCategory),
                            Some(160.0),
                            theme,
                            FeedDropdownKind::SubCategory,
                            Rc::clone(&callbacks.on_toggle_dropdown),
                        ))
                        .child(button(
                            "feed-subscribe-btn",
                            SharedString::new_static(t(lang, "feed.subscribe.button")),
                            ButtonVariant::Primary,
                            state.subscribe_busy || !sub_input_non_empty,
                            theme,
                            move |_, win, cx| sub_cb(win, cx),
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(div().flex_1().min_w_0().child(state.new_cat_input.clone()))
                .child(button(
                    "feed-cat-add-btn",
                    SharedString::new_static(t(lang, "feed.category.add")),
                    ButtonVariant::Ghost,
                    state.create_cat_busy || !new_cat_non_empty,
                    theme,
                    move |_, win, cx| create_cat_cb(win, cx),
                )),
        );

    let mut left_col = div().flex().flex_col().gap_3().child(subscribe_panel);

    if narrow {
        left_col = left_col.w_full();
    } else {
        left_col = left_col
            .w(px(FEED_LEFT_COL_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .min_h_0();
    }

    if !state.channels.is_empty() {
        let visible_channel_indices = state.visible_channel_indices();
        let chan_filter_label =
            category_label(state.chan_cat_filter, true, &state.categories, lang);

        let mut ch_panel = div()
            .p_3()
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .when(!narrow, |d| d.flex_1().min_h_0())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_strong)
                            .child(SharedString::new_static(t(lang, "feed.channels.title"))),
                    )
                    .child(feed_dropdown_trigger(
                        "feed-chan-cat-filter-btn",
                        chan_filter_label,
                        open_dd == Some(&FeedDropdownKind::ChanCatFilter),
                        Some(160.0),
                        theme,
                        FeedDropdownKind::ChanCatFilter,
                        Rc::clone(&callbacks.on_toggle_dropdown),
                    )),
            );

        if visible_channel_indices.is_empty() {
            ch_panel = ch_panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(SharedString::new_static(t(lang, "feed.channels.empty"))),
            );
        } else {
            let mut ch_list = div()
                .id("feed-channels-scroll")
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&state.channels_scroll_handle)
                // 右端スクロールバーの 10px ヒット帯と購読解除ボタンの物理干渉を避ける
                .pr(px(10.0));
            if narrow {
                ch_list = ch_list.max_h(px(240.0));
            } else {
                ch_list = ch_list.flex_1().min_h_0();
            }

            let ch_row_stacked = feed_channel_row_is_stacked(viewport_width, queue_open);
            for &ch_idx in visible_channel_indices {
                let Some(ch_disp) = state.channel_displays.get(ch_idx) else {
                    continue;
                };
                let ch = ch_disp.channel.as_ref();
                let ch_uid = ch_disp.row_uid;
                let is_active = state
                    .filter_channel
                    .as_ref()
                    .is_some_and(|fc| fc.channel_id == ch.channel_id);
                let ch_cat_label = category_label(ch.category_id, false, &state.categories, lang);
                let unsub_disabled = state.unsubscribe_in_flight.contains(&ch.channel_id);

                let on_sel_ch = Rc::clone(&callbacks.on_select_channel_feed);
                let ch_for_sel = Rc::clone(&ch_disp.channel);
                let on_unsub = Rc::clone(&callbacks.on_unsubscribe);
                let ch_for_unsub = Rc::clone(&ch_disp.channel);
                let ch_dd_open = open_dd == Some(&ch_disp.dd_kind);

                let mut title_btn = div()
                    .id(("feed-ch-title", ch_uid))
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .cursor_pointer()
                    .text_color(if is_active {
                        theme.accent_bright
                    } else {
                        theme.fg
                    })
                    .hover(move |s| s.text_color(theme.accent_bright))
                    .on_click(move |_, win, cx| on_sel_ch((*ch_for_sel).clone(), win, cx))
                    .child(ch_disp.title.clone());
                if ch_row_stacked {
                    title_btn = title_btn.w_full();
                } else {
                    title_btn = title_btn.flex_1();
                }
                if is_active {
                    title_btn = title_btn.font_weight(FontWeight::SEMIBOLD);
                }

                let cat_trigger = feed_dropdown_trigger(
                    ("feed-ch-cat", ch_uid),
                    ch_cat_label,
                    ch_dd_open,
                    Some(96.0),
                    theme,
                    ch_disp.dd_kind.clone(),
                    Rc::clone(&callbacks.on_toggle_dropdown),
                );
                let unsub_btn = button(
                    ("feed-ch-unsub", ch_uid),
                    SharedString::new_static(t(lang, "feed.unsubscribe")),
                    ButtonVariant::Danger,
                    unsub_disabled,
                    theme,
                    move |_, win, cx| on_unsub((*ch_for_unsub).clone(), win, cx),
                )
                .flex_shrink_0();

                let row = if ch_row_stacked {
                    div()
                        .id(("feed-ch-row", ch_uid))
                        .min_w_0()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(title_btn)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(cat_trigger)
                                .child(unsub_btn),
                        )
                } else {
                    div()
                        .id(("feed-ch-row", ch_uid))
                        .min_w_0()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(title_btn)
                        .child(cat_trigger)
                        .child(unsub_btn)
                };
                ch_list = ch_list.child(row);
            }
            let ch_source = ScrollbarSource::Scroll(state.channels_scroll_handle.clone());
            let ch_wrapped = if narrow {
                wrap_scroll_fit(
                    ch_list,
                    "feed-channels-scrollbar",
                    ch_source,
                    state.channels_scrollbar.clone(),
                    state.channels_pane.clone(),
                    theme,
                    channels_autoscroll,
                    cx,
                )
            } else {
                wrap_scroll_flex1(
                    ch_list,
                    "feed-channels-scrollbar",
                    ch_source,
                    state.channels_scrollbar.clone(),
                    state.channels_pane.clone(),
                    theme,
                    channels_autoscroll,
                    cx,
                )
            };
            ch_panel = ch_panel.child(ch_wrapped);
        }

        left_col = left_col.child(ch_panel);
    }

    left_col
}

/// 右列（フィード一覧: フィルタバー・チャンネル絞り込みチップ・仮想化動画一覧）を描画する。
pub(super) fn render_feed_right_panel(
    ctx: &FeedRowRenderCtx<'_>,
    viewport_width: f32,
    viewport_height: f32,
    queue_open: bool,
    narrow: bool,
    flat_list_el: Option<AnyElement>,
    callbacks: &FeedPageCallbacks,
) -> Div {
    let state = ctx.state;
    let theme = ctx.theme;
    let lang = ctx.lang;
    let open_dd = state.dropdown.as_ref().map(|d| &d.kind);

    let filter_cat_label = category_label(state.filter_cat, true, &state.categories, lang);
    let filter_kind_label = format!(
        "{}: {}",
        t(lang, "feed.filters.kind"),
        t(lang, state.filter_kind.label_key())
    );
    let on_unread = Rc::clone(&callbacks.on_toggle_unread_only);
    let on_group = Rc::clone(&callbacks.on_toggle_group_by_channel);
    let on_refresh = Rc::clone(&callbacks.on_refresh_now);
    let on_mark_all = Rc::clone(&callbacks.on_mark_all_read);

    let filter_row_top = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_3()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(SharedString::new_static(t(lang, "feed.items.title"))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(button(
                    "feed-refresh-btn",
                    SharedString::new_static(t(lang, "feed.refresh")),
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    move |_, win, cx| on_refresh(win, cx),
                ))
                .child(button(
                    "feed-mark-all-read-btn",
                    SharedString::new_static(t(lang, "feed.items.markAllRead")),
                    ButtonVariant::Ghost,
                    state.mark_all_read_busy,
                    theme,
                    move |_, win, cx| on_mark_all(win, cx),
                )),
        );

    let filter_row_bottom = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_4()
                .child(toggle(
                    "feed-filter-unread",
                    SharedString::new_static(t(lang, "feed.filters.unreadOnly")),
                    state.unread_only,
                    false,
                    theme,
                    move |_, win, cx| on_unread(win, cx),
                ))
                .child(toggle(
                    "feed-filter-group",
                    SharedString::new_static(t(lang, "feed.filters.groupByChannel")),
                    state.group_by_channel,
                    false,
                    theme,
                    move |_, win, cx| on_group(win, cx),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(feed_dropdown_trigger(
                    "feed-filter-cat-btn",
                    format!("{}: {}", t(lang, "feed.filters.category"), filter_cat_label),
                    open_dd == Some(&FeedDropdownKind::FeedFilterCat),
                    Some(160.0),
                    theme,
                    FeedDropdownKind::FeedFilterCat,
                    Rc::clone(&callbacks.on_toggle_dropdown),
                ))
                .child(feed_dropdown_trigger(
                    "feed-filter-kind-btn",
                    filter_kind_label,
                    open_dd == Some(&FeedDropdownKind::FeedFilterKind),
                    Some(160.0),
                    theme,
                    FeedDropdownKind::FeedFilterKind,
                    Rc::clone(&callbacks.on_toggle_dropdown),
                )),
        );

    let mut service_chips = div().flex().items_center().gap_1();
    for &svc in FeedServiceFilter::ALL {
        let active = state.filter_service == svc;
        let on_svc = Rc::clone(&callbacks.on_select_service);
        service_chips = service_chips.child(button(
            ("feed-filter-svc", svc as usize),
            SharedString::new_static(t(lang, svc.label_key())),
            if active {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Ghost
            },
            false,
            theme,
            move |_, win, cx| on_svc(svc, win, cx),
        ));
    }

    let filter_bar = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(filter_row_top)
        .child(filter_row_bottom)
        .child(service_chips);

    let mut right_panel = div()
        .p_3()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2()
        .when(!narrow, |d| d.flex_1().min_w_0().h_full().min_h_0())
        .when(narrow, |d| d.w_full())
        .child(filter_bar);

    // チャンネル絞り込みチップ行（対象チャンネル名・過去動画バックフィル・解除 ×）
    if let Some(ch) = &state.filter_channel {
        let on_bf = Rc::clone(&callbacks.on_backfill);
        let on_clr = Rc::clone(&callbacks.on_clear_channel_feed);
        let bf_label = if state.backfilling {
            SharedString::new_static(t(lang, "feed.backfilling"))
        } else {
            SharedString::new_static(t(lang, "feed.backfill"))
        };
        let chip_narrow = feed_channel_row_is_stacked(viewport_width, queue_open);
        let mut backfill_btn = div()
            .id("feed-backfill-btn")
            .max_w_full()
            .min_w_0()
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg_button)
            .text_color(theme.fg)
            .text_sm()
            .line_height(px(18.0))
            .flex()
            .items_center()
            .justify_center()
            .tooltip(text_tooltip(bf_label.clone(), theme))
            .child(div().min_w_0().truncate().child(bf_label));
        if state.backfilling {
            backfill_btn = backfill_btn.opacity(0.55);
        } else {
            backfill_btn = backfill_btn
                .hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |_, win, cx| on_bf(win, cx));
        }

        right_panel = right_panel.child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .when(!chip_narrow, |el| el.max_w(px(320.0)))
                        .px_2p5()
                        .py_0p5()
                        .rounded(px(999.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.bg_inset)
                        .text_xs()
                        .text_color(theme.fg)
                        .truncate()
                        .child(t_fmt(
                            lang,
                            "feed.channelFilter.label",
                            &[("title", &ch.title)],
                        )),
                )
                .child(backfill_btn)
                .child(
                    button(
                        "feed-ch-filter-clear-btn",
                        "×",
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        move |_, win, cx| on_clr(win, cx),
                    )
                    .flex_shrink_0(),
                ),
        );
    }

    // フィード一覧本体（通常・グループ両モードとも仮想リスト経由で定数コスト描画）
    if state.items.is_empty() {
        let mut empty_box = div().py_4().flex().flex_col().items_start().gap_3().child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(SharedString::new_static(t(lang, "feed.items.empty"))),
        );
        if should_show_empty_load_more(state.items.len(), state.feed_has_more) {
            let label = if state.loading_more {
                SharedString::new_static(t(lang, "common.loading"))
            } else {
                SharedString::new_static(t(lang, "feed.items.loadMore"))
            };
            let on_more = Rc::clone(&callbacks.on_load_more);
            empty_box = empty_box.child(button(
                "feed-empty-load-more-btn",
                label,
                ButtonVariant::Ghost,
                state.loading_more || state.reloading,
                theme,
                move |_, win, cx| on_more(win, cx),
            ));
        }
        right_panel = right_panel.child(empty_box);
    } else if let Some(vlist) = flat_list_el {
        let list_wrap = if narrow {
            div()
                .w_full()
                .h(px((viewport_height - 260.0).max(320.0)))
                .child(vlist)
        } else {
            div().flex_1().min_h_0().w_full().child(vlist)
        };
        right_panel = right_panel.child(list_wrap);
    }

    right_panel
}

/// ルートレベルへ描画する `/feed` ドロップダウンオーバーレイ（スクロールクリップ回避）。
#[allow(clippy::too_many_arguments)]
pub fn render_feed_dropdown_overlay(
    dropdown: &FeedDropdownState,
    state: &FeedPageState,
    viewport_width: f32,
    viewport_height: f32,
    theme: Theme,
    lang: Language,
    callbacks: FeedDropdownCallbacks,
) -> AnyElement {
    let mut options: Vec<DropdownOption> = Vec::new();

    match &dropdown.kind {
        FeedDropdownKind::SubCategory => {
            let cb0 = Rc::clone(&callbacks.on_select_sub_category);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.sub_category.is_none(),
                on_select: Box::new(move |_, win, cx| cb0(None, win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_sub_category);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.sub_category == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::ChanCatFilter => {
            let cb_all = Rc::clone(&callbacks.on_select_chan_cat_filter);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.filters.all")),
                selected: state.chan_cat_filter.is_none(),
                on_select: Box::new(move |_, win, cx| cb_all(None, win, cx)),
            });
            let cb_none = Rc::clone(&callbacks.on_select_chan_cat_filter);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.chan_cat_filter == Some(0),
                on_select: Box::new(move |_, win, cx| cb_none(Some(0), win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_chan_cat_filter);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.chan_cat_filter == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::ChannelCategory(channel_id) => {
            let current = state
                .channels
                .iter()
                .find(|c| &c.channel_id == channel_id)
                .and_then(|c| c.category_id);
            let ch_id0 = channel_id.clone();
            let cb0 = Rc::clone(&callbacks.on_select_channel_category);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: current.is_none(),
                on_select: Box::new(move |_, win, cx| cb0(ch_id0.clone(), None, win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let ch_id = channel_id.clone();
                let cb = Rc::clone(&callbacks.on_select_channel_category);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: current == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(ch_id.clone(), Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::FeedFilterCat => {
            let cb_all = Rc::clone(&callbacks.on_select_feed_filter_cat);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.filters.all")),
                selected: state.filter_cat.is_none(),
                on_select: Box::new(move |_, win, cx| cb_all(None, win, cx)),
            });
            let cb_none = Rc::clone(&callbacks.on_select_feed_filter_cat);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.filter_cat == Some(0),
                on_select: Box::new(move |_, win, cx| cb_none(Some(0), win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_feed_filter_cat);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.filter_cat == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::FeedFilterKind => {
            for &kind in FeedKindFilter::ALL {
                let cb = Rc::clone(&callbacks.on_select_feed_filter_kind);
                options.push(DropdownOption {
                    label: SharedString::new_static(t(lang, kind.label_key())),
                    selected: state.filter_kind == kind,
                    on_select: Box::new(move |_, win, cx| cb(kind, win, cx)),
                });
            }
        }
    }

    render_dropdown_overlay(
        "feed-dropdown",
        dropdown.anchor_x,
        dropdown.anchor_y,
        FEED_DROPDOWN_WIDTH,
        viewport_width,
        viewport_height,
        options,
        theme,
    )
}
