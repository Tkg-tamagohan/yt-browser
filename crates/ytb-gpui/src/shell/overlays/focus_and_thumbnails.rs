//! グローバルキー監視・`TextInput` フォーカス/IME レジストリ・一覧ショートカット・サムネイル非同期フェッチ配線。

use std::collections::BTreeSet;

use gpui::{App, Context, Entity, FocusHandle, Focusable, KeystrokeEvent, ScrollStrategy, Window};

use crate::components::text_input::TextInput;
use crate::components::video_row::ThumbResolve;
use crate::image_cache::make_thumbnail_decoder;
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{
    normalize_library_search_query, video_ref_from_favorite, video_ref_from_history,
    video_ref_from_library_search, video_ref_from_watch_later, LibraryTab,
};
use crate::logic::overlays::{select_escape_close_target, EscapeCloseTarget, EscapeOverlayState};
use crate::logic::playlist::video_ref_from_playlist_entry;
use crate::logic::queue::QueuePanelSideTab;
use crate::logic::settings::{filter_section_ids_with_category, SettingsSectionId};
use crate::logic::shortcuts::{
    can_dispatch_shortcut, has_any_focused_text_input_handle, has_visible_focused_text_input,
    is_bookmark_label_input_visible, is_library_tab_input_visible,
    is_playlist_rename_input_visible, is_save_playlist_input_visible, move_index,
    resolve_selected_index, resolve_shortcut, LibraryShortcutTab, ShortcutAction, ShortcutGuard,
    ShortcutRowKey, TextInputFocusState,
};
use crate::logic::video_actions::{
    fallback_thumbnail_url, is_allowed_thumbnail_url, video_ref_from_feed, video_ref_from_search,
};
use crate::pages::settings::SettingsTextInputSlot;

use super::super::{NavTab, ShellView, ShortcutPlayTarget, ShortcutScrollTarget, VisibleVideoRow};

/// `ShellView` 直接管理の `TextInput` スロット群と固定長テーブル `DIRECT_SLOTS` を単一リストから同時生成する。
///
/// 列挙バリアント追加時に `DIRECT_SLOTS` 配列への登録漏れが構文上起こらないことを保証し、
/// あわせて [`ShellView::text_input_entity`]・[`ShellView::is_text_input_slot_visible`] の
/// 網羅的 `match` によりフォーカス検査・IME `marked_text` クリアの片側登録漏れをコンパイル時に防ぐ。
macro_rules! define_text_input_slot_ids {
    ($count:literal; $($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub(super) enum TextInputSlotId {
            $($variant,)+
            Settings(SettingsTextInputSlot),
        }

        impl TextInputSlotId {
            pub(super) const DIRECT_SLOTS: [Self; $count] = [$(Self::$variant),+];

            /// 全 29 スロット（直接管理 13 スロット + `/settings` 16 スロット）を単一順序で列挙する。
            pub(super) fn all() -> [Self; $count + SettingsTextInputSlot::ALL.len()] {
                let mut out = [Self::PlayUrl; $count + SettingsTextInputSlot::ALL.len()];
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
    };
}

define_text_input_slot_ids!(
    13;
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
);

/// モーダル起動直前にフォーカスされていた非モーダル要素の不透明トークン。
#[derive(Clone)]
pub(in crate::shell) struct ModalPrevFocus(ModalPrevFocusKind);

#[derive(Clone)]
enum ModalPrevFocusKind {
    TextInput(TextInputSlotId),
    Handle(FocusHandle),
}

impl ShellView {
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

    /// `/settings` 表示中のみ、現在のカテゴリと検索クエリに一致する可視セクション集合を返す。
    fn settings_visible_sections(&self) -> Option<BTreeSet<SettingsSectionId>> {
        if self.active_tab == NavTab::Settings {
            Some(filter_section_ids_with_category(
                self.settings.active_category,
                &self.settings.filter_query,
                self.lang,
            ))
        } else {
            None
        }
    }

    /// 全 29 `TextInput`（直接管理 13 スロット + `/settings` 16 スロット）と可視条件の組を
    /// 1 箇所から列挙する単一レジストリ。
    fn visit_text_inputs(&self, mut f: impl FnMut(TextInputSlotId, &Entity<TextInput>, bool)) {
        let settings_visible_sections = self.settings_visible_sections();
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
    pub(in crate::shell) fn clear_all_text_input_marked_text(&self, cx: &mut Context<Self>) {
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
    pub(in crate::shell) fn blur_any_focused_text_input(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if has_any_focused_text_input_handle(&self.text_input_focus_states(window, cx)) {
            window.blur(cx);
        }
        self.clear_all_text_input_marked_text(cx);
    }

    /// 現在フォーカス中の可視かつ有効な非モーダル要素（`TextInput` または `/play` の `SeekBar`）を検出する。
    fn detect_current_non_modal_focus(&self, window: &Window, cx: &App) -> Option<ModalPrevFocus> {
        let mut found_input: Option<TextInputSlotId> = None;
        self.visit_text_inputs(|slot, input, visible| {
            if found_input.is_none() && visible {
                let text_input = input.read(cx);
                if !text_input.is_disabled() && text_input.focus_handle(cx).is_focused(window) {
                    found_input = Some(slot);
                }
            }
        });
        if let Some(slot) = found_input {
            return Some(ModalPrevFocus(ModalPrevFocusKind::TextInput(slot)));
        }
        if self.active_tab == NavTab::Play {
            for entry in self.cards.values() {
                let fh = entry.seek_bar.read(cx).focus_handle(cx);
                if fh.is_focused(window) {
                    return Some(ModalPrevFocus(ModalPrevFocusKind::Handle(fh)));
                }
            }
        }
        None
    }

    /// ルート要素の左 `MouseDown` による `window.blur(cx)` 直前に、現在フォーカス中の非モーダル要素を一時退避する。
    ///
    /// 同一クリックの `MouseUp`（`.on_click`）でモーダルが起動した際に直前フォーカスを引き継ぐためのスナップショット。
    pub(in crate::shell) fn capture_mouse_down_prev_focus(&mut self, window: &Window, cx: &App) {
        if self.setup_open || self.is_modal_open() {
            self.mouse_down_prev_focus = None;
            return;
        }
        self.mouse_down_prev_focus = self.detect_current_non_modal_focus(window, cx);
    }

    /// 非 `Window` 経路（トーストクリックからの `switch_tab_respecting_unsaved` 等）でモーダルを開く際、
    /// 直前の左 `MouseDown` スナップショットがあれば `modal_prev_focus` へ昇格する。
    pub(in crate::shell) fn promote_mouse_down_prev_focus(&mut self) {
        if self.modal_prev_focus.is_none() {
            self.modal_prev_focus = self.mouse_down_prev_focus.take();
        } else {
            self.mouse_down_prev_focus = None;
        }
    }

    /// モーダル表示直前の非モーダルフォーカスを記録する（多重モーダル時は先着を保持する）。
    ///
    /// 左クリック起点では `MouseDown` 時点でルート `window.blur(cx)` が先行するため、
    /// ライブ走査が `None` の場合は同一クリックの `mouse_down_prev_focus` スナップショットへフォールバックする。
    pub(in crate::shell) fn capture_modal_prev_focus(&mut self, window: &Window, cx: &App) {
        if self.modal_prev_focus.is_some() {
            self.mouse_down_prev_focus = None;
            return;
        }
        if let Some(live) = self.detect_current_non_modal_focus(window, cx) {
            self.modal_prev_focus = Some(live);
            self.mouse_down_prev_focus = None;
        } else if let Some(from_mouse_down) = self.mouse_down_prev_focus.take() {
            self.modal_prev_focus = Some(from_mouse_down);
        }
    }

    /// 全モーダル閉鎖の `window.blur(cx)` に続いて呼び出し、同タブ上でなお有効な直前フォーカスのみ安全復帰する。
    ///
    /// 非表示または無効化された `TextInput` や破棄済み `SeekBar` へは復帰せず `window.blur(cx)` のままメインシェルへ戻す。
    pub(in crate::shell) fn restore_modal_prev_focus_after_blur(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.setup_open || self.is_modal_open() {
            return;
        }
        let Some(ModalPrevFocus(prev)) = self.modal_prev_focus.take() else {
            return;
        };
        match prev {
            ModalPrevFocusKind::TextInput(slot) => {
                let settings_visible_sections = self.settings_visible_sections();
                if self.is_text_input_slot_visible(slot, settings_visible_sections.as_ref()) {
                    let text_input = self.text_input_entity(slot).read(cx);
                    if !text_input.is_disabled() {
                        let fh = text_input.focus_handle(cx);
                        window.focus(&fh, cx);
                    }
                }
            }
            ModalPrevFocusKind::Handle(fh) => {
                if self.active_tab == NavTab::Play
                    && self
                        .cards
                        .values()
                        .any(|entry| entry.seek_bar.read(cx).focus_handle(cx) == fh)
                {
                    window.focus(&fh, cx);
                }
            }
        }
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

    pub(in crate::shell) fn selected_related_row_for_instance(
        &self,
        instance_id: u32,
    ) -> Option<usize> {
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

    pub(in crate::shell) fn selected_feed_video_id(&self) -> Option<&str> {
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

    pub(in crate::shell) fn selected_search_video_id(&self) -> Option<&str> {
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

    pub(in crate::shell) fn selected_library_video_id(
        &self,
        tab: LibraryShortcutTab,
    ) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Library {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Library(sel_tab, vid) if *sel_tab == tab => Some(vid.as_str()),
            _ => None,
        }
    }

    pub(in crate::shell) fn prune_shortcut_selection(&mut self) {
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

    pub(in crate::shell) fn on_global_keystroke(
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
        self.mouse_down_prev_focus = None;
        // モーダル自身の `DismissModal` アクションで消費済みの `Escape` キー押下では
        // グローバル `Escape` フォールバックを実行しない（重なった背面モーダルの連鎖閉鎖を防ぐ）。
        let consumed_by_dismiss_modal = ev
            .action
            .as_ref()
            .is_some_and(|a| a.as_any().is::<crate::components::modal::DismissModal>());
        if matches!(ev.keystroke.key.as_str(), "escape" | "Escape") && !consumed_by_dismiss_modal {
            let escape_state = EscapeOverlayState {
                consumed_by_dismiss_modal,
                has_ime_marked_text: self.has_any_text_input_marked_text(cx),
                modals: self.overlay_modal_state(),
                context_menu_open: self.context_menu.is_open(),
                feed_dropdown_open: self.feed.dropdown.is_some(),
                play_dropdown_open: self.play_dropdown.is_some(),
            };
            if let Some(target) = select_escape_close_target(escape_state) {
                match target {
                    EscapeCloseTarget::UpdateModal => {
                        self.updater_dismiss(window, cx);
                    }
                    EscapeCloseTarget::SettingsOpsConfirmModal => {
                        self.settings_cancel_ops_confirm(window, cx);
                    }
                    EscapeCloseTarget::SettingsUnsavedLeaveModal => {
                        self.settings_cancel_leave(window, cx);
                    }
                    EscapeCloseTarget::VideoContextMenu => {
                        if self
                            .context_menu
                            .input()
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                        {
                            window.blur(cx);
                        }
                        self.close_video_context_menu(cx);
                    }
                    EscapeCloseTarget::FeedDropdown => {
                        self.close_feed_dropdown(cx);
                    }
                    EscapeCloseTarget::PlayDropdown => {
                        self.close_play_dropdown(cx);
                    }
                }
                return;
            }
        }

        // モーダル自身の確定・フォーカス循環アクション（Enter / Space / Tab）で消費済みの
        // 同一キーイベントが、モーダル閉鎖直後に背面の一覧ショートカットへ連鎖発火するのを防ぐ。
        let consumed_by_modal_action = ev.action.as_ref().is_some_and(|a| {
            let any = a.as_any();
            any.is::<crate::components::modal::ActivateModalFocus>()
                || any.is::<crate::components::modal::TrapTab>()
                || any.is::<crate::components::modal::TrapShiftTab>()
        });
        if consumed_by_modal_action {
            return;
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
            context_menu_open: self.context_menu.is_open()
                || self.feed.dropdown.is_some()
                || self.play_dropdown.is_some(),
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

    pub(super) fn ensure_visible_related_thumbnails(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn ensure_thumbnail_fetch(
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
}
