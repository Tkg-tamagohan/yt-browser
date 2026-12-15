//! ライブラリ画面 `/library` の視聴統計タブ描画。

use std::rc::Rc;

use gpui::{div, prelude::*, AnyElement, SharedString};

use crate::components::scrollbar::{
    attach_middle_autoscroll, wrap_scroll_flex1, AutoScrollBind, ScrollbarSource,
};
use crate::components::video_actions::compact_action_chip;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::library::{fmt_watch_sec, stats_channel_display_name};
use crate::theme::Theme;

use super::{LibraryClickCb, LibraryPageState};

/// 視聴統計タブを描画する（`LibraryStats.svelte` 準拠）。
pub(super) fn render_library_stats_body(
    page_state: &LibraryPageState,
    stats_narrow: bool,
    theme: Theme,
    lang: Language,
    on_reload: LibraryClickCb,
    stats_autoscroll: Option<AutoScrollBind>,
) -> AnyElement {
    let state = &page_state.session;
    if state.stats_loading && state.stats.is_none() {
        return div()
            .p_4()
            .text_xs()
            .text_color(theme.fg_muted)
            .child(t(lang, "related.loading").to_string())
            .into_any_element();
    }

    let Some(stats) = state.stats.as_ref().filter(|s| s.entry_count > 0) else {
        let on_reload_empty = Rc::clone(&on_reload);
        return div()
            .p_4()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.stats.empty").to_string()),
            )
            .child(compact_action_chip(
                SharedString::from("lib-stats-reload-empty"),
                if state.stats_loading {
                    t(lang, "library.stats.busy")
                } else {
                    t(lang, "library.stats.refresh")
                },
                false,
                false,
                state.stats_loading,
                theme,
                move |_, win, cx| on_reload_empty(win, cx),
            ))
            .into_any_element();
    };

    let total_entries = stats.entry_count.to_string();
    let reload_label = if state.stats_loading {
        t(lang, "library.stats.busy")
    } else {
        t(lang, "library.stats.refresh")
    };
    let head = div()
        .w_full()
        .pb_3()
        .border_b_1()
        .border_color(theme.border_row)
        .flex()
        .items_start()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "library.stats.total").to_string()),
                )
                .child(
                    div()
                        .text_xl()
                        .text_color(theme.accent)
                        .child(fmt_watch_sec(stats.total_sec)),
                )
                .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "library.stats.entries",
                    &[("count", &total_entries)],
                ))),
        )
        .child(compact_action_chip(
            SharedString::from("lib-stats-reload"),
            reload_label,
            false,
            false,
            state.stats_loading,
            theme,
            move |_, win, cx| on_reload(win, cx),
        ));

    let mut ch_list = div().flex().flex_col();
    for (idx, c) in stats.by_channel.iter().enumerate() {
        let name =
            stats_channel_display_name(c.channel_title.as_deref(), c.channel_id.as_deref(), lang);
        let cnt = c.entry_count.to_string();
        ch_list = ch_list.child(
            div()
                .id(("lib-stat-ch", idx))
                .py_1()
                .border_t_1()
                .border_color(theme.border_row)
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(name),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_baseline()
                        .gap_1p5()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.fg)
                                .child(fmt_watch_sec(c.total_sec)),
                        )
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "library.stats.entries",
                            &[("count", &cnt)],
                        ))),
                ),
        );
    }

    let mut day_list = div().flex().flex_col();
    for (idx, d) in stats.by_day.iter().enumerate() {
        let cnt = d.entry_count.to_string();
        day_list = day_list.child(
            div()
                .id(("lib-stat-day", idx))
                .py_1()
                .border_t_1()
                .border_color(theme.border_row)
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(d.day.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_baseline()
                        .gap_1p5()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.fg)
                                .child(fmt_watch_sec(d.total_sec)),
                        )
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "library.stats.entries",
                            &[("count", &cnt)],
                        ))),
                ),
        );
    }

    let ch_section = div()
        .flex_1()
        .min_w_0()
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
                .text_color(theme.fg)
                .child(t(lang, "library.stats.byChannel").to_string()),
        )
        .child(ch_list);

    let day_section = div()
        .flex_1()
        .min_w_0()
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
                .text_color(theme.fg)
                .child(t(lang, "library.stats.byDay").to_string()),
        )
        .child(day_list);

    let grid = if stats_narrow {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(ch_section)
            .child(day_section)
    } else {
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap_3()
            .child(ch_section)
            .child(day_section)
    };

    let scroll_el = div()
        .id("ytb-lib-stats-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .track_scroll(&page_state.stats_scroll_handle)
        .flex()
        .flex_col()
        .gap_3()
        .child(head)
        .child(grid);
    let source = ScrollbarSource::Scroll(page_state.stats_scroll_handle.clone());
    let wrapped = wrap_scroll_flex1(
        scroll_el,
        "ytb-lib-stats-scroll-scrollbar",
        source.clone(),
        page_state.stats_scrollbar.clone(),
        theme,
    );
    let wrapped = if let Some(bind) = stats_autoscroll {
        attach_middle_autoscroll(wrapped, source, bind)
    } else {
        wrapped
    };
    wrapped.into_any_element()
}
