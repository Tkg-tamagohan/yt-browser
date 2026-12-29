//! 検索画面 `/search` 非同期ハンドラ・横断同期・コールバック配線・描画。

use std::rc::Rc;
use std::sync::Arc;

use gpui::{prelude::*, Context, IntoElement};
use ytb_core::workflow;

use crate::components::scrollbar::{wrap_scroll_size_full, ScrollTargetKey, ScrollbarSource};
use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_search_reset, ContextMenuSource, ContextMenuTrigger,
};
use crate::components::virtual_list::virtual_list;
use crate::i18n::t_fmt;
use crate::logic::feed::{
    ordered_prefetch_indices, prefetch_window_for_visible, DEFAULT_PREFETCH_VISIBLE_COUNT,
};
use crate::logic::search::{next_search_count, should_fetch_more_from_backend};
use crate::logic::shortcuts::ShortcutRowKey;
use crate::pages::search::{
    render_search_load_more_row, render_search_page, render_search_row, search_effective_width,
    search_row_width_band, search_virtual_row_height, SearchClickCb, SearchPageCallbacks,
    SearchRowCallbacks, SearchRowRenderCtx, SEARCH_PREFETCH_BUCKET_SIZE,
    SEARCH_THUMB_PREFETCH_WINDOW,
};

use super::{
    fetch_video_action_snapshot, push_protected_thumb_urls, NavTab, ProtectedThumbScope, ShellView,
};

impl ShellView {
    // =========================================================================
    // Phase 4-5 検索画面 `/search` 配線・横断同期
    // =========================================================================

    pub(super) fn sync_subscribed_channel(
        &mut self,
        ch: &ytb_core::model::Channel,
        raw_input: &str,
        cx: &mut Context<Self>,
    ) {
        for card in self.cards.values_mut() {
            if let Some(c) = card.channel.as_mut() {
                if c.input.as_deref() == Some(ch.channel_id.as_str())
                    || c.input.as_deref() == Some(raw_input)
                {
                    c.input = Some(ch.channel_id.clone());
                    if c.title.is_none() {
                        c.title = Some(ch.title.clone());
                    }
                    c.subscribed = true;
                }
            }
        }
        if self.feed.initialized || self.active_tab == NavTab::Feed {
            self.feed_refresh_all(cx);
        }
    }

    pub(super) fn ensure_search_thumbnails_around(
        &mut self,
        anchor: usize,
        visible_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != NavTab::Search || self.search.session.pagination.results.is_empty() {
            return;
        }
        let total = self.search.session.pagination.results.len();
        let vis_count = visible_count.max(1);
        let anchor = anchor.min(total - 1);
        let visible_range = anchor..anchor.saturating_add(vis_count).min(total);
        let covered =
            prefetch_window_for_visible(total, anchor, vis_count, SEARCH_THUMB_PREFETCH_WINDOW);
        let indices =
            ordered_prefetch_indices(total, anchor, vis_count, SEARCH_THUMB_PREFETCH_WINDOW);
        let pending: Vec<(String, Option<String>)> = indices
            .into_iter()
            .filter_map(|idx| {
                self.search
                    .session
                    .pagination
                    .results
                    .get(idx)
                    .map(|r| (r.video_id.clone(), r.thumbnail_url.clone()))
            })
            .collect();
        self.search.session.prefetch_guard.record(
            visible_range,
            SEARCH_PREFETCH_BUCKET_SIZE,
            covered,
        );
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    pub(super) fn refresh_search_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.search.session.video_actions.begin_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    if view
                        .search
                        .session
                        .video_actions
                        .apply_load(seq, fav_ids, playlists, wl_ids)
                    {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn search_submit(&mut self, cx: &mut Context<Self>) {
        if self.search.session.searching {
            return;
        }
        let q = self.search.query_input.read(cx).text().trim().to_string();
        if q.is_empty() {
            return;
        }
        self.search_submit_query(q, cx);
    }

    pub(super) fn search_retry(&mut self, cx: &mut Context<Self>) {
        if self.search.session.searching {
            return;
        }
        let q = self.search.session.last_attempted_query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.search
            .query_input
            .update(cx, |i, cx| i.set_text(q.clone(), cx));
        self.search_submit_query(q, cx);
    }

    fn search_submit_query(&mut self, q: String, cx: &mut Context<Self>) {
        let seq = self.search.session.begin_initial_request_for(q.clone());
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        let query_req = q.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::search(
                        &query_req,
                        Some(workflow::discovery::SEARCH_LIMIT),
                        &db,
                        &ytapi,
                        &resolver,
                        &ng,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        if view.search.apply_initial(seq, q, page) {
                            view.cancel_autoscroll(cx);
                            if should_close_context_menu_on_search_reset(view.context_menu.target())
                            {
                                view.close_video_context_menu(cx);
                            }
                            if matches!(view.shortcut_selected, Some(ShortcutRowKey::Search(_))) {
                                view.shortcut_selected = None;
                            }
                            view.prune_shortcut_selection();
                            view.ensure_search_thumbnails_around(
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        if view
                            .search
                            .session
                            .finish_err_with_message(seq, msg.clone())
                        {
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if view
                            .search
                            .session
                            .finish_err_with_message(seq, msg.clone())
                        {
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_load_more(&mut self, cx: &mut Context<Self>) {
        if self.search.session.searching
            || self.search.session.searched_query.is_empty()
            || !self.search.session.pagination.has_more
        {
            return;
        }
        if !should_fetch_more_from_backend(&self.search.session.pagination) {
            let prev_len = self.search.session.pagination.results.len();
            self.search.session.consume_pending();
            self.prune_shortcut_selection();
            self.ensure_search_thumbnails_around(prev_len, DEFAULT_PREFETCH_VISIBLE_COUNT, cx);
            cx.notify();
            return;
        }
        let next_limit = next_search_count(&self.search.session.pagination);
        let query = self.search.session.searched_query.clone();
        let seq = self.search.session.begin_request();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        let count_req = next_limit.min(u32::MAX as usize) as u32;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::search(
                        &query,
                        Some(count_req),
                        &db,
                        &ytapi,
                        &resolver,
                        &ng,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        let prev_len = view.search.session.pagination.results.len();
                        if view.search.session.apply_load_more(seq, page, next_limit) {
                            view.prune_shortcut_selection();
                            view.ensure_search_thumbnails_around(
                                prev_len,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn search_play_item(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, true, None, None, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if view.navigate_on_play && view.active_tab != NavTab::Play {
                        view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    view.push_play_error_toast(&e, "player.error", cx);
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn search_subscribe(&mut self, input: String, display_title: String, cx: &mut Context<Self>) {
        let key = input.trim().to_string();
        if key.is_empty() || !self.search.session.subscribe_in_flight.insert(key.clone()) {
            return;
        }
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let twitch = Arc::clone(&self.twitch_session);
        let rt = self.rt_handle.clone();
        let raw_input = key.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel_with_twitch(
                        &raw_input,
                        None,
                        &db,
                        &poller,
                        &ytapi,
                        &resolver,
                        Some(twitch.as_ref()),
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search.session.subscribe_in_flight.remove(&key);
                match res {
                    Ok(Ok(ch)) => {
                        view.sync_subscribed_channel(&ch, &key, cx);
                        let title = if ch.title.trim().is_empty() {
                            display_title.as_str()
                        } else {
                            ch.title.as_str()
                        };
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribed", &[("title", title)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_row_callbacks(&self, cx: &mut Context<Self>) -> SearchRowCallbacks {
        let e_play = cx.entity().clone();
        let e_sub = cx.entity().clone();
        let e_block = cx.entity().clone();
        let e_fav = cx.entity().clone();
        let e_pl = cx.entity().clone();
        let e_ctx = cx.entity().clone();
        let e_wl = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();
        let e_lw = cx.entity().clone();
        let e_hover = cx.entity().clone();

        SearchRowCallbacks {
            on_play: Rc::new(move |vid, _, cx| {
                e_play.update(cx, |this, cx| this.search_play_item(vid, cx));
            }),
            on_subscribe: Rc::new(move |input, title, _, cx| {
                e_sub.update(cx, |this, cx| this.search_subscribe(input, title, cx));
            }),
            on_block: Rc::new(move |ch_id, title, _, cx| {
                e_block.update(cx, |this, cx| {
                    this.block_related_channel(0, ch_id, title, cx);
                });
            }),
            on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                e_fav.update(cx, |this, cx| {
                    this.toggle_favorite_for_source(ContextMenuSource::Search, video, faved, cx);
                });
            }),
            on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                e_pl.update(cx, |this, cx| {
                    this.toggle_video_context_menu_from_button(
                        trigger_key,
                        video,
                        (x, y),
                        ContextMenuSource::Search,
                        win,
                        cx,
                    );
                });
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Search, win, cx);
                });
            }),
            on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                e_wl.update(cx, |this, cx| {
                    this.toggle_watch_later_for_source(ContextMenuSource::Search, video, wl, cx);
                });
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
            on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
            }),
            on_hover: Rc::new(move |vid, hovered, _, cx| {
                e_hover.update(cx, |this, _| this.handle_video_row_hover(&vid, hovered));
            }),
        }
    }

    pub(super) fn render_search_tab(
        &mut self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query_non_empty = !self.search.query_input.read(cx).text().trim().is_empty();
        let row_callbacks = self.search_row_callbacks(cx);
        let effective_width = search_effective_width(viewport_width, self.queue_store.panel_open);
        let actions_placement = search_row_width_band(effective_width).actions_placement();
        let row_height = search_virtual_row_height(effective_width, self.density);

        let e_load_more = cx.entity().clone();
        let on_load_more: SearchClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.search_load_more(cx));
        });

        let item_count = self.search.session.display_row_count();
        let list_el = if item_count > 0 {
            let scroll_handle = self.search.list_scroll_handle.clone();
            let row_cbs_vlist = row_callbacks;
            let on_more_vlist = Rc::clone(&on_load_more);
            let vlist = virtual_list(
                "ytb-search-virtual-list",
                item_count,
                row_height,
                &scroll_handle,
                cx,
                move |this, range, window, cx| {
                    let results_len = this.search.session.pagination.results.len();
                    let visible_end = range.end.min(results_len);
                    if range.start < visible_end {
                        let visible_range = range.start..visible_end;
                        if this
                            .search
                            .session
                            .prefetch_guard
                            .should_prefetch(visible_range.clone(), SEARCH_PREFETCH_BUCKET_SIZE)
                        {
                            let covered = prefetch_window_for_visible(
                                results_len,
                                visible_range.start,
                                visible_range.len(),
                                SEARCH_THUMB_PREFETCH_WINDOW,
                            );
                            this.search.session.prefetch_guard.record(
                                visible_range.clone(),
                                SEARCH_PREFETCH_BUCKET_SIZE,
                                covered,
                            );
                            let anchor = visible_range.start;
                            let visible_count = visible_range.len();
                            let entity = cx.entity().clone();
                            window.defer(cx, move |_, cx| {
                                entity.update(cx, |view, cx| {
                                    view.ensure_search_thumbnails_around(anchor, visible_count, cx);
                                });
                            });
                        }
                    }

                    let mut protected_urls = Vec::with_capacity(range.len().saturating_mul(2));
                    for idx in range.clone() {
                        if let Some(item) = this.search.session.pagination.results.get(idx) {
                            push_protected_thumb_urls(
                                &mut protected_urls,
                                &item.video_id,
                                item.thumbnail_url.as_deref(),
                            );
                        }
                    }
                    this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                        tab: NavTab::Search,
                        library_tab: None,
                        playlist_id: None,
                        range: range.clone(),
                        urls: protected_urls,
                    });

                    let active_trigger =
                        this.context_menu.target().and_then(|t| match &t.trigger {
                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                            ContextMenuTrigger::RowRightClick => None,
                        });
                    let selected_vid = this.selected_search_video_id().map(str::to_string);
                    let render_ctx = SearchRowRenderCtx {
                        state: &this.search,
                        image_cache: &this.image_cache,
                        thumbs: &this.thumbs,
                        waiting_ids: &this.live_wait_ids,
                        active_menu_trigger_key: active_trigger,
                        selected_video_id: selected_vid.as_deref(),
                        metrics: this.density.metrics(),
                        theme: this.theme,
                        lang: this.lang,
                    };

                    let mut out = Vec::with_capacity(range.len());
                    for idx in range {
                        if let Some(item) = this.search.session.pagination.results.get(idx) {
                            out.push(render_search_row(
                                idx,
                                item,
                                &render_ctx,
                                &row_cbs_vlist,
                                Some(row_height),
                                actions_placement,
                            ));
                        } else if this.search.session.pagination.has_more && idx == results_len {
                            out.push(render_search_load_more_row(
                                this.search.session.searching,
                                row_height,
                                this.theme,
                                this.lang,
                                Rc::clone(&on_more_vlist),
                            ));
                        }
                    }
                    out
                },
            )
            .size_full();
            let list_source = ScrollbarSource::Uniform(scroll_handle);
            let wrapped = wrap_scroll_size_full(
                vlist,
                "ytb-search-virtual-list-scrollbar",
                list_source,
                self.search.list_scrollbar.clone(),
                self.search.list_pane.clone(),
                self.theme,
                Some(self.autoscroll_bind(ScrollTargetKey::SearchList, cx)),
                cx,
            );
            Some(wrapped.into_any_element())
        } else {
            self.clear_protected_thumbnail_keys();
            None
        };

        let e_search = cx.entity().clone();
        let e_retry = cx.entity().clone();
        render_search_page(
            &self.search,
            query_non_empty,
            list_el,
            self.theme,
            self.lang,
            SearchPageCallbacks {
                on_search: Rc::new(move |_, cx| {
                    e_search.update(cx, |this, cx| this.search_submit(cx));
                }),
                on_load_more,
                on_retry: Rc::new(move |_, cx| {
                    e_retry.update(cx, |this, cx| this.search_retry(cx));
                }),
            },
        )
    }
}
