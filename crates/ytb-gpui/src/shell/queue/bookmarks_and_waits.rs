//! ブックマークとライブ待機の取得・追加・編集・再生・削除操作。

use std::sync::Arc;

use gpui::Context;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::i18n::{t, t_fmt};
use crate::logic::bookmark::{
    bookmark_compare, fmt_bookmark_sec, fmt_bookmark_sec_i64, normalize_bookmark_label,
};
use crate::logic::livewait::live_wait_compare;

use super::super::{NavTab, ShellView};

impl ShellView {
    pub(in crate::shell) fn refresh_bookmarks(&mut self, cx: &mut Context<Self>) {
        self.bookmarks_req = self.bookmarks_req.wrapping_add(1);
        let req = self.bookmarks_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.bookmarks_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(bookmark_compare);
                        if view
                            .bookmark_edit
                            .should_cancel_for_list(list.iter().map(|b| b.id))
                        {
                            view.cancel_bookmark_label_edit(cx);
                        }
                        view.bookmarks = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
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

    pub(in crate::shell) fn add_bookmark(
        &mut self,
        video_id: String,
        position_sec: f64,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::bookmark::bookmark_add(&video_id, position_sec, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(Some(saved))) => {
                    let pos = fmt_bookmark_sec_i64(saved.position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.saved", &[("position", &pos)]),
                        ToastKind::Success,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Ok(None)) => {
                    let pos = fmt_bookmark_sec(position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.duplicate", &[("position", &pos)]),
                        ToastKind::Info,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn remove_bookmark(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.bookmark_edit.should_cancel_for_removed(id) {
            self.cancel_bookmark_label_edit(cx);
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_remove(id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    view.push_toast(
                        t(view.lang, "bookmark.removed").to_string(),
                        ToastKind::Info,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn commit_bookmark_label_edit(&mut self, cx: &mut Context<Self>) {
        let Some((id, edit_gen)) = self.bookmark_edit.begin_save() else {
            return;
        };
        let pos_sec = self
            .bookmarks
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.position_sec)
            .unwrap_or(0);
        let raw = self.bookmark_label_input.read(cx).text().to_string();
        let label = normalize_bookmark_label(&raw, pos_sec);
        cx.notify();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_set_label(id, &label, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                let succeeded = matches!(res, Ok(Ok(_)));
                // 対象 ID・編集世代の双方一致時のみ saving 解除・編集終了・入力クリアを行う
                if view.bookmark_edit.finish_save(id, edit_gen, succeeded) {
                    view.bookmark_label_input
                        .update(cx, |inp, cx| inp.set_text("", cx));
                }
                match res {
                    Ok(Ok(_)) => {
                        view.push_toast(
                            t(view.lang, "bookmark.labelSaved").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_bookmarks(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn play_bookmark(
        &mut self,
        video_id: String,
        position_sec: i64,
        cx: &mut Context<Self>,
    ) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(
                        &video_id,
                        false,
                        None,
                        Some(position_sec.max(0) as f64),
                        &players,
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if view.navigate_on_play {
                        view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    view.push_play_error_toast(&e, "bookmark.playFailed", cx);
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.playFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn refresh_live_waits(&mut self, cx: &mut Context<Self>) {
        self.live_waits_req = self.live_waits_req.wrapping_add(1);
        let req = self.live_waits_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::livewait::live_wait_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.live_waits_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(live_wait_compare);
                        view.live_wait_ids = list.iter().map(|w| w.video_id.clone()).collect();
                        view.live_waits = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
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

    pub(super) fn remove_live_wait(&mut self, video_id: String, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::livewait::live_wait_remove(&video_id, &db, event_sink.as_ref()).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    view.push_toast(
                        t(view.lang, "livewait.removed").to_string(),
                        ToastKind::Info,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }
}
