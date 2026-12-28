//! ライブラリ画面 `/library` の視聴履歴タブ非同期ハンドラ（検索・ページング・削除・Undo 復元）。

use std::time::Duration;

use gpui::Context;
use ytb_core::model::WatchHistory;
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_item_removal, should_close_context_menu_on_library_reload,
};
use crate::i18n::{t, t_fmt};
use crate::logic::async_guard::GenerationToken;
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{
    normalize_library_search_query, should_debounce_history_query, LibraryTab,
    LIBRARY_HISTORY_PAGE_LIMIT, LIBRARY_SEARCH_DEBOUNCE_MS,
};

use super::super::{NavTab, ShellView, NORMAL_TOAST_DURATION};

impl ShellView {
    // ---- 視聴履歴タブ ----

    pub(in crate::shell) fn library_load_history_initial(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_history_load();
        let query = self.library.session.history_query.clone();
        self.spawn_library_history_initial(req, query, false, true, cx);
    }

    pub(in crate::shell) fn library_on_history_query_change(
        &mut self,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let debounce = should_debounce_history_query(&value);
        let req = self.library.session.set_history_query(value.clone());
        cx.notify();
        self.spawn_library_history_initial(req, value, debounce, false, cx);
    }

    pub(in crate::shell) fn library_submit_history_search(&mut self, cx: &mut Context<Self>) {
        let value = self
            .library
            .history_search_input
            .read(cx)
            .text()
            .to_string();
        let req = self.library.session.set_history_query(value.clone());
        cx.notify();
        self.spawn_library_history_initial(req, value, false, false, cx);
    }

    fn spawn_library_history_initial(
        &mut self,
        req: GenerationToken,
        query: String,
        debounce: bool,
        same_filter: bool,
        cx: &mut Context<Self>,
    ) {
        let svc = self.library.session.service_filter;
        let service_param = svc.as_db_filter().map(str::to_string);
        self.library.session.history_loaded_service = Some(svc);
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
                        view.library.session.history_req.is_current(req)
                    })
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
            }
            let res = rt
                .spawn(async move {
                    workflow::library::history_list_for_service(
                        None,
                        Some(query),
                        service_param,
                        Some(LIBRARY_HISTORY_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        if view.library.apply_history_initial(req, page) {
                            view.cancel_autoscroll(cx);
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target(),
                                view.library.session.active_tab == LibraryTab::History,
                                same_filter,
                                |vid| {
                                    view.library
                                        .session
                                        .history
                                        .iter()
                                        .any(|h| h.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::History,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_history_err(req) {
                            view.library.session.history_loaded_service = None;
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_history_err(req) {
                            view.library.session.history_loaded_service = None;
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

    pub(super) fn library_load_more_history(&mut self, cx: &mut Context<Self>) {
        let Some((req, cursor, query)) = self.library.session.begin_history_load_more() else {
            return;
        };
        let service_param = self
            .library
            .session
            .service_filter
            .as_db_filter()
            .map(str::to_string);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::library::history_list_for_service(
                        Some(cursor),
                        Some(query),
                        service_param,
                        Some(LIBRARY_HISTORY_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        let prev_len = view.library.session.history.len();
                        if view.library.session.apply_history_load_more(req, page) {
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::History,
                                prev_len,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_history_load_more_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_history_load_more_err(req) {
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

    pub(super) fn library_remove_history(&mut self, video_id: String, cx: &mut Context<Self>) {
        let Some(permit) = self
            .library
            .session
            .history_in_flight
            .try_acquire(video_id.clone())
        else {
            return;
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let vid_req = video_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_remove(&vid_req, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                match res {
                    Ok(Ok(removed_snapshot)) => {
                        let was_loading_initial = view.library.session.history_loading;
                        view.library.session.remove_history_local(&video_id);
                        if was_loading_initial {
                            // 先行していた削除前 WAL スナップショットの応答による復活を防ぐため再取得する
                            view.library_load_history_initial(cx);
                        }
                        if view.library.session.active_tab == LibraryTab::History
                            && should_close_context_menu_on_library_item_removal(
                                view.context_menu.target(),
                                &video_id,
                            )
                        {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.refresh_resume_hint_now(cx);
                        if view.library.session.active_tab == LibraryTab::Stats {
                            view.library_load_stats(cx);
                        }
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        if let Some(snapshot) = removed_snapshot {
                            view.push_toast_with_action(
                                t(view.lang, "library.removed").to_string(),
                                ToastKind::Info,
                                Some(t(view.lang, "library.undo").into()),
                                Some(ToastAction::RestoreHistory(snapshot)),
                                NORMAL_TOAST_DURATION,
                                cx,
                            );
                        } else {
                            view.push_toast(
                                t(view.lang, "library.removed").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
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

    pub(in crate::shell) fn restore_history(
        &mut self,
        entry: WatchHistory,
        cx: &mut Context<Self>,
    ) {
        let vid = entry.video_id.clone();
        let Some(permit) = self
            .library
            .session
            .history_in_flight
            .try_acquire(vid.clone())
        else {
            return;
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_restore(entry, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
                match res {
                    Ok(Ok(())) => {
                        view.library
                            .session
                            .history_removed_during_load
                            .remove(&vid);
                        view.refresh_resume_hint_now(cx);
                        if view.library.session.initialized || view.active_tab == NavTab::Library {
                            view.library_load_history_initial(cx);
                            if view.library.session.active_tab == LibraryTab::Stats {
                                view.library_load_stats(cx);
                            }
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        view.push_toast(
                            t(view.lang, "library.restored").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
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
}
