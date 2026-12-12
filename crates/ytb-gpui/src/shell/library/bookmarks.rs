//! ライブラリ画面 `/library` のお気に入り・あとで見るタブ非同期ハンドラ。

use gpui::Context;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_reload, ContextMenuSource,
};
use crate::i18n::t_fmt;
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{
    resolve_favorite_video_ref, resolve_watch_later_video_ref, LibraryTab,
};

use super::super::ShellView;

impl ShellView {
    // ---- お気に入りタブ ----

    pub(in crate::shell) fn library_load_favorites(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_favorites_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::favorite_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.session.apply_favorites(req, items) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target(),
                                view.library.session.active_tab == LibraryTab::Favorites,
                                true,
                                |vid| {
                                    view.library
                                        .session
                                        .favorites
                                        .iter()
                                        .any(|f| f.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Favorites,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.favorites_req.is_current(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.favorites_req.is_current(req) {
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

    pub(super) fn library_remove_favorite(&mut self, video_id: String, cx: &mut Context<Self>) {
        let vref = resolve_favorite_video_ref(&self.library.session.favorites, video_id);
        self.toggle_favorite_for_source(ContextMenuSource::Library, vref, true, cx);
    }

    // ---- あとで見るタブ ----

    pub(in crate::shell) fn library_load_watch_later(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_watch_later_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::watch_later_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.session.apply_watch_later(req, items) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target(),
                                view.library.session.active_tab == LibraryTab::WatchLater,
                                true,
                                |vid| {
                                    view.library
                                        .session
                                        .watch_later
                                        .iter()
                                        .any(|w| w.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::WatchLater,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.watch_later_req.is_current(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.watch_later_req.is_current(req) {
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

    pub(super) fn library_remove_watch_later(&mut self, video_id: String, cx: &mut Context<Self>) {
        let vref = resolve_watch_later_video_ref(&self.library.session.watch_later, video_id);
        self.toggle_watch_later_for_source(ContextMenuSource::Library, vref, true, cx);
    }
}
