//! ライブラリ画面 `/library` の横断検索・視聴統計タブ非同期ハンドラ。

use std::time::Duration;

use gpui::Context;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_reload, should_close_context_menu_on_library_reset,
};
use crate::i18n::t_fmt;
use crate::logic::async_guard::GenerationToken;
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{LibraryTab, LIBRARY_SEARCH_DEBOUNCE_MS, LIBRARY_SEARCH_LIMIT};

use super::super::ShellView;

impl ShellView {
    // ---- 横断検索タブ ----

    pub(in crate::shell) fn library_on_search_query_change(
        &mut self,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let (req, maybe_q) = self.library.session.set_search_query(value);
        match maybe_q {
            None => {
                if self.library.session.active_tab == LibraryTab::Search
                    && should_close_context_menu_on_library_reset(self.context_menu.target())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
                cx.notify();
            }
            Some(q) => {
                cx.notify();
                self.spawn_library_search(req, q, true, false, cx);
            }
        }
    }

    pub(in crate::shell) fn library_submit_search(&mut self, cx: &mut Context<Self>) {
        let value = self.library.cross_search_input.read(cx).text().to_string();
        let (req, maybe_q) = self.library.session.set_search_query(value);
        match maybe_q {
            None => {
                if self.library.session.active_tab == LibraryTab::Search
                    && should_close_context_menu_on_library_reset(self.context_menu.target())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
                cx.notify();
            }
            Some(q) => {
                cx.notify();
                self.spawn_library_search(req, q, false, false, cx);
            }
        }
    }

    pub(in crate::shell) fn library_refresh_search_now(&mut self, cx: &mut Context<Self>) {
        let Some((req, q)) = self.library.session.begin_search_refresh() else {
            return;
        };
        self.spawn_library_search(req, q, false, true, cx);
    }

    fn spawn_library_search(
        &mut self,
        req: GenerationToken,
        query: String,
        debounce: bool,
        same_filter: bool,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if debounce {
                let _ = rt
                    .spawn(async move {
                        tokio::time::sleep(Duration::from_millis(LIBRARY_SEARCH_DEBOUNCE_MS)).await;
                    })
                    .await;
                let still_current = this
                    .update(cx, |view, _| {
                        view.library.session.search_req.is_current(req)
                    })
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
            }
            let res = rt
                .spawn(async move {
                    workflow::library::library_search(&query, Some(LIBRARY_SEARCH_LIMIT), &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.apply_search(req, items) {
                            view.cancel_autoscroll(cx);
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target(),
                                view.library.session.active_tab == LibraryTab::Search,
                                same_filter,
                                |vid| {
                                    view.library
                                        .session
                                        .search_items
                                        .iter()
                                        .any(|it| it.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Search,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_search_err(req) {
                            if view.library.session.active_tab == LibraryTab::Search
                                && should_close_context_menu_on_library_reset(
                                    view.context_menu.target(),
                                )
                            {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_search_err(req) {
                            if view.library.session.active_tab == LibraryTab::Search
                                && should_close_context_menu_on_library_reset(
                                    view.context_menu.target(),
                                )
                            {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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

    // ---- 視聴統計タブ ----

    pub(in crate::shell) fn library_load_stats(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_stats_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_stats(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(stats)) => {
                        let _ = view.library.session.apply_stats(req, stats);
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_stats_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.stats.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_stats_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.stats.failed", &[("message", &msg)]),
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

    pub(super) fn library_reload_stats_manual(&mut self, cx: &mut Context<Self>) {
        if self.library.session.stats_loading {
            return;
        }
        self.library_load_stats(cx);
    }
}
