//! タブ切替・フォーカス/ショートカット・サムネイル非同期取得・関連動画パネル・共有 `VideoActions`・共有 `VideoContextMenu`。

use std::collections::BTreeSet;
use std::sync::Arc;

use gpui::{App, Context, Entity, Focusable, KeystrokeEvent, ScrollStrategy, Window};
use ytb_core::model::{FavoriteEntry, LiveWaitAddOutcome, Playlist, VideoRef};
use ytb_core::workflow;

use crate::components::text_input::TextInput;
use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_channel_block, should_close_context_menu_on_library_item_removal,
    ContextMenuSource, ContextMenuTrigger, VideoContextMenuTarget,
};
use crate::components::video_row::ThumbResolve;
use crate::i18n::{t, t_fmt};
use crate::image_cache::make_thumbnail_decoder;
use crate::logic::context_menu::finish_playlist_add_with;
use crate::logic::feed::{
    player_navigate_on_play, DEFAULT_PREFETCH_VISIBLE_COUNT, SETTING_PLAYER_NAVIGATE_ON_PLAY,
};
use crate::logic::library::{
    normalize_library_search_query, video_ref_from_favorite, video_ref_from_history,
    video_ref_from_library_search, video_ref_from_watch_later, LibraryTab,
};
use crate::logic::livewait::wait_add_outcome_key;
use crate::logic::playlist::video_ref_from_playlist_entry;
use crate::logic::queue::{QueuePanelSideTab, MAX_QUEUE_ITEMS};
use crate::logic::settings::{filter_section_ids, SettingsSectionId};
use crate::logic::shortcuts::{
    can_dispatch_shortcut, has_any_focused_text_input_handle, has_visible_focused_text_input,
    is_bookmark_label_input_visible, is_library_tab_input_visible,
    is_playlist_rename_input_visible, is_save_playlist_input_visible, move_index,
    resolve_selected_index, resolve_shortcut, shortcuts_enabled, LibraryShortcutTab,
    ShortcutAction, ShortcutGuard, ShortcutRowKey, TextInputFocusState, SETTING_UI_SHORTCUTS,
};
use crate::logic::video_actions::{
    fallback_thumbnail_url, is_allowed_thumbnail_url, video_ref_from_feed, video_ref_from_search,
};

use crate::pages::settings::SettingsTextInputSlot;

use super::{
    fetch_video_action_snapshot, NavTab, ShellView, ShortcutPlayTarget, ShortcutScrollTarget,
    VisibleVideoRow, NORMAL_TOAST_DURATION,
};

/// `ShellView` 配下の全 29 個の `TextInput` スロットを一意に識別する列挙型。
///
/// 新規 `TextInput` スロット追加時に [`ShellView::text_input_entity`] と
/// [`ShellView::is_text_input_slot_visible`] の双方の網羅的 `match` がコンパイルエラーとなり、
/// フォーカス検査と IME `marked_text` クリアの片側登録漏れを構造的に防ぐ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TextInputSlotId {
    PlayUrl,
    SavePlaylistName,
    BookmarkLabel,
    ContextMenuNewPlaylist,
    FeedSubUrl,
    FeedNewCategory,
    SearchQuery,
    LibraryHistorySearch,
    LibraryCrossSearch,
    LibraryPlaylistNewName,
    LibraryPlaylistImportUrl,
    LibraryPlaylistImportName,
    LibraryPlaylistRename,
    Settings(SettingsTextInputSlot),
}

impl TextInputSlotId {
    const DIRECT_SLOTS: [Self; 13] = [
        Self::PlayUrl,
        Self::SavePlaylistName,
        Self::BookmarkLabel,
        Self::ContextMenuNewPlaylist,
        Self::FeedSubUrl,
        Self::FeedNewCategory,
        Self::SearchQuery,
        Self::LibraryHistorySearch,
        Self::LibraryCrossSearch,
        Self::LibraryPlaylistNewName,
        Self::LibraryPlaylistImportUrl,
        Self::LibraryPlaylistImportName,
        Self::LibraryPlaylistRename,
    ];

    /// 全 29 スロット（直接管理 13 スロット + `/settings` 16 スロット）を単一順序で列挙する。
    pub(super) fn all() -> [Self; 29] {
        let mut out = [Self::PlayUrl; 29];
        let mut idx = 0;
        for slot in Self::DIRECT_SLOTS {
            out[idx] = slot;
            idx += 1;
        }
        for slot in SettingsTextInputSlot::ALL {
            out[idx] = Self::Settings(slot);
            idx += 1;
        }
        out
    }
}

/// `shell/overlays.rs` 以外からの状態書き換えをコンパイル時に遮断するコンテキストメニュー所有者。
///
/// 全フィールドと状態遷移メソッドを `shell/overlays.rs` に非公開として閉じ込め、
/// 他モジュール（`shell/*` および `pages/*`）には読み取り専用参照のみを公開する。
pub(super) struct ManagedVideoContextMenu {
    target: Option<VideoContextMenuTarget>,
    input: Entity<TextInput>,
    submitting: bool,
    /// メニューを開く・閉じるたびに単調増加するセッション世代（進行中送信による別セッション閉鎖防止）。
    session_gen: u64,
}

impl ManagedVideoContextMenu {
    pub(super) fn new(input: Entity<TextInput>) -> Self {
        Self {
            target: None,
            input,
            submitting: false,
            session_gen: 0,
        }
    }

    pub(super) fn target(&self) -> Option<&VideoContextMenuTarget> {
        self.target.as_ref()
    }

    pub(super) fn is_open(&self) -> bool {
        self.target.is_some()
    }

    pub(super) fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    pub(super) fn submitting(&self) -> bool {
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
    // =========================================================================
    // Phase 4-3c 共通動画行・関連動画パネル・コンテキストメニュー・一覧ショートカット
    // =========================================================================

    pub(super) fn switch_tab(&mut self, tab: NavTab, cx: &mut Context<Self>) {
        let changed = self.active_tab != tab;
        self.active_tab = tab;
        if tab != NavTab::Settings {
            // 非 /settings タブへ実際に遷移した際は離脱確認・運用確認モーダルの孤立残留を防ぐ
            self.settings_leave_target = None;
            self.settings_ops_confirm = None;
            self.settings_leave_modal_focus_state.clear();
        }
        if changed {
            self.clear_protected_thumbnail_keys();
            self.close_video_context_menu(cx);
            self.close_feed_dropdown(cx);
            self.shortcut_selected = None;
            if tab == NavTab::Play {
                // `/` 復帰時は開いている関連動画パネルの行アクション状態と未取得サムネイルを同期する
                self.refresh_all_open_related_video_actions(cx);
                self.ensure_visible_related_thumbnails(cx);
            } else if tab == NavTab::Feed {
                self.feed.initialized = true;
                self.feed_refresh_all(cx);
                self.refresh_feed_video_actions(cx);
            } else if tab == NavTab::Search {
                self.search.session.initialized = true;
                self.search.session.prefetch_guard.clear();
                self.refresh_search_video_actions(cx);
            } else if tab == NavTab::Library {
                self.library_refresh_all(cx);
            } else if tab == NavTab::Settings {
                self.settings_on_enter(cx);
            }
        }
    }

    /// `RecvError::Lagged` 復帰時に `ShellView` が購読する全表示設定（`ui.theme`・`ui.density`・
    /// `ui.font_family`・`ui.language`・`ui.confirm_unsaved`・
    /// `sponsor.show_segments`）を各自の世代ガード付きで DB から非同期再読込する。
    pub(super) fn refresh_display_settings_after_lag(&mut self, cx: &mut Context<Self>) {
        self.ui_theme_req = self.ui_theme_req.wrapping_add(1);
        self.ui_density_req = self.ui_density_req.wrapping_add(1);
        self.ui_font_req = self.ui_font_req.wrapping_add(1);
        self.ui_lang_req = self.ui_lang_req.wrapping_add(1);
        self.confirm_unsaved_req = self.confirm_unsaved_req.wrapping_add(1);
        self.sponsor_show_segments_req = self.sponsor_show_segments_req.wrapping_add(1);
        let theme_req = self.ui_theme_req;
        let density_req = self.ui_density_req;
        let font_req = self.ui_font_req;
        let lang_req = self.ui_lang_req;
        let confirm_req = self.confirm_unsaved_req;
        let seg_req = self.sponsor_show_segments_req;

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let theme_raw = db.setting_get(crate::theme::SETTING_UI_THEME).ok();
                    let density_raw = db.setting_get(crate::theme::SETTING_UI_DENSITY).ok();
                    let font_raw = db.setting_get(crate::theme::SETTING_UI_FONT_FAMILY).ok();
                    let lang_raw = db.setting_get(crate::i18n::SETTING_UI_LANGUAGE).ok();
                    let confirm_raw = db
                        .setting_get(crate::logic::settings::SETTING_UI_CONFIRM_UNSAVED)
                        .ok();
                    let seg_raw = db
                        .setting_get(ytb_core::sponsor::SETTING_SHOW_SEGMENTS)
                        .ok();
                    (
                        theme_raw,
                        density_raw,
                        font_raw,
                        lang_raw,
                        confirm_raw,
                        seg_raw,
                    )
                })
                .await;
            let Ok((theme_raw, density_raw, font_raw, lang_raw, confirm_raw, seg_raw)) = res else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.ui_theme_req == theme_req {
                    if let Some(val) = theme_raw {
                        let mode = crate::theme::ThemeMode::from_setting(val.as_deref());
                        if view.theme_mode != mode {
                            view.apply_theme_mode(mode, cx);
                        }
                    }
                }
                if view.ui_density_req == density_req {
                    if let Some(val) = density_raw {
                        let density = crate::theme::Density::from_setting(val.as_deref());
                        if view.density != density {
                            view.apply_density(density, cx);
                        }
                    }
                }
                if view.ui_font_req == font_req {
                    if let Some(val) = font_raw {
                        let font = crate::theme::UiFontFamily::from_setting(val.as_deref());
                        if view.ui_font != font {
                            view.apply_ui_font(font, cx);
                        }
                    }
                }
                if view.ui_lang_req == lang_req {
                    if let Some(val) = lang_raw {
                        let lang = crate::i18n::Language::from_setting(val.as_deref());
                        if view.lang != lang {
                            view.apply_language(lang, cx);
                        }
                    }
                }
                if view.confirm_unsaved_req == confirm_req {
                    if let Some(val) = confirm_raw {
                        view.confirm_unsaved =
                            crate::logic::settings::ui_confirm_unsaved_enabled(val.as_deref());
                    }
                }
                if view.sponsor_show_segments_req == seg_req {
                    if let Some(val) = seg_raw {
                        let show = ytb_core::util::setting_off_disabled(val);
                        if view.sponsor_show_segments != show {
                            view.apply_sponsor_show_segments(show, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 起動時に `player.navigate_on_play` を非同期読込する（既定 `true`、イベント上書き防止付き）。
    pub(super) fn init_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || {
                    db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY)
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, _| {
                if !view.navigate_on_play_event_seen && view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(raw.as_deref());
                }
            });
        })
        .detach();
    }

    /// DB から `player.navigate_on_play` を再読込して反映する（Lagged 再同期用）。
    pub(super) fn refresh_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, _| {
                if view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(val.as_deref());
                }
            });
        })
        .detach();
    }

    /// 起動時に `ui.shortcuts` を非同期読込する。
    /// 読込完了前に `settings://changed` または後続の `refresh_shortcuts` が走った場合は上書きしない。
    pub(super) fn init_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS).ok().flatten())
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, cx| {
                if !view.shortcuts_event_seen && view.shortcuts_req == req {
                    view.shortcuts_enabled = shortcuts_enabled(raw.as_deref());
                    if !view.shortcuts_enabled {
                        view.shortcut_selected = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// DB から `ui.shortcuts` を再読込して反映する（データインポート後・Lagged 再同期用）。
    pub fn refresh_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.shortcuts_req != req {
                    return;
                }
                view.shortcuts_enabled = shortcuts_enabled(val.as_deref());
                if !view.shortcuts_enabled {
                    view.shortcut_selected = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `/settings` 固有モーダル（未保存離脱確認・運用確認）が表示中か返す。
    /// `/settings` 以外のタブへ遷移した後に孤立残留しないよう `active_tab == NavTab::Settings` を必須条件とする。
    pub(super) fn is_settings_modal_open(&self) -> bool {
        let on_settings = self.active_tab == NavTab::Settings;
        crate::logic::settings::is_unsaved_leave_modal_active(
            on_settings,
            self.settings_leave_target.is_some(),
        ) || crate::logic::settings_mgmt::is_ops_confirm_modal_active(
            on_settings,
            self.settings_ops_confirm.is_some(),
        )
    }

    /// 全タブ共通のアプリ更新確認モーダルが表示中か返す（`setup_open` 中は抑止）。
    pub(super) fn is_update_modal_open(&self) -> bool {
        crate::logic::updater::is_update_modal_active(
            self.setup_open,
            self.app_update.is_modal_visible(),
        )
    }

    /// 現在いずれかのモーダルダイアログ（`/settings` 固有または全タブ共通アプリ更新）が表示中か返す。
    pub(super) fn is_modal_open(&self) -> bool {
        self.is_settings_modal_open() || self.is_update_modal_open()
    }

    /// スロット識別子から対応する `Entity<TextInput>` を網羅的 `match` で引く。
    fn text_input_entity(&self, slot: TextInputSlotId) -> &Entity<TextInput> {
        match slot {
            TextInputSlotId::PlayUrl => &self.play_input,
            TextInputSlotId::SavePlaylistName => &self.save_playlist_input,
            TextInputSlotId::BookmarkLabel => &self.bookmark_label_input,
            TextInputSlotId::ContextMenuNewPlaylist => self.context_menu.input(),
            TextInputSlotId::FeedSubUrl => &self.feed.sub_input,
            TextInputSlotId::FeedNewCategory => &self.feed.new_cat_input,
            TextInputSlotId::SearchQuery => &self.search.query_input,
            TextInputSlotId::LibraryHistorySearch => &self.library.history_search_input,
            TextInputSlotId::LibraryCrossSearch => &self.library.cross_search_input,
            TextInputSlotId::LibraryPlaylistNewName => &self.library.playlist_new_name_input,
            TextInputSlotId::LibraryPlaylistImportUrl => &self.library.playlist_import_url_input,
            TextInputSlotId::LibraryPlaylistImportName => &self.library.playlist_import_name_input,
            TextInputSlotId::LibraryPlaylistRename => &self.library.playlist_rename_input,
            TextInputSlotId::Settings(s) => self.settings.text_input(s),
        }
    }

    /// スロット識別子に対応する実マウント可視条件を網羅的 `match` で判定する。
    fn is_text_input_slot_visible(
        &self,
        slot: TextInputSlotId,
        settings_visible_sections: Option<&BTreeSet<SettingsSectionId>>,
    ) -> bool {
        match slot {
            TextInputSlotId::PlayUrl => self.active_tab == NavTab::Play,
            TextInputSlotId::SavePlaylistName => is_save_playlist_input_visible(
                self.queue_store.panel_open,
                self.queue_store.panel_side_tab.is_none(),
                self.save_playlist.open,
                self.selected_queue_has_items(),
            ),
            TextInputSlotId::BookmarkLabel => is_bookmark_label_input_visible(
                self.queue_store.panel_open,
                self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Bookmarks),
                self.bookmark_edit
                    .editing_id
                    .is_some_and(|id| self.bookmarks.iter().any(|b| b.id == id)),
            ),
            TextInputSlotId::ContextMenuNewPlaylist => self.context_menu.is_open(),
            TextInputSlotId::FeedSubUrl | TextInputSlotId::FeedNewCategory => {
                self.active_tab == NavTab::Feed
            }
            TextInputSlotId::SearchQuery => self.active_tab == NavTab::Search,
            TextInputSlotId::LibraryHistorySearch => is_library_tab_input_visible(
                self.active_tab == NavTab::Library,
                self.library.session.active_tab == LibraryTab::History,
            ),
            TextInputSlotId::LibraryCrossSearch => is_library_tab_input_visible(
                self.active_tab == NavTab::Library,
                self.library.session.active_tab == LibraryTab::Search,
            ),
            TextInputSlotId::LibraryPlaylistNewName
            | TextInputSlotId::LibraryPlaylistImportUrl
            | TextInputSlotId::LibraryPlaylistImportName => is_library_tab_input_visible(
                self.active_tab == NavTab::Library,
                self.library.session.active_tab == LibraryTab::Playlists,
            ),
            TextInputSlotId::LibraryPlaylistRename => is_playlist_rename_input_visible(
                self.active_tab == NavTab::Library,
                self.library.session.active_tab == LibraryTab::Playlists,
                self.library
                    .session
                    .playlist
                    .is_renaming_target_existing(&self.library.session.video_actions.playlists),
            ),
            TextInputSlotId::Settings(s) => self.settings.is_text_input_visible(
                s,
                self.active_tab == NavTab::Settings,
                settings_visible_sections,
            ),
        }
    }

    /// 全 29 `TextInput`（直接管理 13 スロット + `/settings` 16 スロット）と可視条件の組を
    /// 1 箇所から列挙する単一レジストリ。
    fn visit_text_inputs(&self, mut f: impl FnMut(TextInputSlotId, &Entity<TextInput>, bool)) {
        let settings_visible_sections = if self.active_tab == NavTab::Settings {
            Some(filter_section_ids(&self.settings.filter_query, self.lang))
        } else {
            None
        };
        for slot in TextInputSlotId::all() {
            let input = self.text_input_entity(slot);
            let visible = self.is_text_input_slot_visible(slot, settings_visible_sections.as_ref());
            f(slot, input, visible);
        }
    }

    /// 全 29 `TextInput` の可視状態と `FocusHandle` 状態を単一レジストリから収集する。
    fn text_input_focus_states(&self, window: &Window, cx: &App) -> Vec<TextInputFocusState> {
        let mut states = Vec::with_capacity(29);
        self.visit_text_inputs(|_, input, visible| {
            states.push(TextInputFocusState {
                visible,
                handle_focused: input.read(cx).focus_handle(cx).is_focused(window),
            });
        });
        states
    }

    /// 現在可視状態の `TextInput` がフォーカス中か（ショートカット抑止専用）。
    fn is_any_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        has_visible_focused_text_input(&self.text_input_focus_states(window, cx))
    }

    /// いずれかの `TextInput` が MS-IME 未確定変換中か単一レジストリから判定する。
    fn has_any_text_input_marked_text(&self, cx: &App) -> bool {
        let mut marked = false;
        self.visit_text_inputs(|_, input, _| {
            if !marked && input.read(cx).has_marked_text() {
                marked = true;
            }
        });
        marked
    }

    /// 全 `TextInput` の孤立し得る MS-IME 未確定変換範囲のみを単一レジストリ経由で解除する（入力文字列は保持）。
    pub(super) fn clear_all_text_input_marked_text(&self, cx: &mut Context<Self>) {
        let mut inputs = Vec::with_capacity(29);
        self.visit_text_inputs(|_, input, _| {
            inputs.push(input.clone());
        });
        for input in inputs {
            if input.read(cx).has_marked_text() {
                input.update(cx, |i, cx| i.clear_marked_text(cx));
            }
        }
    }

    /// 可視・非表示を問わずいずれかの `TextInput` の `FocusHandle` がフォーカス中なら `window.blur()` し、
    /// 孤立した MS-IME 未確定変換範囲も併せて解除する
    /// （共有オーバーレイ開始・トグル前の残存フォーカス掃除用。`SeekBar` 等の非入力フォーカスには触れない）。
    pub(super) fn blur_any_focused_text_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        if has_any_focused_text_input_handle(&self.text_input_focus_states(window, cx)) {
            window.blur();
        }
        self.clear_all_text_input_marked_text(cx);
    }

    fn is_activate_target_focused(&self, _window: &Window, _cx: &App) -> bool {
        // 現行 GPUI のボタン類は FocusHandle を持たず、SeekBar・SetupWizard へ残る
        // フォーカスで Enter（選択行再生）を恒久抑止しないよう false とする。
        // 将来フォーカス可能なボタン／リンクを導入した際はここへ判定を追加する。
        false
    }

    fn visible_video_rows(&self) -> Vec<VisibleVideoRow> {
        let mut out = Vec::new();
        match self.active_tab {
            NavTab::Play => {
                for (&instance_id, entry) in &self.cards {
                    if entry.related.open && !entry.related.loading {
                        for (row_idx, item) in entry.related.items.iter().enumerate() {
                            out.push(VisibleVideoRow {
                                key: ShortcutRowKey::Related(instance_id, item.video_id.clone()),
                                scroll_target: ShortcutScrollTarget::Related {
                                    instance_id,
                                    row_idx,
                                },
                                video: video_ref_from_search(item),
                                play_target: ShortcutPlayTarget::Related(item.video_id.clone()),
                            });
                        }
                    }
                }
            }
            NavTab::Feed => {
                for (display_idx, item) in self.feed.display_order_items() {
                    let vref = video_ref_from_feed(&item);
                    out.push(VisibleVideoRow {
                        key: ShortcutRowKey::Feed(item.video_id.clone()),
                        scroll_target: ShortcutScrollTarget::Feed { display_idx },
                        video: vref,
                        play_target: ShortcutPlayTarget::Feed(Box::new(item)),
                    });
                }
            }
            NavTab::Search => {
                for (row_idx, item) in self.search.session.pagination.results.iter().enumerate() {
                    out.push(VisibleVideoRow {
                        key: ShortcutRowKey::Search(item.video_id.clone()),
                        scroll_target: ShortcutScrollTarget::Search { row_idx },
                        video: video_ref_from_search(item),
                        play_target: ShortcutPlayTarget::Search(item.video_id.clone()),
                    });
                }
            }
            NavTab::Library => match self.library.session.active_tab {
                LibraryTab::History => {
                    for (row_idx, item) in self.library.session.history.iter().enumerate() {
                        out.push(VisibleVideoRow {
                            key: ShortcutRowKey::Library(
                                LibraryShortcutTab::History,
                                item.video_id.clone(),
                            ),
                            scroll_target: ShortcutScrollTarget::Library {
                                tab: LibraryShortcutTab::History,
                                row_idx,
                            },
                            video: video_ref_from_history(item),
                            play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
                        });
                    }
                }
                LibraryTab::Favorites => {
                    for (row_idx, item) in self.library.session.favorites.iter().enumerate() {
                        out.push(VisibleVideoRow {
                            key: ShortcutRowKey::Library(
                                LibraryShortcutTab::Favorites,
                                item.video_id.clone(),
                            ),
                            scroll_target: ShortcutScrollTarget::Library {
                                tab: LibraryShortcutTab::Favorites,
                                row_idx,
                            },
                            video: video_ref_from_favorite(item),
                            play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
                        });
                    }
                }
                LibraryTab::WatchLater => {
                    for (row_idx, item) in self.library.session.watch_later.iter().enumerate() {
                        out.push(VisibleVideoRow {
                            key: ShortcutRowKey::Library(
                                LibraryShortcutTab::WatchLater,
                                item.video_id.clone(),
                            ),
                            scroll_target: ShortcutScrollTarget::Library {
                                tab: LibraryShortcutTab::WatchLater,
                                row_idx,
                            },
                            video: video_ref_from_watch_later(item),
                            play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
                        });
                    }
                }
                LibraryTab::Search => {
                    if !normalize_library_search_query(&self.library.session.search_query)
                        .is_empty()
                    {
                        for (row_idx, item) in self.library.session.search_items.iter().enumerate()
                        {
                            out.push(VisibleVideoRow {
                                key: ShortcutRowKey::Library(
                                    LibraryShortcutTab::Search,
                                    item.video_id.clone(),
                                ),
                                scroll_target: ShortcutScrollTarget::Library {
                                    tab: LibraryShortcutTab::Search,
                                    row_idx,
                                },
                                video: video_ref_from_library_search(item),
                                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
                            });
                        }
                    }
                }
                LibraryTab::Playlists => {
                    for (row_idx, item) in self.library.session.playlist.items.iter().enumerate() {
                        out.push(VisibleVideoRow {
                            key: ShortcutRowKey::Library(
                                LibraryShortcutTab::Playlists,
                                item.video_id.clone(),
                            ),
                            scroll_target: ShortcutScrollTarget::Library {
                                tab: LibraryShortcutTab::Playlists,
                                row_idx,
                            },
                            video: video_ref_from_playlist_entry(item),
                            play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
                        });
                    }
                }
                LibraryTab::Stats => {}
            },
            NavTab::Settings => {}
        }
        out
    }

    pub(super) fn selected_related_row_for_instance(&self, instance_id: u32) -> Option<usize> {
        if !self.shortcuts_enabled {
            return None;
        }
        let Some(ShortcutRowKey::Related(sel_inst, sel_vid)) = self.shortcut_selected.as_ref()
        else {
            return None;
        };
        if *sel_inst != instance_id {
            return None;
        }
        let entry = self.cards.get(&instance_id)?;
        if !entry.related.open || entry.related.loading {
            return None;
        }
        entry
            .related
            .items
            .iter()
            .position(|item| item.video_id == *sel_vid)
    }

    pub(super) fn selected_feed_video_id(&self) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Feed {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Feed(vid) => Some(vid.as_str()),
            ShortcutRowKey::Related(_, _)
            | ShortcutRowKey::Search(_)
            | ShortcutRowKey::Library(_, _) => None,
        }
    }

    pub(super) fn selected_search_video_id(&self) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Search {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Search(vid) => Some(vid.as_str()),
            ShortcutRowKey::Related(_, _)
            | ShortcutRowKey::Feed(_)
            | ShortcutRowKey::Library(_, _) => None,
        }
    }

    pub(super) fn selected_library_video_id(&self, tab: LibraryShortcutTab) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Library {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Library(sel_tab, vid) if *sel_tab == tab => Some(vid.as_str()),
            _ => None,
        }
    }

    pub(super) fn prune_shortcut_selection(&mut self) {
        let Some(selected) = self.shortcut_selected.as_ref() else {
            return;
        };
        let still_visible = match selected {
            ShortcutRowKey::Related(sel_inst, sel_vid) => {
                self.active_tab == NavTab::Play
                    && self.cards.get(sel_inst).is_some_and(|e| {
                        e.related.open
                            && !e.related.loading
                            && e.related.items.iter().any(|it| it.video_id == *sel_vid)
                    })
            }
            ShortcutRowKey::Feed(sel_vid) => {
                self.active_tab == NavTab::Feed
                    && self.feed.items.iter().any(|it| it.video_id == *sel_vid)
            }
            ShortcutRowKey::Search(sel_vid) => {
                self.active_tab == NavTab::Search
                    && self
                        .search
                        .session
                        .pagination
                        .results
                        .iter()
                        .any(|it| it.video_id == *sel_vid)
            }
            ShortcutRowKey::Library(sel_tab, sel_vid) => {
                self.active_tab == NavTab::Library
                    && match sel_tab {
                        LibraryShortcutTab::History => {
                            self.library.session.active_tab == LibraryTab::History
                                && self
                                    .library
                                    .session
                                    .history
                                    .iter()
                                    .any(|it| it.video_id == *sel_vid)
                        }
                        LibraryShortcutTab::Favorites => {
                            self.library.session.active_tab == LibraryTab::Favorites
                                && self
                                    .library
                                    .session
                                    .favorites
                                    .iter()
                                    .any(|it| it.video_id == *sel_vid)
                        }
                        LibraryShortcutTab::Playlists => {
                            self.library.session.active_tab == LibraryTab::Playlists
                                && self
                                    .library
                                    .session
                                    .playlist
                                    .items
                                    .iter()
                                    .any(|it| it.video_id == *sel_vid)
                        }
                        LibraryShortcutTab::WatchLater => {
                            self.library.session.active_tab == LibraryTab::WatchLater
                                && self
                                    .library
                                    .session
                                    .watch_later
                                    .iter()
                                    .any(|it| it.video_id == *sel_vid)
                        }
                        LibraryShortcutTab::Search => {
                            self.library.session.active_tab == LibraryTab::Search
                                && !normalize_library_search_query(
                                    &self.library.session.search_query,
                                )
                                .is_empty()
                                && self
                                    .library
                                    .session
                                    .search_items
                                    .iter()
                                    .any(|it| it.video_id == *sel_vid)
                        }
                    }
            }
        };
        if !still_visible {
            self.shortcut_selected = None;
        }
    }

    pub(super) fn on_global_keystroke(
        &mut self,
        ev: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // サブウィンドウ（/chat ポップアップ窓等）フォーカス中のキー入力では
        // メイン窓の一覧ショートカットおよびオーバーレイ閉鎖を実行しない
        if window.window_handle() != self.main_window_handle {
            return;
        }
        // モーダル自身の `DismissModal` アクションで消費済みの `Escape` キー押下では
        // グローバル `Escape` フォールバックを実行しない（重なった背面モーダルの連鎖閉鎖を防ぐ）。
        let consumed_by_dismiss_modal = ev
            .action
            .as_ref()
            .is_some_and(|a| a.as_any().is::<crate::components::modal::DismissModal>());
        if matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
            && !consumed_by_dismiss_modal
            && !self.setup_open
            && !self.has_any_text_input_marked_text(cx)
        {
            if self.is_modal_open() {
                if self.is_update_modal_open() {
                    self.updater_dismiss(window, cx);
                } else if self.settings_ops_confirm.is_some() {
                    self.settings_cancel_ops_confirm(window, cx);
                } else {
                    self.settings_cancel_leave(window, cx);
                }
                return;
            }
            if self.context_menu.is_open() {
                if self
                    .context_menu
                    .input()
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                {
                    window.blur();
                }
                self.close_video_context_menu(cx);
                return;
            }
            if self.feed.dropdown.is_some() {
                self.close_feed_dropdown(cx);
                return;
            }
        }

        let mods = &ev.keystroke.modifiers;
        let Some(action) = resolve_shortcut(
            &ev.keystroke.key,
            mods.control,
            mods.alt,
            mods.platform,
            mods.shift,
        ) else {
            return;
        };

        let guard = ShortcutGuard {
            modal_open: self.is_modal_open(),
            setup_open: self.setup_open,
            context_menu_open: self.context_menu.is_open() || self.feed.dropdown.is_some(),
            text_input_focused: self.is_any_text_input_focused(window, cx),
            activate_target_focused: self.is_activate_target_focused(window, cx),
        };
        if !can_dispatch_shortcut(self.shortcuts_enabled, action, guard) {
            return;
        }

        match action {
            ShortcutAction::ListNext | ShortcutAction::ListPrev => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                let delta = if action == ShortcutAction::ListNext {
                    1
                } else {
                    -1
                };
                let next = move_index(cur, delta, rows.len());
                self.shortcut_selected = (next >= 0)
                    .then(|| rows.get(next as usize).map(|r| r.key.clone()))
                    .flatten();
                if let Some(sel) = (next >= 0).then(|| rows.get(next as usize)).flatten() {
                    match sel.scroll_target {
                        ShortcutScrollTarget::Related {
                            instance_id,
                            row_idx,
                        } => {
                            if let Some(entry) = self.cards.get(&instance_id) {
                                entry.related.scroll_handle.scroll_to_item(row_idx);
                            }
                        }
                        ShortcutScrollTarget::Feed { display_idx } => {
                            self.feed
                                .list_scroll_handle
                                .scroll_to_item(display_idx, ScrollStrategy::Center);
                            self.ensure_feed_thumbnails_around(
                                display_idx,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                        ShortcutScrollTarget::Search { row_idx } => {
                            self.search
                                .list_scroll_handle
                                .scroll_to_item(row_idx, ScrollStrategy::Center);
                            self.ensure_search_thumbnails_around(
                                row_idx,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                        ShortcutScrollTarget::Library { tab, row_idx } => {
                            let lib_tab = match tab {
                                LibraryShortcutTab::History => {
                                    self.library
                                        .history_scroll_handle
                                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                                    LibraryTab::History
                                }
                                LibraryShortcutTab::Favorites => {
                                    self.library
                                        .favorites_scroll_handle
                                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                                    LibraryTab::Favorites
                                }
                                LibraryShortcutTab::Playlists => {
                                    self.library
                                        .playlist_items_scroll_handle
                                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                                    LibraryTab::Playlists
                                }
                                LibraryShortcutTab::WatchLater => {
                                    self.library
                                        .watch_later_scroll_handle
                                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                                    LibraryTab::WatchLater
                                }
                                LibraryShortcutTab::Search => {
                                    self.library
                                        .search_scroll_handle
                                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                                    LibraryTab::Search
                                }
                            };
                            self.ensure_library_thumbnails_around(
                                lib_tab,
                                row_idx,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            }
            ShortcutAction::ListPlay => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                if cur < 0 {
                    self.shortcut_selected = None;
                    return;
                }
                if let Some(sel) = rows.get(cur as usize) {
                    match sel.play_target.clone() {
                        ShortcutPlayTarget::Feed(feed_item) => {
                            self.feed_play_item(*feed_item, cx);
                        }
                        ShortcutPlayTarget::Related(video_id) => {
                            self.play_related_video(video_id, cx);
                        }
                        ShortcutPlayTarget::Search(video_id) => {
                            self.search_play_item(video_id, cx);
                        }
                        ShortcutPlayTarget::Library(video_id) => {
                            self.library_play_item(video_id, true, cx);
                        }
                    }
                }
            }
            ShortcutAction::ListQueueAdd => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                if cur < 0 {
                    self.shortcut_selected = None;
                    return;
                }
                if let Some(sel) = rows.get(cur as usize) {
                    self.queue_add_video_ref(sel.video.clone(), cx);
                }
            }
            ShortcutAction::QueueToggle => {
                self.toggle_queue_panel(cx);
                cx.notify();
            }
        }
    }

    // ---- サムネイル非同期取得（ImageCache + mqdefault.jpg フォールバック） ----

    fn ensure_visible_related_thumbnails(&mut self, cx: &mut Context<Self>) {
        if self.active_tab != NavTab::Play {
            return;
        }
        let mut pending: Vec<(String, Option<String>)> = Vec::new();
        for entry in self.cards.values() {
            if entry.related.open && !entry.related.loading {
                for item in &entry.related.items {
                    pending.push((item.video_id.clone(), item.thumbnail_url.clone()));
                }
            }
        }
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    pub(super) fn ensure_thumbnail_fetch(
        &mut self,
        video_id: &str,
        thumbnail_url: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let ThumbResolve::NeedsFetch {
            video_id,
            url,
            is_fallback,
        } = self
            .thumbs
            .resolve(&self.image_cache, video_id, thumbnail_url)
        else {
            return;
        };
        if !self.thumbs.mark_in_flight(&url) {
            return;
        }
        let cache = self.image_cache.clone();
        let decoder = make_thumbnail_decoder(cx);
        let rt = self.rt_handle.clone();
        let url_req = url.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    cache
                        .fetch_or_get_validated(url_req, decoder, is_allowed_thumbnail_url)
                        .await
                })
                .await;
            let ok = matches!(res, Ok(Ok(_)));
            let _ = this.update(cx, |view, cx| {
                if ok {
                    view.thumbs.finish_ok(&url);
                } else {
                    view.thumbs.finish_err(&url);
                    if !is_fallback {
                        let fb = fallback_thumbnail_url(&video_id);
                        view.ensure_thumbnail_fetch(&video_id, Some(&fb), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- 関連動画パネル操作 ----

    pub(super) fn toggle_related_panel(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let (opened_gen, video_id) = {
            let Some(entry) = self.cards.get_mut(&instance_id) else {
                return;
            };
            (entry.related.toggle_open(), entry.state.video_id.clone())
        };

        let Some(gen) = opened_gen else {
            self.close_context_menu_if_source_card(instance_id, cx);
            self.prune_shortcut_selection();
            cx.notify();
            return;
        };

        // パネル再展開時は該当カードに残っていた旧選択をリセットする
        if matches!(
            self.shortcut_selected.as_ref(),
            Some(ShortcutRowKey::Related(inst, _)) if *inst == instance_id
        ) {
            self.shortcut_selected = None;
        }

        // パネル開時に行アクション状態（お気に入り・プレイリスト・あとで見る）を同期する
        self.refresh_video_action_snapshots(vec![instance_id], false, false, false, cx);

        let db = self.db.clone();
        let innertube = Arc::clone(&self.innertube);
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::get_related(&video_id, &db, &innertube, &ng).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        let applied = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_ok(gen, items))
                            .unwrap_or(false);
                        if applied {
                            view.ensure_visible_related_thumbnails(cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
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
        cx.notify();
    }

    pub(super) fn refresh_all_open_related_video_actions(&mut self, cx: &mut Context<Self>) {
        let open_ids: Vec<u32> = self
            .cards
            .iter()
            .filter(|(_, e)| e.related.open)
            .map(|(&id, _)| id)
            .collect();
        let need_feed = self.feed.initialized || self.active_tab == NavTab::Feed;
        let need_search = self.search.session.initialized || self.active_tab == NavTab::Search;
        let need_library = self.library.session.initialized || self.active_tab == NavTab::Library;
        self.refresh_video_action_snapshots(open_ids, need_feed, need_search, need_library, cx);
        if need_library
            && !normalize_library_search_query(&self.library.session.search_query).is_empty()
        {
            self.library_refresh_search_now(cx);
        }
    }

    fn refresh_video_action_snapshots(
        &mut self,
        related_ids: Vec<u32>,
        need_feed: bool,
        need_search: bool,
        need_library: bool,
        cx: &mut Context<Self>,
    ) {
        let related_seqs: Vec<(u32, u64)> = related_ids
            .into_iter()
            .filter_map(|id| {
                self.cards
                    .get_mut(&id)
                    .map(|entry| (id, entry.related.video_actions.begin_load()))
            })
            .collect();
        let feed_seq = need_feed.then(|| self.feed.video_actions.begin_load());
        let search_seq = need_search.then(|| self.search.session.video_actions.begin_load());
        let library_seq = need_library.then(|| {
            (
                self.library.session.video_actions.begin_load(),
                self.library.session.playlist.lists_req,
            )
        });
        if related_seqs.is_empty()
            && feed_seq.is_none()
            && search_seq.is_none()
            && library_seq.is_none()
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    let mut changed = false;
                    for (id, seq) in related_seqs {
                        if let Some(entry) = view.cards.get_mut(&id) {
                            if entry.related.video_actions.apply_load(
                                seq,
                                fav_ids.clone(),
                                playlists.clone(),
                                wl_ids.clone(),
                            ) {
                                changed = true;
                            }
                        }
                    }
                    if let Some(seq) = feed_seq {
                        if view.feed.video_actions.apply_load(
                            seq,
                            fav_ids.clone(),
                            playlists.clone(),
                            wl_ids.clone(),
                        ) {
                            changed = true;
                        }
                    }
                    if let Some(seq) = search_seq {
                        if view.search.session.video_actions.apply_load(
                            seq,
                            fav_ids.clone(),
                            playlists.clone(),
                            wl_ids.clone(),
                        ) {
                            changed = true;
                        }
                    }
                    if let Some((seq, lists_req_before)) = library_seq {
                        let can_replace_playlists = view.library.session.playlist.lists_req
                            == lists_req_before
                            && !view.library.session.playlist.list_reorder_busy;
                        let playlists_to_apply = if can_replace_playlists {
                            playlists.clone()
                        } else {
                            view.library.session.video_actions.playlists.clone()
                        };
                        if view.library.session.video_actions.apply_load(
                            seq,
                            fav_ids,
                            playlists_to_apply,
                            wl_ids,
                        ) {
                            if can_replace_playlists {
                                view.library.session.playlist.lists_snapshot_seq = view
                                    .library
                                    .session
                                    .playlist
                                    .lists_snapshot_seq
                                    .wrapping_add(1);
                                view.reconcile_playlists_snapshot(&playlists, cx);
                            }
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn play_related_video(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, true, None, None, &players, &db).await
                })
                .await;
            if let Ok(Err(e)) = res {
                let _ = this.update(cx, |view, cx| {
                    view.push_play_error_toast(&e, "player.error", cx);
                });
            } else if let Err(e) = res {
                let msg = e.to_string();
                let _ = this.update(cx, |view, cx| {
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    pub(super) fn block_related_channel(
        &mut self,
        instance_id: u32,
        channel_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if !self
            .search
            .session
            .block_in_flight
            .insert(channel_id.clone())
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let ch_id_req = channel_id.clone();
        let title_req = title.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res =
                rt.spawn(async move {
                    workflow::filter::block_channel(&ch_id_req, &title_req, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search.session.block_in_flight.remove(&channel_id);
                match res {
                    Ok(Ok(())) => {
                        let _ = instance_id;
                        for entry in view.cards.values_mut() {
                            entry.related.remove_channel(&channel_id);
                        }
                        view.feed.remove_channel_items(&channel_id);
                        view.search.session.remove_blocked_channel(&channel_id);
                        if should_close_context_menu_on_channel_block(
                            view.context_menu.target(),
                            &channel_id,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.added", &[("title", &title)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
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

    // ---- 共有 VideoActions 操作（お気に入り・あとで見る・キュー・ライブ待機） ----

    pub(super) fn toggle_favorite_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_faved: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_faved {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::favorite_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::favorite_add(video, &db, &meta_resolver)
                        .await
                        .map(|()| None)
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(removed_snapshot)) => {
                        let next_faved = !currently_faved;
                        let _ = source;
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card.related.video_actions.on_fav_change(&vid, next_faved))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, next_faved);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_fav_change(&vid, next_faved);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view
                                .library
                                .session
                                .video_actions
                                .on_fav_change(&vid, next_faved);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            if next_faved {
                                view.library_load_favorites(cx);
                            } else {
                                view.library.session.remove_favorite_local(&vid);
                                if view.library.session.active_tab == LibraryTab::Favorites
                                    && should_close_context_menu_on_library_item_removal(
                                        view.context_menu.target(),
                                        &vid,
                                    )
                                {
                                    view.close_video_context_menu(cx);
                                }
                                view.prune_shortcut_selection();
                                // 削除前 WAL スナップショット失効後、並走していた別動画追加も反映するため最新一覧を再同期する
                                view.library_load_favorites(cx);
                            }
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        if currently_faved {
                            if let Some(snapshot) = removed_snapshot {
                                view.push_toast_with_action(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    Some(t(view.lang, "library.undo").into()),
                                    Some(ToastAction::RestoreFavorite(snapshot)),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    cx,
                                );
                            }
                        } else {
                            view.push_toast(
                                t(view.lang, "library.favorite.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn restore_favorite(&mut self, entry: FavoriteEntry, cx: &mut Context<Self>) {
        let vid = entry.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::library::favorite_restore(entry, &db, &meta_resolver).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card.related.video_actions.on_fav_change(&vid, true))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, true);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view.search.session.video_actions.on_fav_change(&vid, true);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view.library.session.video_actions.on_fav_change(&vid, true);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            view.library_load_favorites(cx);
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
                        cx.notify();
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
            });
        })
        .detach();
    }

    pub(super) fn toggle_watch_later_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_watch_later: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.watch_later_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_watch_later {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::watch_later_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::watch_later_add(video, &db, &meta_resolver).await
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.watch_later_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let next_wl = !currently_watch_later;
                        let _ = source;
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card
                                        .related
                                        .video_actions
                                        .on_watch_later_change(&vid, next_wl))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_watch_later_change(&vid, next_wl);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_watch_later_change(&vid, next_wl);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view
                                .library
                                .session
                                .video_actions
                                .on_watch_later_change(&vid, next_wl);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            if next_wl {
                                view.library_load_watch_later(cx);
                            } else {
                                view.library.session.remove_watch_later_local(&vid);
                                if view.library.session.active_tab == LibraryTab::WatchLater
                                    && should_close_context_menu_on_library_item_removal(
                                        view.context_menu.target(),
                                        &vid,
                                    )
                                {
                                    view.close_video_context_menu(cx);
                                }
                                view.prune_shortcut_selection();
                                // 削除前 WAL スナップショット失効後、並走していた別動画追加も反映するため最新一覧を再同期する
                                view.library_load_watch_later(cx);
                            }
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        let msg_key = if currently_watch_later {
                            "library.watchLater.removed"
                        } else {
                            "library.watchLater.added"
                        };
                        view.push_toast(t(view.lang, msg_key).to_string(), ToastKind::Info, cx);
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// 動画行からのキュー末尾追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    pub(super) fn queue_add_video_ref(&mut self, video: VideoRef, cx: &mut Context<Self>) {
        match self.queue_store.queue_add(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(t(self.lang, "queue.added").to_string(), ToastKind::Info, cx);
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// 動画行からの「次に再生」追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    pub(super) fn queue_play_next_video_ref(&mut self, video: VideoRef, cx: &mut Context<Self>) {
        match self.queue_store.queue_play_next(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(
                    t(self.lang, "queue.addedNext").to_string(),
                    ToastKind::Info,
                    cx,
                );
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_live_wait(
        &mut self,
        video: VideoRef,
        currently_waiting: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.live_wait_in_flight.insert(vid.clone()) {
            return;
        }
        let title = video.title.clone();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let live_wait = Arc::clone(&self.live_wait);
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if currently_waiting {
                let vid_req = vid.clone();
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_remove(&vid_req, &db, event_sink.as_ref())
                            .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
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
                    }
                });
            } else {
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_add(
                            video,
                            &db,
                            &ytapi,
                            &innertube,
                            &live_wait,
                            event_sink.as_ref(),
                        )
                        .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
                        Ok(Ok(outcome)) => {
                            let key = wait_add_outcome_key(&outcome);
                            let msg = t_fmt(view.lang, key, &[("title", &title)]);
                            if matches!(outcome, LiveWaitAddOutcome::Live) {
                                view.push_toast_with_action(
                                    msg,
                                    ToastKind::Info,
                                    Some(t(view.lang, "livewait.playNow").into()),
                                    Some(ToastAction::PlayVideo(vid.clone())),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(msg, ToastKind::Info, cx);
                            }
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn play_video_from_toast(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, false, None, None, &players, &db).await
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

    // ---- 共有 VideoContextMenu 操作 ----

    pub(super) fn open_video_context_menu(
        &mut self,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.feed.close_dropdown();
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

    pub(super) fn toggle_video_context_menu_from_button(
        &mut self,
        trigger_key: String,
        video: VideoRef,
        anchor: (f32, f32),
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.feed.close_dropdown();
        let _opened =
            self.context_menu
                .toggle_from_button(trigger_key, video, anchor.0, anchor.1, source);
        self.context_menu
            .input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    pub(super) fn close_video_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.is_open() {
            self.context_menu.close();
            self.context_menu
                .input
                .update(cx, |i, cx| i.set_text("", cx));
            cx.notify();
        }
    }

    pub(super) fn close_feed_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.feed.close_dropdown() {
            cx.notify();
        }
    }

    pub(super) fn close_context_menu_if_source_card(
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

    pub(super) fn playlists_for_context_menu_source(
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
    pub(super) fn on_playlist_item_added_across_views(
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

    pub(super) fn context_menu_select_playlist(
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

    pub(super) fn context_menu_create_and_add(&mut self, cx: &mut Context<Self>) {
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// TIR-02: `TextInputSlotId::all()` に重複がなく、直接 13 スロット + `/settings` 16 スロットの全 29 要素を網羅していることを検証する。
    #[test]
    fn tir_02_text_input_slot_id_all_is_unique_and_exhaustive() {
        let all = TextInputSlotId::all();
        let unique: HashSet<TextInputSlotId> = all.into_iter().collect();
        assert_eq!(unique.len(), all.len());
        assert_eq!(all.len(), 29);

        // `/settings` の全 16 スロットが 1 対 1 で含まれること
        for s in SettingsTextInputSlot::ALL {
            assert!(unique.contains(&TextInputSlotId::Settings(s)));
        }

        // 網羅的 match により新規バリアント追加時の ALL 漏れを検出する
        for slot in all {
            let covered = match slot {
                TextInputSlotId::PlayUrl
                | TextInputSlotId::SavePlaylistName
                | TextInputSlotId::BookmarkLabel
                | TextInputSlotId::ContextMenuNewPlaylist
                | TextInputSlotId::FeedSubUrl
                | TextInputSlotId::FeedNewCategory
                | TextInputSlotId::SearchQuery
                | TextInputSlotId::LibraryHistorySearch
                | TextInputSlotId::LibraryCrossSearch
                | TextInputSlotId::LibraryPlaylistNewName
                | TextInputSlotId::LibraryPlaylistImportUrl
                | TextInputSlotId::LibraryPlaylistImportName
                | TextInputSlotId::LibraryPlaylistRename
                | TextInputSlotId::Settings(_) => true,
            };
            assert!(covered);
        }
    }
}
