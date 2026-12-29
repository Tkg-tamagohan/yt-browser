//! 共有 `VideoContextMenu`・フィードドロップダウン・プレイリスト追加ポップオーバー操作。

use std::rc::Rc;
use std::sync::Arc;

use gpui::{Context, Entity, Window};
use ytb_core::model::{Playlist, VideoRef};
use ytb_core::workflow;

use crate::components::text_input::TextInput;
use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    ContextMenuSource, ContextMenuTrigger, VideoContextMenuTarget,
};
use crate::i18n::t_fmt;
use crate::logic::context_menu::finish_playlist_add_with;

use super::super::{NavTab, ShellView};

/// `/` 再生タブのカード内プルダウン種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::shell) enum PlayDropdownKind {
    Quality,
    Subtitle,
    AudioDevice,
}

/// `/` 再生タブで現在開いているプルダウン状態。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::shell) struct PlayDropdownState {
    pub instance_id: u32,
    pub kind: PlayDropdownKind,
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub highlighted: Option<usize>,
}

/// `shell/overlays/menus_and_dropdowns.rs` 以外からの状態書き換えをコンパイル時に遮断するコンテキストメニュー所有者。
///
/// 全フィールドと状態遷移メソッドを `shell/overlays/menus_and_dropdowns.rs` に非公開として閉じ込め、
/// 他モジュール（`shell/*` および `pages/*`）には読み取り専用参照のみを公開する。
pub(in crate::shell) struct ManagedVideoContextMenu {
    target: Option<VideoContextMenuTarget>,
    input: Entity<TextInput>,
    submitting: bool,
    /// メニューを開く・閉じるたびに単調増加するセッション世代（進行中送信による別セッション閉鎖防止）。
    session_gen: u64,
}

impl ManagedVideoContextMenu {
    pub(in crate::shell) fn new(input: Entity<TextInput>) -> Self {
        Self {
            target: None,
            input,
            submitting: false,
            session_gen: 0,
        }
    }

    pub(in crate::shell) fn target(&self) -> Option<&VideoContextMenuTarget> {
        self.target.as_ref()
    }

    pub(in crate::shell) fn is_open(&self) -> bool {
        self.target.is_some()
    }

    pub(in crate::shell) fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    pub(in crate::shell) fn submitting(&self) -> bool {
        self.submitting
    }

    fn is_triggered_by(&self, trigger_key: &str) -> bool {
        matches!(
            self.target.as_ref().map(|t| &t.trigger),
            Some(ContextMenuTrigger::ActionButton(k)) if k == trigger_key
        )
    }

    fn open_at(
        &mut self,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        trigger: ContextMenuTrigger,
        source: ContextMenuSource,
    ) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.target = Some(VideoContextMenuTarget {
            video,
            anchor_x,
            anchor_y,
            trigger,
            source,
        });
    }

    fn toggle_from_button(
        &mut self,
        trigger_key: String,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
    ) -> bool {
        if self.is_triggered_by(&trigger_key) {
            self.close();
            return false;
        }
        self.open_at(
            video,
            anchor_x,
            anchor_y,
            ContextMenuTrigger::ActionButton(trigger_key),
            source,
        );
        true
    }

    fn close(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.target = None;
    }
}

impl ShellView {
    // ---- 共有 VideoContextMenu 操作 ----

    pub(in crate::shell) fn open_video_context_menu(
        &mut self,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.players.hover_prefetch_cancel_all();
        self.feed.close_dropdown();
        self.play_dropdown = None;
        self.context_menu.open_at(
            video,
            anchor_x,
            anchor_y,
            ContextMenuTrigger::RowRightClick,
            source,
        );
        self.context_menu
            .input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    pub(in crate::shell) fn toggle_video_context_menu_from_button(
        &mut self,
        trigger_key: String,
        video: VideoRef,
        anchor: (f32, f32),
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.players.hover_prefetch_cancel_all();
        self.feed.close_dropdown();
        self.play_dropdown = None;
        let _opened =
            self.context_menu
                .toggle_from_button(trigger_key, video, anchor.0, anchor.1, source);
        self.context_menu
            .input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    pub(in crate::shell) fn close_video_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.is_open() {
            self.context_menu.close();
            self.context_menu
                .input
                .update(cx, |i, cx| i.set_text("", cx));
            cx.notify();
        }
    }

    pub(in crate::shell) fn close_feed_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.feed.close_dropdown() {
            cx.notify();
        }
    }

    pub(in crate::shell) fn toggle_play_dropdown(
        &mut self,
        instance_id: u32,
        kind: PlayDropdownKind,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.close_video_context_menu(cx);
        self.close_feed_dropdown(cx);
        let same = self
            .play_dropdown
            .is_some_and(|d| d.instance_id == instance_id && d.kind == kind);
        if same {
            self.play_dropdown = None;
        } else {
            self.dropdown_scroll_handle = gpui::ScrollHandle::new();
            self.play_dropdown = Some(PlayDropdownState {
                instance_id,
                kind,
                anchor_x,
                anchor_y,
                highlighted: None,
            });
            window.focus(&self.dropdown_focus, cx);
        }
        cx.notify();
    }

    pub(in crate::shell) fn close_play_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.play_dropdown.take().is_some() {
            cx.notify();
        }
    }

    pub(in crate::shell) fn close_play_dropdown_for_instance(
        &mut self,
        instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        if self
            .play_dropdown
            .is_some_and(|d| d.instance_id == instance_id)
        {
            self.play_dropdown = None;
            cx.notify();
        }
    }

    /// プレイヤーカードが削除された際に、当該カードおよび下段カード（`BTreeMap` 昇順で縦位置が上へ詰まる）の
    /// プルダウンを閉じる。
    pub(in crate::shell) fn close_play_dropdown_on_card_removed(
        &mut self,
        removed_instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        if self
            .play_dropdown
            .is_some_and(|d| d.instance_id >= removed_instance_id)
        {
            self.play_dropdown = None;
            cx.notify();
        }
    }

    pub(in crate::shell) fn close_play_dropdown_if_instance_missing(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self
            .play_dropdown
            .is_some_and(|d| !self.cards.contains_key(&d.instance_id))
        {
            self.play_dropdown = None;
            cx.notify();
        }
    }

    /// `/` 再生タブで開いているプルダウンオーバーレイを描画する。
    pub(in crate::shell) fn render_play_dropdown_overlay(
        &self,
        dd: PlayDropdownState,
        viewport_width: f32,
        viewport_height: f32,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let entry = self.cards.get(&dd.instance_id)?;
        let st = &entry.state;
        let lang = self.lang;
        let instance_id = dd.instance_id;
        let entity = cx.entity().clone();

        type PlayDropdownActivateCb = Rc<dyn Fn(&mut Window, &mut gpui::App)>;
        let mut activators: Vec<PlayDropdownActivateCb> = Vec::new();
        let mut push_opt = |label: gpui::SharedString,
                            selected: bool,
                            action: PlayDropdownActivateCb|
         -> crate::components::dropdown::DropdownOption {
            let click_action = Rc::clone(&action);
            activators.push(action);
            crate::components::dropdown::DropdownOption {
                label,
                selected,
                on_select: Box::new(move |_, win, cx| {
                    click_action(win, cx);
                }),
            }
        };

        let (width, options) = match dd.kind {
            PlayDropdownKind::Quality => {
                let mut opts = Vec::with_capacity(crate::logic::format::QUALITY_PRESETS.len() + 1);
                for preset in crate::logic::format::QUALITY_PRESETS {
                    let fmt_str = preset.format.to_string();
                    let active = st.format == preset.format;
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, preset.label_key).into(),
                        active,
                        Rc::new(move |_, cx| {
                            let fmt = fmt_str.clone();
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::Quality { format: fmt },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                let is_custom_active = !st.format.is_empty()
                    && !crate::logic::format::QUALITY_PRESETS
                        .iter()
                        .any(|p| p.format == st.format);
                if let Some(custom_fmt) = self.custom_quality_format.clone() {
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, "settings.quality.custom").into(),
                        is_custom_active,
                        Rc::new(move |_, cx| {
                            let fmt = custom_fmt.clone();
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::Quality { format: fmt },
                                    cx,
                                );
                            });
                        }),
                    ));
                } else {
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, "player.quality.customConfigure").into(),
                        is_custom_active,
                        Rc::new(move |_, cx| {
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.settings.filter_query.clear();
                                this.settings.active_category = None;
                                this.reset_settings_scroll(cx);
                                this.settings
                                    .filter_input
                                    .update(cx, |i, cx| i.set_text("", cx));
                                this.switch_tab_respecting_unsaved(NavTab::Settings, cx);
                                cx.notify();
                            });
                        }),
                    ));
                }
                (210.0, opts)
            }
            PlayDropdownKind::Subtitle => {
                let mut opts = Vec::with_capacity(st.sub_tracks.len() + 2);
                {
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, "player.subtitle.off").into(),
                        st.sid == "no",
                        Rc::new(move |_, cx| {
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::SubTrack { sid: "no".into() },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                {
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, "player.subtitle.auto").into(),
                        st.sid.is_empty() || st.sid == "auto",
                        Rc::new(move |_, cx| {
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::SubTrack { sid: "auto".into() },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                for track in st.sub_tracks.iter() {
                    let sid_str = track.id.to_string();
                    let active = st.sid == sid_str;
                    let label = crate::logic::format::sub_track_label(track);
                    let e = entity.clone();
                    opts.push(push_opt(
                        label.into(),
                        active,
                        Rc::new(move |_, cx| {
                            let sid = sid_str.clone();
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::SubTrack { sid },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                (220.0, opts)
            }
            PlayDropdownKind::AudioDevice => {
                let current_audio = if st.audio_device.is_empty() {
                    "auto"
                } else {
                    st.audio_device.as_str()
                };
                let mut opts = Vec::with_capacity(self.audio_devices.len() + 2);
                let has_auto = self.audio_devices.iter().any(|d| d.name == "auto");
                if !has_auto {
                    let e = entity.clone();
                    opts.push(push_opt(
                        crate::i18n::t(lang, "player.audioDevice.auto").into(),
                        current_audio == "auto",
                        Rc::new(move |_, cx| {
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::AudioDevice {
                                        device: "auto".to_string(),
                                    },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                for dev in &self.audio_devices {
                    let active = current_audio == dev.name;
                    let dev_name = dev.name.clone();
                    let label = if dev.name == "auto" {
                        crate::i18n::t(lang, "player.audioDevice.auto").to_string()
                    } else if !dev.description.trim().is_empty() {
                        dev.description.clone()
                    } else {
                        dev.name.clone()
                    };
                    let e = entity.clone();
                    opts.push(push_opt(
                        label.into(),
                        active,
                        Rc::new(move |_, cx| {
                            let device = dev_name.clone();
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::AudioDevice { device },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                let current_in_list = current_audio == "auto"
                    || self.audio_devices.iter().any(|d| d.name == current_audio);
                if !current_in_list {
                    let current_name = current_audio.to_string();
                    let e = entity.clone();
                    opts.push(push_opt(
                        current_name.clone().into(),
                        true,
                        Rc::new(move |_, cx| {
                            let device = current_name.clone();
                            e.update(cx, |this, cx| {
                                this.close_play_dropdown(cx);
                                this.send_player_action(
                                    instance_id,
                                    ytb_core::model::PlayerAction::AudioDevice { device },
                                    cx,
                                );
                            });
                        }),
                    ));
                }
                (280.0, opts)
            }
        };

        let kind_tag = match dd.kind {
            PlayDropdownKind::Quality => "q",
            PlayDropdownKind::Subtitle => "sub",
            PlayDropdownKind::AudioDevice => "adev",
        };
        let e_move = entity.clone();
        let nav = crate::components::dropdown::DropdownKeyNav {
            focus_handle: &self.dropdown_focus,
            scroll_handle: Some(&self.dropdown_scroll_handle),
            highlighted: dd.highlighted,
            on_move: Rc::new(move |idx, _, cx| {
                e_move.update(cx, |this, cx| {
                    if let Some(d) = this.play_dropdown.as_mut() {
                        d.highlighted = Some(idx);
                        crate::components::dropdown::sync_dropdown_scroll_to_index(
                            &this.dropdown_scroll_handle,
                            idx,
                        );
                        cx.notify();
                    }
                });
            }),
            on_activate: Rc::new(move |idx, win, cx| {
                if let Some(act) = activators.get(idx) {
                    act(win, cx);
                }
            }),
        };
        Some(
            crate::components::dropdown::render_dropdown_overlay_with_nav(
                format!("play-dd-{}-{kind_tag}", dd.instance_id),
                dd.anchor_x,
                dd.anchor_y,
                width,
                viewport_width,
                viewport_height,
                options,
                self.theme,
                Some(nav),
            ),
        )
    }

    pub(in crate::shell) fn close_context_menu_if_source_card(
        &mut self,
        instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        let should_close = matches!(
            self.context_menu.target(),
            Some(target)
                if matches!(
                    target.source,
                    ContextMenuSource::RelatedPanel {
                        instance_id: src_id,
                    } if src_id == instance_id
                )
        );
        if should_close {
            self.close_video_context_menu(cx);
        }
    }

    pub(in crate::shell) fn playlists_for_context_menu_source(
        &self,
        source: ContextMenuSource,
    ) -> Vec<Playlist> {
        match source {
            ContextMenuSource::RelatedPanel { instance_id } => self
                .cards
                .get(&instance_id)
                .map(|e| e.related.video_actions.playlists.clone())
                .unwrap_or_default(),
            ContextMenuSource::Feed => self.feed.video_actions.playlists.clone(),
            ContextMenuSource::Search => self.search.session.video_actions.playlists.clone(),
            ContextMenuSource::Library => self.library.session.video_actions.playlists.clone(),
        }
    }

    /// プレイリスト項目追加成功後に展開中の関連パネル・`/feed`・`/search`・`/library` を横断同期する。
    pub(in crate::shell) fn on_playlist_item_added_across_views(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        let resync_ids: Vec<u32> = self
            .cards
            .iter()
            .filter(|(_, e)| e.related.open && e.related.video_actions.on_playlist_added())
            .map(|(&id, _)| id)
            .collect();
        let need_feed = (self.feed.initialized || self.active_tab == NavTab::Feed)
            && self.feed.video_actions.on_playlist_added();
        let need_search = (self.search.session.initialized || self.active_tab == NavTab::Search)
            && self.search.session.video_actions.on_playlist_added();
        self.refresh_video_action_snapshots(resync_ids, need_feed, need_search, false, cx);
        if self.library.session.initialized || self.active_tab == NavTab::Library {
            self.library_on_playlist_item_added(playlist_id, cx);
        }
    }

    fn on_context_menu_playlist_added(
        &mut self,
        _source: ContextMenuSource,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        self.on_playlist_item_added_across_views(playlist_id, cx);
    }

    pub(in crate::shell) fn context_menu_select_playlist(
        &mut self,
        playlist_id: i64,
        playlist_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.context_menu.submitting() {
            return;
        }
        let Some(target) = self.context_menu.target().cloned() else {
            return;
        };
        let menu_gen = self.context_menu.session_gen;
        self.context_menu.submitting = true;
        cx.notify();

        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        let video = target.video;
        let source = target.source;

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_add(playlist_id, video, &db, &meta_resolver).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.context_menu.submitting = false;
                match res {
                    Ok(Ok(())) => {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.added",
                                &[("name", &playlist_name)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
                        finish_playlist_add_with(
                            &mut (&mut *view, &mut *cx),
                            playlist_id,
                            Some(|(v, cx): &mut (&mut ShellView, &mut Context<ShellView>)| {
                                if v.context_menu.session_gen == menu_gen {
                                    v.close_video_context_menu(cx);
                                }
                            }),
                            Some(
                                |(v, cx): &mut (&mut ShellView, &mut Context<ShellView>), pl_id| {
                                    v.on_context_menu_playlist_added(source, pl_id, cx);
                                },
                            ),
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.addFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.addFailed",
                                &[("message", &msg)],
                            ),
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

    pub(in crate::shell) fn context_menu_create_and_add(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.submitting() {
            return;
        }
        let name = self.context_menu.input().read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some(target) = self.context_menu.target().cloned() else {
            return;
        };
        let menu_gen = self.context_menu.session_gen;
        self.context_menu.submitting = true;
        cx.notify();

        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        let video = target.video;
        let source = target.source;

        cx.spawn(async move |this, cx| {
            // 作成と初回動画追加を単一トランザクションで原子実行し、`.await` 越えの整数 ID 競合を防ぐ（[PRG-001]）
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_create_and_add(&name, video, &db, &meta_resolver)
                        .await
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.context_menu.submitting = false;
                match res {
                    Ok(Ok(pl)) => {
                        let pl_id = pl.id;
                        let pl_name = pl.name.clone();
                        for card in view.cards.values_mut() {
                            if card.related.open {
                                let _ = card.related.video_actions.on_playlist_created(pl.clone());
                            }
                        }
                        if view.feed.initialized || view.active_tab == NavTab::Feed {
                            let _ = view.feed.video_actions.on_playlist_created(pl.clone());
                        }
                        if view.search.session.initialized || view.active_tab == NavTab::Search {
                            let _ = view
                                .search
                                .session
                                .video_actions
                                .on_playlist_created(pl.clone());
                        }
                        if view.library.session.initialized || view.active_tab == NavTab::Library {
                            let _ = view
                                .library
                                .session
                                .video_actions
                                .on_playlist_created(pl.clone());
                            view.library.session.playlist.on_playlist_imported(pl.id);
                        }
                        view.push_toast(
                            t_fmt(view.lang, "library.playlist.added", &[("name", &pl_name)]),
                            ToastKind::Success,
                            cx,
                        );
                        finish_playlist_add_with(
                            &mut (&mut *view, &mut *cx),
                            pl_id,
                            Some(|(v, cx): &mut (&mut ShellView, &mut Context<ShellView>)| {
                                if v.context_menu.session_gen == menu_gen {
                                    v.close_video_context_menu(cx);
                                }
                            }),
                            Some(
                                |(v, cx): &mut (&mut ShellView, &mut Context<ShellView>), id| {
                                    v.on_context_menu_playlist_added(source, id, cx);
                                },
                            ),
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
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
