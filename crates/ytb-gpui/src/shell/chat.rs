//! ライブチャット埋め込みパネル・イベント配送・独立ポップアップ窓 `/chat` 起動制御。
//!
//! - 100ms 単発タイマーによるバッチフラッシュのみを使用（常時ポーリング禁止、`M5 == 0.0` 維持）
//! - 一時閉鎖中も共有ポーラー稼働中はメモリ内へ蓄積し、再開時に一括反映
//! - 動画切替・プレイヤー終了・閉鎖・`Lagged` 時に未フラッシュタイマーとバッファを破棄し
//!   `ChatPoller::release` を対称実行
//! - ポップアップ切替時は先に `POPUP_CONSUMER` を登録してからパネルを閉じ `panel:<id>` を解放

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    div, point, prelude::*, px, size, App, Bounds, Context, Entity, FollowMode, FontWeight,
    IntoElement, ListState, Render, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions,
};
use tokio::sync::oneshot;
use ytb_core::chat::popup::parse_popup_geometry;
use ytb_core::chat::{
    POPUP_CONSUMER, SETTING_CHAT_POPUP_FONT_SIZE, SETTING_CHAT_POPUP_GEOMETRY,
    SETTING_CHAT_POPUP_ONTOP, SETTING_CHAT_POPUP_OPACITY, SETTING_CHAT_POPUP_SHOW_AUTHOR,
};
use ytb_core::model::{ChatEvent, ChatReset, ChatStatus, PlayerState};
use ytb_core::mpv::parse_default_on_bool;
use ytb_core::workflow;

use crate::components::button::{button, ButtonVariant};
use crate::components::chat_list::{
    create_chat_list_state, reconcile_chat_list_state, render_chat_item, render_chat_list,
    reset_chat_list_state, sync_chat_list_state, ChatListOptions, ChatListStyleSig,
};
use crate::components::scrollbar::{
    AutoScrollBind, ScrollTargetKey, ScrollablePane, VerticalScrollbarView,
};
use crate::components::toast::ToastKind;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::chat::{
    compact_chat_buffer_with_delta, enqueue_chat_events, plan_chat_panel_cleanup,
    plan_chat_panel_reconcile, push_buffered_chat_events, reset_chat_buffer,
    resolve_popup_window_placement, should_accept_open_panel, ChatBufferState,
    ChatPanelCleanupPlan, PopupDisplayPrefs, CHAT_BATCH_WINDOW_MS, CHAT_CAP,
};
use crate::pages::chat_popup::{ChatPopupInit, ChatPopupView};
use crate::theme::Theme;

use super::{ChatPanelState, ShellView};

const POPUP_MIN_WIDTH_PX: f32 = 260.0;
const POPUP_MIN_HEIGHT_PX: f32 = 240.0;

pub(super) type EmbeddedChatPopupCb = Rc<dyn Fn(u32, String, &mut Window, &mut App) + 'static>;

/// 埋め込みライブチャットパネルを `ShellView` から切り離す独立 `Render` Entity。
pub(super) struct EmbeddedChatView {
    instance_id: u32,
    video_id: String,
    status: Option<String>,
    buffer: ChatBufferState,
    list_state: ListState,
    list_style_sig: Option<ChatListStyleSig>,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    theme: Theme,
    lang: Language,
    tz_offset_minutes: i32,
    autoscroll: Option<AutoScrollBind>,
    on_open_popup: EmbeddedChatPopupCb,
}

impl EmbeddedChatView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        instance_id: u32,
        video_id: String,
        scrollbar: Entity<VerticalScrollbarView>,
        theme: Theme,
        lang: Language,
        tz_offset_minutes: i32,
        autoscroll: Option<AutoScrollBind>,
        on_open_popup: EmbeddedChatPopupCb,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            instance_id,
            video_id,
            status: None,
            buffer: ChatBufferState::new(),
            list_state: create_chat_list_state(),
            list_style_sig: None,
            scrollbar,
            pane: cx.new(|_| ScrollablePane::new()),
            theme,
            lang,
            tz_offset_minutes,
            autoscroll,
            on_open_popup,
        }
    }

    pub(super) fn sync_prefs(
        &mut self,
        theme: Theme,
        lang: Language,
        tz_offset_minutes: i32,
    ) -> bool {
        let changed = self.theme.kind != theme.kind
            || self.lang != lang
            || self.tz_offset_minutes != tz_offset_minutes;
        if changed {
            self.theme = theme;
            self.lang = lang;
            self.tz_offset_minutes = tz_offset_minutes;
        }
        changed
    }
}

impl Render for EmbeddedChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let instance_id = self.instance_id;
        let vid_for_popup = self.video_id.clone();
        let on_open_popup = Rc::clone(&self.on_open_popup);

        let mut panel_div = div()
            .id(SharedString::from(format!("p-{instance_id}-chat-panel")))
            .p_3()
            .rounded_md()
            .bg(theme.bg_inset)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_strong)
                            .child(t(lang, "chat.title")),
                    )
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-chat-popup")),
                            t(lang, "chat.popup"),
                            ButtonVariant::Ghost,
                            false,
                            theme,
                            move |_, win, cx| {
                                on_open_popup(instance_id, vid_for_popup.clone(), win, cx);
                            },
                        )
                        .tooltip(text_tooltip(t(lang, "chat.popup.hint"), theme)),
                    ),
            );

        if let Some(status) = &self.status {
            panel_div =
                panel_div.child(div().text_xs().text_color(theme.warn).child(status.clone()));
        }
        let item_count = self.buffer.items.len();
        let opts = ChatListOptions {
            id: SharedString::from(format!("p-{instance_id}-chat-list")),
            show_author: true,
            show_badges: true,
            fill_height: false,
            font_size_px: 14.0,
            tz_offset_minutes: self.tz_offset_minutes,
        };
        reconcile_chat_list_state(
            &self.list_state,
            item_count,
            &mut self.list_style_sig,
            &opts,
            lang,
        );
        let row_opts = opts.clone();
        let view_weak = cx.entity().downgrade();
        panel_div = panel_div.child(render_chat_list(
            item_count,
            &self.list_state,
            self.scrollbar.clone(),
            self.pane.clone(),
            self.autoscroll.clone(),
            opts,
            theme,
            lang,
            move |ix, _win, cx| {
                let Some(entity) = view_weak.upgrade() else {
                    return div().into_any_element();
                };
                let Some(item) = entity.read(cx).buffer.items.get(ix) else {
                    return div().into_any_element();
                };
                render_chat_item(item, &row_opts, theme, lang)
            },
            cx,
        ));

        panel_div
    }
}

impl ShellView {
    // =========================================================================
    // 埋め込み ChatPanel 操作
    // =========================================================================

    /// 指定プレイヤーの埋め込みチャットに紐づくドラッグ・ホバー・オートスクロールを解除する。
    fn cancel_embedded_chat_scroll_interaction(
        &self,
        instance_id: u32,
        scrollbar: Option<&gpui::Entity<VerticalScrollbarView>>,
        cx: &mut gpui::App,
    ) {
        if let Some(sb) = scrollbar {
            sb.update(cx, |s, cx| {
                s.reset_interaction(cx);
            });
        }
        self.autoscroll.update(cx, |a, cx| {
            if a.is_active_for(ScrollTargetKey::EmbeddedChat(instance_id)) && a.cancel() {
                cx.notify();
            }
        });
    }

    fn ensure_chat_panel_open(
        &mut self,
        instance_id: u32,
        video_id: &str,
        cx: &mut Context<Self>,
    ) -> Entity<EmbeddedChatView> {
        if let Some(panel) = self.chat_panels.get_mut(&instance_id) {
            panel.flush_task = None;
            panel.open = true;
            return panel.view.clone();
        }
        let scrollbar = cx.new(|_| VerticalScrollbarView::new());
        let autoscroll = Some(self.autoscroll_bind(ScrollTargetKey::EmbeddedChat(instance_id), cx));
        let e_popup = cx.entity().clone();
        let on_open_popup: EmbeddedChatPopupCb = Rc::new(move |inst, vid, _, cx| {
            e_popup.update(cx, |this, cx| {
                this.open_chat_popup(inst, vid, cx);
            });
        });
        let theme = self.theme;
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        let vid_owned = video_id.to_string();
        let sb_for_view = scrollbar.clone();
        let view = cx.new(|cx| {
            EmbeddedChatView::new(
                instance_id,
                vid_owned,
                sb_for_view,
                theme,
                lang,
                tz,
                autoscroll,
                on_open_popup,
                cx,
            )
        });
        let view_clone = view.clone();
        self.chat_panels.insert(
            instance_id,
            ChatPanelState {
                video_id: video_id.to_string(),
                open: true,
                scrollbar,
                view,
                flush_task: None,
            },
        );
        view_clone
    }

    pub(super) fn is_chat_panel_open(&self, instance_id: u32, video_id: &str) -> bool {
        self.chat_panels.get(&instance_id).is_some_and(|p| {
            p.open
                && (p.video_id == video_id
                    || self
                        .players
                        .position_of_instance(instance_id, &p.video_id)
                        .is_some())
        })
    }

    /// 埋め込みチャットパネルの開閉をトグルする。
    /// `ChatPoller::acquire` / `release` は Tokio ランタイムへ同期的に入って即実行するため、
    /// 同一動画に対する連続開閉でも `start` / `stop` の順序逆転が起きない。
    pub(super) fn toggle_chat_panel(
        &mut self,
        instance_id: u32,
        _video_id: String,
        cx: &mut Context<Self>,
    ) {
        // 連続再生遷移（continued_video_id）直後や switch 後の不整合を避けるため、
        // 先に PlayerManager 上の現在再生中動画 ID を正として解決する
        let Some(target_vid) = self
            .players
            .list()
            .into_iter()
            .find(|p| p.instance_id == instance_id)
            .map(|p| p.video_id)
        else {
            // プレイヤー終了済みなら残存パネルがあれば破棄・解放して終了する
            self.cleanup_chat_panel(instance_id, None, cx);
            cx.notify();
            return;
        };

        // 現在再生中動画と一致するパネルが開いている場合のみ「閉じる」として扱う
        if self
            .chat_panels
            .get(&instance_id)
            .is_some_and(|p| p.open && p.video_id == target_vid)
        {
            let closed = if let Some(panel) = self.chat_panels.get_mut(&instance_id) {
                panel.flush_task = None;
                panel.open = false;
                Some((panel.scrollbar.clone(), panel.view.clone()))
            } else {
                None
            };
            if let Some((closed_sb, closed_view)) = closed {
                closed_view.update(cx, |v, _| {
                    v.status = None;
                });
                self.cancel_embedded_chat_scroll_interaction(instance_id, Some(&closed_sb), cx);
            } else {
                self.cancel_embedded_chat_scroll_interaction(instance_id, None, cx);
            }
            self.cancel_autoscroll(cx);
            let _ = workflow::chat::chat_stop(&target_vid, Some(instance_id), &self.chat_poller);
            cx.notify();
            return;
        }

        // 同一インスタンスに別動画のパネルが残っていれば先に破棄・解放してから target_vid を開く
        if let Some(prev_vid) = self
            .chat_panels
            .get(&instance_id)
            .filter(|p| p.video_id != target_vid)
            .map(|p| p.video_id.clone())
        {
            self.cleanup_chat_panel(instance_id, Some(&prev_vid), cx);
        }

        if !crate::logic::player::resolve_media_panel_guards(&target_vid).live_chat {
            self.push_toast(
                t_fmt(
                    self.lang,
                    "player.error",
                    &[("message", t(self.lang, "chat.unsupportedService"))],
                ),
                ToastKind::Danger,
                cx,
            );
            return;
        }

        let start_res = {
            let _enter = self.rt_handle.enter();
            workflow::chat::chat_start(&target_vid, Some(instance_id), &self.chat_poller)
        };
        if let Err(e) = start_res {
            let msg = e.to_string();
            self.push_toast(
                t_fmt(self.lang, "player.error", &[("message", &msg)]),
                ToastKind::Danger,
                cx,
            );
            return;
        }

        let view = self.ensure_chat_panel_open(instance_id, &target_vid, cx);
        let theme = self.theme;
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        view.update(cx, |v, cx| {
            v.sync_prefs(theme, lang, tz);
            let delta = compact_chat_buffer_with_delta(&mut v.buffer, CHAT_CAP);
            sync_chat_list_state(&v.list_state, &delta);
            v.status = None;
            v.list_state.set_follow_mode(FollowMode::Tail);
            cx.notify();
        });
        cx.notify();
    }

    /// 同一動画の独立チャットポップアップ窓が現在開いているか返す。
    pub(super) fn has_open_chat_popup(&self, video_id: &str) -> bool {
        self.chat_popups
            .lock()
            .ok()
            .is_some_and(|map| map.contains_key(video_id))
    }

    /// 埋め込みパネルから独立ポップアップ窓 `/chat` へ切り替える。
    /// 既存窓があれば前面化のみ行い、新規作成時は先に `POPUP_CONSUMER` を登録してから
    /// パネルを閉じて `panel:<id>` を解放する（共有ポーラーを途切れさせない）。
    pub(in crate::shell) fn open_chat_popup(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let vid = match workflow::parse_video_id(&video_id) {
            Ok(id) => id,
            Err(e) => {
                let msg = e.to_string();
                self.push_toast(
                    t_fmt(self.lang, "player.error", &[("message", &msg)]),
                    ToastKind::Danger,
                    cx,
                );
                return;
            }
        };
        if !crate::logic::player::resolve_media_panel_guards(&vid).live_chat {
            self.push_toast(
                t_fmt(
                    self.lang,
                    "player.error",
                    &[("message", t(self.lang, "chat.unsupportedService"))],
                ),
                ToastKind::Danger,
                cx,
            );
            return;
        }

        // 起票元インスタンスが実際にこの動画を再生中か PlayerManager で検証する
        if !self.cards.contains_key(&instance_id)
            || self
                .players
                .position_of_instance(instance_id, &vid)
                .is_none()
        {
            return;
        }

        // 既に同一動画のポップアップ窓が開いていれば前面化のみ行い、埋め込みパネルを閉じて解放する
        if self.focus_existing_chat_popup(&vid, cx) {
            self.close_embedded_panel_after_popup(instance_id, &vid, cx);
            return;
        }

        if !self.chat_popup_opening.insert(vid.clone()) {
            return;
        }

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let vid_for_task = vid.clone();
        cx.spawn(async move |this, cx| {
            let db_res = rt
                .spawn_blocking(move || {
                    let ontop = parse_default_on_bool(
                        db.setting_get(SETTING_CHAT_POPUP_ONTOP).ok().flatten(),
                    );
                    let geom = parse_popup_geometry(
                        db.setting_get(SETTING_CHAT_POPUP_GEOMETRY).ok().flatten(),
                    );
                    let author_raw = db
                        .setting_get(SETTING_CHAT_POPUP_SHOW_AUTHOR)
                        .ok()
                        .flatten();
                    let size_raw = db.setting_get(SETTING_CHAT_POPUP_FONT_SIZE).ok().flatten();
                    let opacity_raw = db.setting_get(SETTING_CHAT_POPUP_OPACITY).ok().flatten();
                    let mut prefs = PopupDisplayPrefs::default();
                    prefs.apply_initial_load(author_raw, size_raw, opacity_raw);
                    (ontop, geom, prefs)
                })
                .await;

            let open_prep = this
                .update(cx, |view, cx| {
                    let Ok((ontop, geom, prefs)) = db_res else {
                        view.chat_popup_opening.remove(&vid_for_task);
                        return None;
                    };

                    // DB 読込中に起票元プレイヤーが終了または別動画へ切り替わっていれば起動しない
                    if !view.cards.contains_key(&instance_id)
                        || view
                            .players
                            .position_of_instance(instance_id, &vid_for_task)
                            .is_none()
                    {
                        view.chat_popup_opening.remove(&vid_for_task);
                        return None;
                    }

                    // 待機中に同動画のポップアップが開かれていたら前面化のみ
                    if view.focus_existing_chat_popup(&vid_for_task, cx) {
                        view.close_embedded_panel_after_popup(instance_id, &vid_for_task, cx);
                        view.chat_popup_opening.remove(&vid_for_task);
                        return None;
                    }

                    // 論理モニター矩形を収集し、画面外保存座標をガードする
                    let displays = cx.displays();
                    let logical_monitors: Vec<(i32, i32, u32, u32)> = if !displays.is_empty() {
                        displays
                            .iter()
                            .map(|d| {
                                let b = d.bounds();
                                (
                                    f32::from(b.origin.x).round() as i32,
                                    f32::from(b.origin.y).round() as i32,
                                    f32::from(b.size.width).round().max(0.0) as u32,
                                    f32::from(b.size.height).round().max(0.0) as u32,
                                )
                            })
                            .collect()
                    } else {
                        view.monitor_provider
                            .list_monitors()
                            .into_iter()
                            .map(|m| (m.x, m.y, m.width, m.height))
                            .collect()
                    };

                    let placement = resolve_popup_window_placement(geom, &logical_monitors);
                    let window_size = size(px(placement.width), px(placement.height));
                    let window_bounds = match (placement.x, placement.y) {
                        (Some(x), Some(y)) => WindowBounds::Windowed(Bounds::new(
                            point(px(x as f32), px(y as f32)),
                            window_size,
                        )),
                        _ => WindowBounds::Windowed(Bounds::centered(None, window_size, cx)),
                    };
                    let display_id = placement
                        .display_index
                        .and_then(|idx| displays.get(idx))
                        .map(|d| d.id());
                    let title = format!("{} - {}", t(view.lang, "chat.title"), vid_for_task);

                    // 先にイベント購読・利用者登録・クローズポート登録を行う（作成失敗時は全ロールバック）
                    let event_rx = (view.subscribe_events)();
                    let (close_tx, close_rx) = oneshot::channel::<()>();
                    let close_tx_slot = Arc::new(Mutex::new(Some(close_tx)));
                    {
                        let _enter = view.rt_handle.enter();
                        view.chat_poller
                            .acquire(&vid_for_task, POPUP_CONSUMER, Some(instance_id));
                    }
                    view.popup_registry.register_popup(
                        &vid_for_task,
                        Box::new(move || {
                            if let Ok(mut guard) = close_tx_slot.lock() {
                                if let Some(tx) = guard.take() {
                                    let _ = tx.send(());
                                }
                            }
                        }),
                    );

                    let registry_for_cleanup = Arc::clone(&view.popup_registry);
                    let popups_for_cleanup = Arc::clone(&view.chat_popups);
                    let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel::<()>();
                    let cleanup_tx = std::sync::Mutex::new(Some(cleanup_tx));
                    let init = ChatPopupInit {
                        video_id: vid_for_task.clone(),
                        instance_id,
                        db: view.db.clone(),
                        rt_handle: view.rt_handle.clone(),
                        poller: Arc::clone(&view.chat_poller),
                        players: Arc::clone(&view.players),
                        event_sink: Arc::clone(&view.event_sink),
                        event_rx,
                        close_rx,
                        initial_ontop: ontop,
                        initial_prefs: prefs,
                        initial_theme: view.theme,
                        initial_lang: view.lang,
                        initial_ui_font: view.ui_font,
                        tz_offset_minutes: view.tz_offset_minutes,
                        window_title: title.clone(),
                        on_cleanup: Box::new(move |vid| {
                            registry_for_cleanup.unregister_popup(vid);
                            if let Ok(mut map) = popups_for_cleanup.lock() {
                                map.remove(vid);
                            }
                            if let Some(tx) = cleanup_tx.lock().ok().and_then(|mut g| g.take()) {
                                let _ = tx.send(());
                            }
                        }),
                    };

                    let open_task = cx.open_window(
                        WindowOptions {
                            window_bounds: Some(window_bounds),
                            titlebar: Some(TitlebarOptions {
                                title: Some(SharedString::from(title)),
                                appears_transparent: false,
                                ..Default::default()
                            }),
                            display_id,
                            window_min_size: Some(size(
                                px(POPUP_MIN_WIDTH_PX),
                                px(POPUP_MIN_HEIGHT_PX),
                            )),
                            is_resizable: true,
                            is_movable: true,
                            focus: true,
                            show: true,
                            ..Default::default()
                        },
                        move |window, cx| cx.new(|cx| ChatPopupView::new(init, window, cx)),
                    );

                    Some((
                        open_task,
                        cleanup_rx,
                        Arc::clone(&view.popup_registry),
                        Arc::clone(&view.chat_poller),
                    ))
                })
                .ok()
                .flatten();

            let Some((open_task, cleanup_rx, popup_registry, chat_poller)) = open_prep else {
                return;
            };

            match open_task.await {
                Ok(win_handle) => {
                    // 待機窓で先行クローズ・on_cleanup 済みの窓を生存確認せずに登録すると、
                    // 二度と除去されない破棄済み WindowHandle が chat_popups に残留し
                    // 埋め込みパネルまで誤閉鎖されるため、更新前に生存判定を確定する。
                    let popup_alive = win_handle
                        .update(cx, |popup, window, _| {
                            if popup.is_cleaned_up() {
                                window.remove_window();
                                false
                            } else {
                                window.activate_window();
                                popup.bring_to_front();
                                true
                            }
                        })
                        .unwrap_or(false);
                    let updated = this.update(cx, |view, cx| {
                        match commit_chat_popup_open(
                            &mut view.chat_popup_opening,
                            &view.chat_popups,
                            &vid_for_task,
                            win_handle,
                            popup_alive,
                        ) {
                            PopupOpenCommitOutcome::Registered => {
                                // POPUP_CONSUMER 登録後にパネルを閉じ panel:<id> を解放する
                                view.close_embedded_panel_after_popup(
                                    instance_id,
                                    &vid_for_task,
                                    cx,
                                );
                                // OS ウィンドウ閉鎖・自動閉鎖時にもポップアウトボタンの強調表示を即時解除する
                                cx.spawn(async move |this, cx| {
                                    if cleanup_rx.await.is_ok() {
                                        let _ = this.update(cx, |_, cx| cx.notify());
                                    }
                                })
                                .detach();
                                cx.notify();
                            }
                            PopupOpenCommitOutcome::AlreadyClosed => {
                                cx.notify();
                            }
                        }
                    });
                    if updated.is_err() && popup_alive {
                        // 親 ShellView が窓作成完了前に解放されていた場合は窓と関連リソースを即時回収する
                        let _ = win_handle.update(cx, |view, window, _cx| {
                            view.finalize_cleanup_with_bounds(window);
                            window.remove_window();
                        });
                    }
                }
                Err(e) => {
                    let updated = this.update(cx, |view, cx| {
                        view.chat_popup_opening.remove(&vid_for_task);
                        // 窓作成に失敗した場合は登録済みリソースを対称ロールバックする
                        view.popup_registry.unregister_popup(&vid_for_task);
                        view.chat_poller.release(&vid_for_task, POPUP_CONSUMER);
                        let err_str = e.to_string();
                        let msg =
                            t_fmt(view.lang, "chat.popup.openFailed", &[("message", &err_str)]);
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                    if updated.is_err() {
                        popup_registry.unregister_popup(&vid_for_task);
                        chat_poller.release(&vid_for_task, POPUP_CONSUMER);
                    }
                }
            }
        })
        .detach();
    }

    fn focus_existing_chat_popup(&self, video_id: &str, cx: &mut Context<Self>) -> bool {
        let existing = self
            .chat_popups
            .lock()
            .ok()
            .and_then(|map| map.get(video_id).copied());
        let Some(handle) = existing else {
            return false;
        };
        let focused = handle
            .update(cx, |view, window, _cx| {
                window.activate_window();
                view.bring_to_front();
            })
            .is_ok();
        if !focused {
            if let Ok(mut map) = self.chat_popups.lock() {
                map.remove(video_id);
            }
        }
        focused
    }

    fn close_embedded_panel_after_popup(
        &mut self,
        instance_id: u32,
        video_id: &str,
        cx: &mut Context<Self>,
    ) {
        let closed = if let Some(panel) = self.chat_panels.get_mut(&instance_id) {
            if panel.video_id == video_id && panel.open {
                panel.flush_task = None;
                panel.open = false;
                Some((panel.scrollbar.clone(), panel.view.clone()))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((sb, view)) = closed {
            view.update(cx, |v, _| {
                v.status = None;
            });
            self.cancel_embedded_chat_scroll_interaction(instance_id, Some(&sb), cx);
        }
        let _ = workflow::chat::chat_stop(video_id, Some(instance_id), &self.chat_poller);
        cx.notify();
    }

    // =========================================================================
    // `chat://` イベント処理・ライフサイクルクリーンアップ
    // =========================================================================

    fn dispatch_chat_events_for_video(
        &mut self,
        vid: &str,
        evs: &[ChatEvent],
        schedule_instances: &mut Vec<(u32, String)>,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<(u32, bool, bool, Entity<EmbeddedChatView>)> = self
            .chat_panels
            .iter()
            .filter_map(|(&inst, panel)| {
                if panel.video_id != vid {
                    return None;
                }
                let matches_card = self.cards.get(&inst).is_some_and(|c| {
                    c.state.video_id == vid
                        || self.players.position_of_instance(inst, vid).is_some()
                });
                if !matches_card {
                    return None;
                }
                Some((
                    inst,
                    panel.open,
                    panel.flush_task.is_none(),
                    panel.view.clone(),
                ))
            })
            .collect();
        for (inst, is_open, no_task, view) in targets {
            if is_open {
                let dirty = view.update(cx, |v, _| enqueue_chat_events(&mut v.buffer, evs));
                if dirty && no_task {
                    schedule_instances.push((inst, vid.to_string()));
                }
            } else {
                // 一時閉鎖中（ポップアップ表示中等）も共有ポーラー稼働中は
                // タイマーを起動せずメモリ内へ蓄積し、再開時に一括反映する
                view.update(cx, |v, _| {
                    push_buffered_chat_events(&mut v.buffer, evs, CHAT_CAP);
                });
            }
        }
    }

    pub(super) fn handle_chat_messages(&mut self, events: Vec<ChatEvent>, cx: &mut Context<Self>) {
        if events.is_empty() || self.chat_panels.is_empty() {
            return;
        }

        // 同一動画を複数プレイヤーで再生している場合は該当する全パネルへ配送する
        // （連続再生遷移窓でカード更新前のパネルにも確実に届けるため PlayerManager 側も照合）
        let mut schedule_instances: Vec<(u32, String)> = Vec::new();
        for_each_chat_event_group(events, |vid, evs| {
            self.dispatch_chat_events_for_video(vid, evs, &mut schedule_instances, cx);
        });

        for (inst, vid) in schedule_instances {
            let task = cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(CHAT_BATCH_WINDOW_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let matches_card = view.cards.get(&inst).is_some_and(|c| {
                        c.state.video_id == vid
                            || view.players.position_of_instance(inst, &vid).is_some()
                    });
                    let Some((panel_open, panel_vid, sb_entity, chat_view)) =
                        view.chat_panels.get_mut(&inst).map(|panel| {
                            panel.flush_task = None;
                            (
                                panel.open,
                                panel.video_id.clone(),
                                panel.scrollbar.clone(),
                                panel.view.clone(),
                            )
                        })
                    else {
                        return;
                    };
                    if !matches_card || panel_vid != vid || !panel_open {
                        return;
                    }
                    let is_user_scrolling = sb_entity.read(cx).is_dragging()
                        || view
                            .autoscroll
                            .read(cx)
                            .is_active_for(ScrollTargetKey::EmbeddedChat(inst));
                    chat_view.update(cx, |v, cx| {
                        let delta = compact_chat_buffer_with_delta(&mut v.buffer, CHAT_CAP);
                        sync_chat_list_state(&v.list_state, &delta);
                        if is_user_scrolling {
                            v.list_state.pause_following_tail();
                        }
                        cx.notify();
                    });
                });
            });
            if let Some(panel) = self.chat_panels.get_mut(&inst) {
                panel.flush_task = Some(task);
            }
        }
    }

    pub(super) fn handle_chat_status(&mut self, status: ChatStatus, cx: &mut Context<Self>) {
        if let Some(vid) = status.video_id.as_deref() {
            let targets: Vec<Entity<EmbeddedChatView>> = self
                .chat_panels
                .iter()
                .filter_map(|(&inst, panel)| {
                    if panel.open
                        && panel.video_id == vid
                        && self.cards.get(&inst).is_some_and(|c| {
                            c.state.video_id == vid
                                || self.players.position_of_instance(inst, vid).is_some()
                        })
                    {
                        Some(panel.view.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for view in targets {
                view.update(cx, |v, cx| {
                    v.status = Some(status.message.clone());
                    cx.notify();
                });
            }
        }
        if status.level != "info" {
            let kind = match status.level.as_str() {
                "error" => ToastKind::Danger,
                _ => ToastKind::Warn,
            };
            self.push_toast(
                t_fmt(self.lang, "chat.status", &[("message", &status.message)]),
                kind,
                cx,
            );
        }
    }

    pub(super) fn handle_chat_reset(&mut self, reset: ChatReset, cx: &mut Context<Self>) {
        let targets: Vec<(u32, Entity<VerticalScrollbarView>, Entity<EmbeddedChatView>)> = self
            .chat_panels
            .iter_mut()
            .filter_map(|(&inst, panel)| {
                // 遷移窓中の旧カード video_id 宛てリセットで新動画パネルを消去しないよう panel.video_id 一致のみ対象にする
                if panel.video_id == reset.video_id {
                    panel.flush_task = None;
                    Some((inst, panel.scrollbar.clone(), panel.view.clone()))
                } else {
                    None
                }
            })
            .collect();
        for (inst, scrollbar, view) in targets {
            // リセット後の再アンカー新着バッチで flush_task が pause_following_tail() を
            // 誤発火させないよう、ListState 初期化前にドラッグ・オートスクロールを必ず解除する。
            self.cancel_embedded_chat_scroll_interaction(inst, Some(&scrollbar), cx);
            view.update(cx, |v, cx| {
                reset_chat_buffer(&mut v.buffer);
                reset_chat_list_state(&v.list_state);
                cx.notify();
            });
        }
    }

    pub(super) fn handle_chat_open_panel(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let card = self.cards.get(&instance_id);
        let player_matches = self
            .players
            .position_of_instance(instance_id, &video_id)
            .is_some();
        if !should_accept_open_panel(
            card.is_some(),
            card.map(|c| c.state.video_id.as_str()),
            player_matches,
            &video_id,
        ) {
            // `chat_popup_return_prepare` で先行登録された `panel:<id>` のリークを防ぐため必ず解放する
            let _ = workflow::chat::chat_stop(&video_id, Some(instance_id), &self.chat_poller);
            return;
        }
        if let Some(prev_vid) = self
            .chat_panels
            .get(&instance_id)
            .filter(|p| p.video_id != video_id)
            .map(|p| p.video_id.clone())
        {
            self.cleanup_chat_panel(instance_id, Some(&prev_vid), cx);
        }
        self.cancel_embedded_chat_scroll_interaction(instance_id, None, cx);

        let view = self.ensure_chat_panel_open(instance_id, &video_id, cx);
        let theme = self.theme;
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        view.update(cx, |v, cx| {
            v.sync_prefs(theme, lang, tz);
            let delta = compact_chat_buffer_with_delta(&mut v.buffer, CHAT_CAP);
            sync_chat_list_state(&v.list_state, &delta);
            v.status = None;
            v.list_state.set_follow_mode(FollowMode::Tail);
            cx.notify();
        });
        cx.notify();
    }

    /// `upsert_player_state` 到着時に、遷移窓中の `PlayerManager::switch`（第三動画・元動画復帰）を含む
    /// 不整合パネルを掃除し、旧動画の利用者を確実に解放する。
    pub(super) fn reconcile_chat_panel_on_player_state(
        &mut self,
        instance_id: u32,
        prev_card_video_id: Option<&str>,
        current_state_video_id: &str,
        cx: &mut gpui::App,
    ) {
        let existing_panel_vid = self
            .chat_panels
            .get(&instance_id)
            .map(|p| p.video_id.clone());
        let player_matches_existing_panel = existing_panel_vid.as_deref().is_some_and(|vid| {
            self.players
                .position_of_instance(instance_id, vid)
                .is_some()
        });
        let plan = plan_chat_panel_reconcile(
            existing_panel_vid.as_deref(),
            prev_card_video_id,
            current_state_video_id,
            player_matches_existing_panel,
        );
        if plan.remove_panel {
            if let Some(mut removed) = self.chat_panels.remove(&instance_id) {
                removed.flush_task = None;
                self.cancel_embedded_chat_scroll_interaction(
                    instance_id,
                    Some(&removed.scrollbar),
                    cx,
                );
            }
        }
        for vid in plan.release_video_ids {
            let _ = workflow::chat::chat_stop(&vid, Some(instance_id), &self.chat_poller);
        }
    }

    /// 動画切替・プレイヤー終了・閉鎖時に旧動画の未フラッシュタイマーとバッファを破棄し、
    /// `ChatPoller::release` で利用者解除する。
    /// `video_id == Some(expected)` の場合、既に別動画のパネルへ切替済みであれば新パネルを保持し
    /// `expected` 側の利用者解放のみを行う。
    pub(super) fn cleanup_chat_panel(
        &mut self,
        instance_id: u32,
        video_id: Option<&str>,
        cx: &mut gpui::App,
    ) {
        let plan = plan_chat_panel_cleanup(
            self.chat_panels
                .get(&instance_id)
                .map(|p| p.video_id.as_str()),
            video_id,
            self.cards
                .get(&instance_id)
                .map(|c| c.state.video_id.as_str()),
        );
        match plan {
            ChatPanelCleanupPlan::RemoveAndRelease(vid) => {
                if let Some(mut removed) = self.chat_panels.remove(&instance_id) {
                    removed.flush_task = None;
                    self.cancel_embedded_chat_scroll_interaction(
                        instance_id,
                        Some(&removed.scrollbar),
                        cx,
                    );
                }
                let _ = workflow::chat::chat_stop(&vid, Some(instance_id), &self.chat_poller);
            }
            ChatPanelCleanupPlan::KeepPanelAndRelease(vid) => {
                let _ = workflow::chat::chat_stop(&vid, Some(instance_id), &self.chat_poller);
            }
            ChatPanelCleanupPlan::Noop => {}
        }
    }

    /// `RecvError::Lagged` 復帰時に生存していない・または再生動画が変わったパネルを掃除し、
    /// `chat://open_panel` 欠落による未展開 `panel:<id>` 利用者リークも冪等に回収する。
    pub(super) fn prune_chat_panels_for_live_instances(
        &mut self,
        live: &[PlayerState],
        cx: &mut gpui::App,
    ) {
        let live_map: HashMap<u32, &str> = live
            .iter()
            .map(|s| (s.instance_id, s.video_id.as_str()))
            .collect();
        let stale: Vec<(u32, String)> = self
            .chat_panels
            .iter()
            .filter(|(&inst, panel)| live_map.get(&inst).copied() != Some(panel.video_id.as_str()))
            .map(|(&inst, panel)| (inst, panel.video_id.clone()))
            .collect();
        for (inst, vid) in stale {
            self.cleanup_chat_panel(inst, Some(&vid), cx);
        }
        for state in live {
            let has_open_panel = self
                .chat_panels
                .get(&state.instance_id)
                .is_some_and(|p| p.open && p.video_id == state.video_id);
            if !has_open_panel {
                let _ = workflow::chat::chat_stop(
                    &state.video_id,
                    Some(state.instance_id),
                    &self.chat_poller,
                );
            }
        }
    }

    // =========================================================================
    // 埋め込み ChatPanel 描画
    // =========================================================================

    pub(super) fn render_chat_panel(
        &self,
        instance_id: u32,
        _video_id: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(panel) = self.chat_panels.get(&instance_id) else {
            return div().into_any_element();
        };
        let theme = self.theme;
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        panel.view.update(cx, |v, _| {
            v.sync_prefs(theme, lang, tz);
        });
        panel.view.clone().into_any_element()
    }
}

/// 非同期 `cx.open_window` 完了後のチャットポップアップ状態収束結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupOpenCommitOutcome {
    /// 窓が生存しているため `chat_popups` へ登録し、埋め込みパネルを閉じてよい。
    Registered,
    /// 待機中に先行クローズ／`on_cleanup` 済みだったため登録せず埋め込みパネルも維持する。
    AlreadyClosed,
}

/// 非同期 `cx.open_window` 完了時の `chat_popup_opening`・`chat_popups` 状態収束を確定する。
///
/// `popup_alive == false`（待機窓での先行クローズ・`on_cleanup` 済み）のときは
/// `chat_popups` へ破棄済みハンドルを挿入せず、呼び出し側でも埋め込みパネル閉鎖を行わない。
fn commit_chat_popup_open<H>(
    opening: &mut std::collections::HashSet<String>,
    popups: &Mutex<HashMap<String, H>>,
    video_id: &str,
    win_handle: H,
    popup_alive: bool,
) -> PopupOpenCommitOutcome {
    opening.remove(video_id);
    if !popup_alive {
        return PopupOpenCommitOutcome::AlreadyClosed;
    }
    if let Ok(mut map) = popups.lock() {
        map.insert(video_id.to_string(), win_handle);
    }
    PopupOpenCommitOutcome::Registered
}

/// 受信した `ChatEvent` 群を `video_id` 単位のスライスとして配送先クロージャへ渡す。
///
/// 全メッセージが同一 `video_id` の場合は `HashMap` 構築を回避し、単一スライスで高速配送する。
fn for_each_chat_event_group(events: Vec<ChatEvent>, mut f: impl FnMut(&str, &[ChatEvent])) {
    let Some(first) = events.first() else {
        return;
    };
    let first_vid = first.video_id.as_str();
    if events[1..].iter().all(|ev| ev.video_id == first_vid) {
        f(first_vid, &events);
        return;
    }
    let mut by_video: HashMap<String, Vec<ChatEvent>> = HashMap::new();
    for ev in events {
        by_video.entry(ev.video_id.clone()).or_default().push(ev);
    }
    for (vid, evs) in &by_video {
        f(vid, evs);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    use ytb_core::model::{ChatEvent, ChatKind};

    use super::{commit_chat_popup_open, for_each_chat_event_group, PopupOpenCommitOutcome};

    fn make_chat_event(video_id: &str, item_id: &str) -> ChatEvent {
        ChatEvent {
            item_id: item_id.to_string(),
            video_id: video_id.to_string(),
            posted_at_usec: 1_000,
            author_channel_id: None,
            author_name: Some("user".to_string()),
            kind: ChatKind::Text,
            message: format!("msg-{item_id}"),
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        }
    }

    /// CH-10: 非同期 `cx.open_window` 待機窓で先行クローズ（`on_cleanup` 空振り）が起きた場合、
    /// 破棄済みハンドルを `chat_popups` へ残留させず埋め込みパネル閉鎖も抑止する。
    #[test]
    fn ch_10_async_open_window_early_close_does_not_leak_handle_or_close_panel() {
        let mut opening = HashSet::from(["vidA".to_string(), "vidKeep".to_string()]);
        let popups: Mutex<HashMap<String, u32>> = Mutex::new(HashMap::from([("other".into(), 99)]));

        // 先行 on_cleanup で map.remove("vidA") が空振りした状態を模擬
        assert!(popups.lock().unwrap().remove("vidA").is_none());

        // popup_alive == false のときは破棄済みハンドルを登録せず AlreadyClosed を返す
        let outcome = commit_chat_popup_open(&mut opening, &popups, "vidA", 1, false);
        assert_eq!(outcome, PopupOpenCommitOutcome::AlreadyClosed);
        assert!(!opening.contains("vidA"));
        assert!(opening.contains("vidKeep"));
        assert!(!popups.lock().unwrap().contains_key("vidA"));
        assert_eq!(popups.lock().unwrap().get("other"), Some(&99));

        // 正常完了（popup_alive == true）では登録され、以後の on_cleanup で除去できる
        let ok_outcome = commit_chat_popup_open(&mut opening, &popups, "vidKeep", 2, true);
        assert_eq!(ok_outcome, PopupOpenCommitOutcome::Registered);
        assert!(!opening.contains("vidKeep"));
        assert_eq!(popups.lock().unwrap().get("vidKeep"), Some(&2));
        assert_eq!(popups.lock().unwrap().remove("vidKeep"), Some(2));
    }

    /// CH-11: 全メッセージ同一 `video_id` 時の単一スライス高速経路と複数 `video_id` 混在時のグルーピング。
    #[test]
    fn ch_11_for_each_chat_event_group_fast_path_and_multi_video() {
        // 空入力はコールバックを呼ばない
        let mut empty_calls = 0usize;
        for_each_chat_event_group(Vec::new(), |_, _| empty_calls += 1);
        assert_eq!(empty_calls, 0);

        // 単一 video_id（複数件）は HashMap を経由せず 1 回で全件順序維持配送される
        let single_events = vec![
            make_chat_event("vidA", "1"),
            make_chat_event("vidA", "2"),
            make_chat_event("vidA", "3"),
        ];
        let mut single_groups: Vec<(String, Vec<String>)> = Vec::new();
        for_each_chat_event_group(single_events, |vid, evs| {
            single_groups.push((
                vid.to_string(),
                evs.iter().map(|e| e.item_id.clone()).collect(),
            ));
        });
        assert_eq!(
            single_groups,
            vec![(
                "vidA".to_string(),
                vec!["1".to_string(), "2".to_string(), "3".to_string()]
            )]
        );

        // 複数 video_id 混在時は video_id ごとにグループ化され、各動画内の順序が保持される
        let multi_events = vec![
            make_chat_event("vidA", "a1"),
            make_chat_event("vidB", "b1"),
            make_chat_event("vidA", "a2"),
            make_chat_event("vidB", "b2"),
        ];
        let mut multi_groups: HashMap<String, Vec<String>> = HashMap::new();
        for_each_chat_event_group(multi_events, |vid, evs| {
            let prev = multi_groups.insert(
                vid.to_string(),
                evs.iter().map(|e| e.item_id.clone()).collect(),
            );
            assert!(prev.is_none(), "duplicate group for {vid}");
        });
        assert_eq!(multi_groups.len(), 2);
        assert_eq!(
            multi_groups.get("vidA"),
            Some(&vec!["a1".to_string(), "a2".to_string()])
        );
        assert_eq!(
            multi_groups.get("vidB"),
            Some(&vec!["b1".to_string(), "b2".to_string()])
        );
    }

    /// CH-12: コロンを含む `tw:live:<login>` でもポップアップ登録・イベントグルーピングが正常に機能する。
    #[test]
    fn ch_12_twitch_live_colon_id_popup_commit_and_grouping() {
        let mut opening = HashSet::from(["tw:live:shroud".to_string()]);
        let popups: Mutex<HashMap<String, u32>> = Mutex::new(HashMap::new());
        let outcome = commit_chat_popup_open(&mut opening, &popups, "tw:live:shroud", 42, true);
        assert_eq!(outcome, PopupOpenCommitOutcome::Registered);
        assert_eq!(popups.lock().unwrap().get("tw:live:shroud"), Some(&42));
        assert!(popups.lock().unwrap().remove("tw:live:shroud").is_some());

        let events = vec![
            make_chat_event("tw:live:shroud", "t1"),
            make_chat_event("jNQXAC9IVRw", "y1"),
            make_chat_event("tw:live:shroud", "t2"),
        ];
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for_each_chat_event_group(events, |vid, evs| {
            groups.insert(
                vid.to_string(),
                evs.iter().map(|e| e.item_id.clone()).collect(),
            );
        });
        assert_eq!(
            groups.get("tw:live:shroud"),
            Some(&vec!["t1".to_string(), "t2".to_string()])
        );
        assert_eq!(groups.get("jNQXAC9IVRw"), Some(&vec!["y1".to_string()]));
    }
}
