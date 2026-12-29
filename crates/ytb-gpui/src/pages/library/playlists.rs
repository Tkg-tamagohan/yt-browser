//! ライブラリ画面 `/library` のプレイリストタブ描画・項目行描画。

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, SharedString};
use ytb_core::model::PlaylistEntry;

use crate::components::scrollbar::{wrap_scroll_flex1, ScrollbarSource};
use crate::components::tooltip::text_tooltip;
use crate::components::video_actions::compact_action_chip;
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbSize, VideoRowProps, VideoRowSlots,
};
use crate::i18n::{t, t_fmt, Language};
use crate::logic::feed::fmt_published_date_time;
use crate::logic::playlist::video_ref_from_playlist_entry;
use crate::theme::Theme;

use super::rows::{resolve_thumb_image, wrap_fixed_row, LibraryRowRenderCtx};
use super::{
    library_empty_message_key, LibraryClickCb, LibraryPageState, LibraryPlaylistCallbacks,
    LibraryPlaylistRowCallbacks, PlaylistQueueBadge, LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX,
    LIBRARY_PLAYLISTS_PANE_GAP_PX,
};

/// プレイリスト項目タブの 1 行を描画する（`LibraryPlaylists.svelte` 準拠）。
#[allow(clippy::too_many_arguments)]
pub fn render_library_playlist_item_row(
    idx: usize,
    playlist_id: i64,
    item: &PlaylistEntry,
    queue_playing_at: bool,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryPlaylistRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_playlist_entry(item));
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());
    let pl_state = &ctx.state.session.playlist;

    let leading_el = div()
        .w(px(24.0))
        .flex_shrink_0()
        .text_right()
        .text_xs()
        .text_color(theme.fg_muted)
        .child((idx + 1).to_string());

    let sub_text = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(sub_text);

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_queue = Rc::clone(&callbacks.on_play_queue);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-qplay-{playlist_id}-{vid}")),
        t(lang, "library.playlist.queue"),
        false,
        false,
        queue_playing_at || pl_state.play_queue_busy.is_active(),
        theme,
        move |_, win, cx| on_play_queue(idx, win, cx),
    ));

    let on_play = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-play-{playlist_id}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play(vid_play.clone(), true, win, cx),
    ));

    let on_move_up = Rc::clone(&callbacks.on_move_item);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-up-{playlist_id}-{vid}")),
        "↑",
        false,
        false,
        !pl_state.can_move_item(idx, -1),
        theme,
        move |_, win, cx| on_move_up(idx, -1, win, cx),
    ));

    let on_move_down = Rc::clone(&callbacks.on_move_item);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-down-{playlist_id}-{vid}")),
        "↓",
        false,
        false,
        !pl_state.can_move_item(idx, 1),
        theme,
        move |_, win, cx| on_move_down(idx, 1, win, cx),
    ));

    let on_remove = Rc::clone(&callbacks.on_remove_item);
    let item_rm = item.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-rm-{playlist_id}-{vid}")),
        t(lang, "library.remove"),
        false,
        true,
        !pl_state.can_remove_item(playlist_id, &vid),
        theme,
        move |_, win, cx| on_remove(item_rm.clone(), win, cx),
    ));

    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    actions_row = actions_row.child(
        compact_action_chip(
            SharedString::from(format!("lib-pl-qadd-{playlist_id}-{vid}")),
            "Q＋",
            false,
            false,
            false,
            theme,
            move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx),
        )
        .tooltip(text_tooltip(
            t(lang, "videoActions.queueAdd.tooltip"),
            theme,
        )),
    );

    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&vref);
    actions_row = actions_row.child(
        compact_action_chip(
            SharedString::from(format!("lib-pl-qnext-{playlist_id}-{vid}")),
            "Q▶",
            false,
            false,
            false,
            theme,
            move |_, win, cx| on_qnext((*vref_qnext).clone(), win, cx),
        )
        .tooltip(text_tooltip(t(lang, "queue.playNext"), theme)),
    );

    let on_play_row = Rc::clone(&callbacks.on_play);
    let vid_row = vid.clone();
    let on_hover_cb = Rc::clone(&callbacks.on_hover);
    let vid_hover = vid.clone();
    let service_badge = crate::components::video_row::service_badge_for_video_id(&vid, lang);
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = vref;

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("ytb-lib-pl-row-{playlist_id}-{vid}")).into(),
            title: SharedString::from(if item.title.is_empty() {
                vid
            } else {
                item.title.clone()
            }),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge,
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: Some(leading_el.into_any_element()),
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_row(vid_row.clone(), true, win, cx);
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
            on_hover: Some(Box::new(move |hovered, win, cx| {
                on_hover_cb(vid_hover.clone(), *hovered, win, cx);
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// プレイリスト項目一覧の末尾「さらに読み込む」仮想行を描画する。
pub fn render_library_playlist_load_more_row(
    disabled: bool,
    loading: bool,
    row_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: LibraryClickCb,
) -> AnyElement {
    let label = if loading {
        t(lang, "common.loading")
    } else {
        t(lang, "library.playlist.loadMore")
    };
    div()
        .w_full()
        .h(px(row_height))
        .flex()
        .items_center()
        .justify_center()
        .child(compact_action_chip(
            SharedString::from("lib-pl-load-more"),
            label,
            false,
            false,
            disabled,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// プレイリストタブ本体（左ペイン: 作成・URL取込・一覧管理／右ペイン: 詳細・同期・ツールバー・項目一覧）を描画する。
#[allow(clippy::too_many_arguments)]
pub(super) fn render_library_playlists_body(
    state: &LibraryPageState,
    list_element: Option<AnyElement>,
    new_name_text: &str,
    import_url_text: &str,
    selected_queue: Option<PlaylistQueueBadge>,
    stacked: bool,
    tz_offset_minutes: i32,
    theme: Theme,
    lang: Language,
    callbacks: LibraryPlaylistCallbacks,
    cx: &mut gpui::App,
) -> AnyElement {
    let pl_state = &state.session.playlist;
    let playlists = &state.session.video_actions.playlists;

    // ---- 左ペイン: 新規作成・URL 取込・プレイリスト一覧 ----
    let on_create = Rc::clone(&callbacks.on_create_playlist);
    let create_disabled = !pl_state.can_create(new_name_text);
    let create_form = div()
        .w_full()
        .flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(state.playlist_new_name_input.clone()),
        )
        .child(compact_action_chip(
            SharedString::from("lib-pl-create-btn"),
            t(lang, "library.playlist.create"),
            false,
            false,
            create_disabled,
            theme,
            move |_, win, cx| on_create(win, cx),
        ));

    let on_import = Rc::clone(&callbacks.on_import_playlist);
    let import_disabled = !pl_state.can_import(import_url_text);
    let import_label = if pl_state.importing {
        t(lang, "library.playlist.importing")
    } else {
        t(lang, "library.playlist.import")
    };
    let import_form = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .w_full()
                .min_w_0()
                .child(state.playlist_import_url_input.clone()),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(state.playlist_import_name_input.clone()),
                )
                .child(compact_action_chip(
                    SharedString::from("lib-pl-import-btn"),
                    import_label,
                    false,
                    false,
                    import_disabled,
                    theme,
                    move |_, win, cx| on_import(win, cx),
                )),
        );

    let list_section: AnyElement = if playlists.is_empty() {
        div()
            .p_2()
            .text_xs()
            .text_color(theme.fg_muted)
            .child(t(lang, "library.playlists.empty").to_string())
            .into_any_element()
    } else {
        let mut ul = div()
            .id("ytb-lib-playlists-list")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&state.playlists_list_scroll_handle)
            // 右端スクロールバーの 10px ヒット帯と編集・削除ボタンの物理干渉を避ける
            .pr(px(10.0))
            .flex()
            .flex_col()
            .gap_1();
        let total = playlists.len();
        for (index, pl) in playlists.iter().enumerate() {
            let pl_id = pl.id;
            let active = pl_state.selected_id == Some(pl_id);
            let renaming = pl_state.renaming_id == Some(pl_id);
            let mut row = div()
                .id(("ytb-lib-pl-list-row", pl_id as usize))
                .w_full()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(if active { theme.accent } else { theme.border })
                .bg(if active {
                    theme.bg_selected
                } else {
                    theme.bg_panel
                })
                .flex()
                .items_center()
                .gap_1();

            if renaming {
                let on_commit = Rc::clone(&callbacks.on_commit_rename);
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(state.playlist_rename_input.clone()),
                    )
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-rename-ok-{pl_id}")),
                        t(lang, "common.ok"),
                        true,
                        false,
                        pl_state.renaming_submitting,
                        theme,
                        move |_, win, cx| on_commit(pl_id, win, cx),
                    ));
            } else {
                let count_s = pl.item_count.to_string();
                let count_label = t_fmt(lang, "library.playlist.items", &[("count", &count_s)]);
                let on_select = Rc::clone(&callbacks.on_select_playlist);
                let on_move_up = Rc::clone(&callbacks.on_move_list);
                let on_move_down = Rc::clone(&callbacks.on_move_list);
                let on_begin_rename = Rc::clone(&callbacks.on_begin_rename);
                let on_delete = Rc::clone(&callbacks.on_delete_playlist);
                let deleting = pl_state.deleting_playlist_ids.contains(&pl_id);

                row = row
                    .child(
                        div()
                            .id(("ytb-lib-pl-select", pl_id as usize))
                            .flex_1()
                            .min_w_0()
                            .py_0p5()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .hover(move |s| s.bg(theme.bg_hover))
                            .active(move |s| s.bg(theme.bg_active))
                            .on_click(move |_, win, cx| on_select(pl_id, win, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .text_color(if active {
                                        theme.accent_bright
                                    } else {
                                        theme.fg
                                    })
                                    .child(pl.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(theme.fg_muted)
                                    .child(count_label),
                            ),
                    )
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-up-{pl_id}")),
                        "↑",
                        false,
                        false,
                        !pl_state.can_move_list(index, -1, total),
                        theme,
                        move |_, win, cx| on_move_up(index, -1, win, cx),
                    ))
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-down-{pl_id}")),
                        "↓",
                        false,
                        false,
                        !pl_state.can_move_list(index, 1, total),
                        theme,
                        move |_, win, cx| on_move_down(index, 1, win, cx),
                    ))
                    .child(
                        compact_action_chip(
                            SharedString::from(format!("lib-pl-list-rename-{pl_id}")),
                            "✎",
                            false,
                            false,
                            deleting || pl_state.renaming_submitting,
                            theme,
                            move |_, win, cx| on_begin_rename(pl_id, win, cx),
                        )
                        .tooltip(text_tooltip(t(lang, "library.playlist.rename"), theme)),
                    )
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-del-{pl_id}")),
                        "×",
                        false,
                        true,
                        deleting,
                        theme,
                        move |_, win, cx| on_delete(pl_id, win, cx),
                    ));
            }
            ul = ul.child(row);
        }
        let ul_source = ScrollbarSource::Scroll(state.playlists_list_scroll_handle.clone());
        let wrapped = wrap_scroll_flex1(
            ul,
            "ytb-lib-playlists-list-scrollbar",
            ul_source,
            state.playlists_list_scrollbar.clone(),
            state.playlists_list_pane.clone(),
            theme,
            callbacks.playlists_list_autoscroll,
            cx,
        );
        wrapped.into_any_element()
    };

    let mut left_pane = div()
        .flex()
        .flex_col()
        .gap_2()
        .min_w_0()
        .child(create_form)
        .child(import_form)
        .child(list_section);
    if stacked {
        left_pane = left_pane.w_full().max_h(px(280.0));
    } else {
        left_pane = left_pane
            .w(px(LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .min_h_0();
    }

    // ---- 右ペイン: 選択中プレイリスト詳細・同期・ツールバー・項目一覧 ----
    let selected_pl = pl_state
        .selected_id
        .and_then(|id| playlists.iter().find(|p| p.id == id));

    let mut right_pane = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .flex()
        .flex_col()
        .gap_2();

    let Some(pl) = selected_pl else {
        right_pane = right_pane.child(
            div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "library.playlist.selectHint").to_string()),
        );
        return if stacked {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_3()
                .child(left_pane)
                .child(right_pane)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(LIBRARY_PLAYLISTS_PANE_GAP_PX))
                .child(left_pane)
                .child(right_pane)
                .into_any_element()
        };
    };

    let pl_id = pl.id;

    // 同期ヘッダ（source_list_id 保有時のみ）
    if pl.source_list_id.is_some() {
        let on_sync = Rc::clone(&callbacks.on_sync_playlist);
        let sync_label = if pl_state.syncing_id == Some(pl_id) {
            t(lang, "library.playlist.syncing")
        } else {
            t(lang, "library.playlist.sync")
        };
        let mut header = div()
            .w_full()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-sync-{pl_id}")),
                sync_label,
                false,
                false,
                !pl_state.can_sync(pl_id),
                theme,
                move |_, win, cx| on_sync(win, cx),
            ));
        if let Some(synced_at) = pl.synced_at.as_deref() {
            let formatted = fmt_published_date_time(Some(synced_at), tz_offset_minutes);
            if !formatted.is_empty() {
                header = header.child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "library.playlist.lastSynced",
                    &[("time", &formatted)],
                )));
            }
        }
        right_pane = right_pane.child(header);
    }

    if let Some(list_el) = list_element {
        // ツールバー（キューバッジ＋投稿日時順ソート＋逆順にする）
        let mut toolbar = div().w_full().flex().items_center().flex_wrap().gap_2();

        if let Some(qbadge) = selected_queue {
            let idx_s = (qbadge.index + 1).to_string();
            let count_s = qbadge.count.to_string();
            if qbadge.running {
                let on_stop = Rc::clone(&callbacks.on_queue_stop);
                toolbar = toolbar.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1p5()
                        .child(div().text_xs().text_color(theme.accent).child(t_fmt(
                            lang,
                            "library.playlist.queueActive",
                            &[
                                ("name", &qbadge.playlist_name),
                                ("index", &idx_s),
                                ("count", &count_s),
                            ],
                        )))
                        .child(compact_action_chip(
                            SharedString::from(format!("lib-pl-qstop-{pl_id}")),
                            t(lang, "library.playlist.queueStop"),
                            false,
                            false,
                            false,
                            theme,
                            move |_, win, cx| on_stop(pl_id, win, cx),
                        )),
                );
            } else {
                toolbar = toolbar.child(div().text_xs().text_color(theme.accent).child(t_fmt(
                    lang,
                    "library.playlist.queueSaved",
                    &[
                        ("name", &qbadge.playlist_name),
                        ("index", &idx_s),
                        ("count", &count_s),
                    ],
                )));
            }
        }

        let bulk_disabled = !pl_state.can_bulk_op(pl_id);
        let on_sort = Rc::clone(&callbacks.on_sort_by_published);
        let on_rev = Rc::clone(&callbacks.on_reverse_items);
        toolbar = toolbar
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-sort-{pl_id}")),
                t(lang, "library.playlist.sort"),
                false,
                false,
                bulk_disabled,
                theme,
                move |_, win, cx| on_sort(win, cx),
            ))
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-rev-{pl_id}")),
                t(lang, "library.playlist.reverse"),
                false,
                false,
                bulk_disabled,
                theme,
                move |_, win, cx| on_rev(win, cx),
            ));

        right_pane = right_pane
            .child(toolbar)
            .child(div().flex_1().min_h_0().w_full().child(list_el));
    } else if pl_state.items_loading {
        right_pane = right_pane.child(
            div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "common.loading").to_string()),
        );
    } else {
        let mut empty_box = div().p_4().flex().flex_col().items_start().gap_2().child(
            div().text_xs().text_color(theme.fg_muted).child(
                t(
                    lang,
                    library_empty_message_key(
                        state.session.service_filter,
                        "library.playlist.empty",
                        pl_state.pl_has_more,
                        false,
                    ),
                )
                .to_string(),
            ),
        );
        // 既表示行を全件削除して空になっても `pl_has_more` が真なら次ページを読み込める
        if pl_state.pl_has_more {
            let on_more = Rc::clone(&callbacks.on_load_more_items);
            let label = if pl_state.pl_loading_more {
                t(lang, "common.loading")
            } else {
                t(lang, "library.playlist.loadMore")
            };
            empty_box = empty_box.child(compact_action_chip(
                SharedString::from("lib-pl-load-more-empty"),
                label,
                false,
                false,
                !pl_state.can_load_more(pl_id),
                theme,
                move |_, win, cx| on_more(win, cx),
            ));
        }
        right_pane = right_pane.child(empty_box);
    }

    if stacked {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(left_pane)
            .child(right_pane)
            .into_any_element()
    } else {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(LIBRARY_PLAYLISTS_PANE_GAP_PX))
            .child(left_pane)
            .child(right_pane)
            .into_any_element()
    }
}
