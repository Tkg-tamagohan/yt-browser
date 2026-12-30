//! グローバルキー監視・`TextInput` フォーカス/IME レジストリ・一覧ショートカット・サムネイル非同期フェッチ配線。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Entity, FocusHandle, Focusable, KeystrokeEvent, ScrollStrategy, Window};
use ytb_core::model::{
    FavoriteEntry, FeedItem, LibrarySearchItem, PlaylistEntry, SearchResult, WatchHistory,
    WatchLaterEntry,
};

use crate::components::related_panel::{
    RELATED_PREFETCH_BUCKET_SIZE, RELATED_THUMB_PREFETCH_WINDOW,
};
use crate::components::text_input::TextInput;
use crate::components::video_row::{resolve_thumbnail_pair, ThumbResolve, ThumbnailTracker};
use crate::image_cache::ThumbFetchError;
use crate::logic::feed::{
    ordered_prefetch_indices, prefetch_window_for_visible, FeedDisplayRow,
    DEFAULT_PREFETCH_VISIBLE_COUNT,
};
use crate::logic::library::{
    normalize_library_search_query, video_ref_from_favorite, video_ref_from_history,
    video_ref_from_library_search, video_ref_from_watch_later, LibraryServiceFilter, LibraryTab,
};
use crate::logic::overlays::{
    can_restore_seek_bar_focus, can_restore_text_input_focus, capture_modal_prev_focus_target,
    promote_modal_prev_focus, select_escape_close_target, should_capture_mouse_down_prev_focus,
    take_modal_prev_focus_if_all_closed, EscapeCloseTarget, EscapeOverlayState,
};
use crate::logic::playlist::video_ref_from_playlist_entry;
use crate::logic::queue::QueuePanelSideTab;
use crate::logic::settings::{filter_section_ids_with_category, SettingsSectionId};
use crate::logic::shortcuts::{
    can_dispatch_shortcut, has_any_focused_text_input_handle, has_visible_focused_text_input,
    is_bookmark_label_input_visible, is_library_tab_input_visible,
    is_playlist_rename_input_visible, is_save_playlist_input_visible, move_index, resolve_shortcut,
    LibraryShortcutTab, ShortcutAction, ShortcutGuard, ShortcutRowKey, TextInputFocusState,
};
use crate::logic::video_actions::{
    is_allowed_thumbnail_url, video_ref_from_feed, video_ref_from_search,
};
use crate::pages::settings::SettingsTextInputSlot;

use super::super::{
    NavTab, PlayerCardEntry, ShellView, ShortcutPlayTarget, ShortcutScrollTarget, VisibleVideoRow,
};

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

            /// 全 30 スロット（直接管理 13 スロット + `/settings` 17 スロット）を単一順序で列挙する。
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
    NavTab(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellTabNavDirection {
    Next,
    Prev,
}

#[derive(Debug, Clone, Copy)]
struct ShellTabNavGuard {
    modal_open: bool,
    setup_open: bool,
    overlay_open: bool,
    has_ime_marked_text: bool,
    consumed_by_modal_action: bool,
}

/// メインウィンドウの `Tab` / `Shift+Tab` で上部ナビ等へフォーカス移動すべきか判定する。
fn resolve_shell_tab_nav(
    guard: ShellTabNavGuard,
    key: &str,
    ctrl: bool,
    alt: bool,
    platform: bool,
    shift: bool,
) -> Option<ShellTabNavDirection> {
    if !matches!(key, "tab" | "Tab")
        || ctrl
        || alt
        || platform
        || guard.consumed_by_modal_action
        || guard.modal_open
        || guard.setup_open
        || guard.overlay_open
        || guard.has_ime_marked_text
    {
        return None;
    }
    if shift {
        Some(ShellTabNavDirection::Prev)
    } else {
        Some(ShellTabNavDirection::Next)
    }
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

    /// 全 30 `TextInput`（直接管理 13 スロット + `/settings` 17 スロット）と可視条件の組を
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

    /// 現在フォーカス中の可視かつ有効な非モーダル要素（`TextInput`・`/play` の `SeekBar`・上部ナビタブ）を検出する。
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
                if let Some(sb) = &entry.seek_bar {
                    let fh = sb.read(cx).focus_handle(cx);
                    if fh.is_focused(window) {
                        return Some(ModalPrevFocus(ModalPrevFocusKind::Handle(fh)));
                    }
                }
            }
        }
        if let Some(idx) = self
            .nav_tab_focus
            .iter()
            .position(|fh| fh.is_focused(window))
        {
            return Some(ModalPrevFocus(ModalPrevFocusKind::NavTab(idx)));
        }
        None
    }

    /// ルート要素の左 `MouseDown` による `window.blur(cx)` 直前に、現在フォーカス中の非モーダル要素を一時退避する。
    ///
    /// 同一クリックの `MouseUp`（`.on_click`）でモーダルが起動した際に直前フォーカスを引き継ぐためのスナップショット。
    pub(in crate::shell) fn capture_mouse_down_prev_focus(&mut self, window: &Window, cx: &App) {
        if !should_capture_mouse_down_prev_focus(self.setup_open, self.is_modal_open()) {
            self.mouse_down_prev_focus = None;
            return;
        }
        self.mouse_down_prev_focus = self.detect_current_non_modal_focus(window, cx);
    }

    /// 非 `Window` 経路（トーストクリックからの `switch_tab_respecting_unsaved` 等）でモーダルを開く際、
    /// 直前の左 `MouseDown` スナップショットがあれば `modal_prev_focus` へ昇格する。
    pub(in crate::shell) fn promote_mouse_down_prev_focus(&mut self) {
        promote_modal_prev_focus(&mut self.modal_prev_focus, &mut self.mouse_down_prev_focus);
    }

    /// モーダル表示直前の非モーダルフォーカスを記録する（多重モーダル時は先着を保持する）。
    ///
    /// 左クリック起点では `MouseDown` 時点でルート `window.blur(cx)` が先行するため、
    /// ライブ走査が `None` の場合は同一クリックの `mouse_down_prev_focus` スナップショットへフォールバックする。
    pub(in crate::shell) fn capture_modal_prev_focus(&mut self, window: &Window, cx: &App) {
        let live = if self.modal_prev_focus.is_none() {
            self.detect_current_non_modal_focus(window, cx)
        } else {
            None
        };
        capture_modal_prev_focus_target(
            &mut self.modal_prev_focus,
            &mut self.mouse_down_prev_focus,
            live,
        );
    }

    /// 全モーダル閉鎖の `window.blur(cx)` に続いて呼び出し、同タブ上でなお有効な直前フォーカスのみ安全復帰する。
    ///
    /// 非表示または無効化された `TextInput` や破棄済み `SeekBar` へは復帰せず `window.blur(cx)` のままメインシェルへ戻す。
    pub(in crate::shell) fn restore_modal_prev_focus_after_blur(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ModalPrevFocus(prev)) = take_modal_prev_focus_if_all_closed(
            self.setup_open,
            self.is_modal_open(),
            &mut self.modal_prev_focus,
        ) else {
            return;
        };
        match prev {
            ModalPrevFocusKind::TextInput(slot) => {
                let settings_visible_sections = self.settings_visible_sections();
                let visible =
                    self.is_text_input_slot_visible(slot, settings_visible_sections.as_ref());
                if visible {
                    let text_input = self.text_input_entity(slot).read(cx);
                    if can_restore_text_input_focus(visible, text_input.is_disabled()) {
                        let fh = text_input.focus_handle(cx);
                        window.focus(&fh, cx);
                    }
                }
            }
            ModalPrevFocusKind::Handle(fh) => {
                let on_play_tab = self.active_tab == NavTab::Play;
                if on_play_tab {
                    let handle_alive = self.cards.values().any(|entry| {
                        entry
                            .seek_bar
                            .as_ref()
                            .is_some_and(|sb| sb.read(cx).focus_handle(cx) == fh)
                    });
                    if can_restore_seek_bar_focus(on_play_tab, handle_alive) {
                        window.focus(&fh, cx);
                    }
                }
            }
            ModalPrevFocusKind::NavTab(idx) => {
                if let Some(fh) = self.nav_tab_focus.get(idx) {
                    window.focus(fh, cx);
                }
            }
        }
    }

    fn is_activate_target_focused(&self, window: &Window, _cx: &App) -> bool {
        // Opt-in フォーカス可能なナビタブへフォーカスがある間は、一覧ショートカットの Enter を抑止する。
        // SeekBar・SetupWizard フォーカス時は一覧ショートカット Enter を引き続き維持する。
        self.nav_tab_focus.iter().any(|fh| fh.is_focused(window))
    }

    fn visible_video_rows(&self) -> VisibleVideoRowsIter<'_> {
        match self.active_tab {
            NavTab::Play => VisibleVideoRowsIter::Related {
                cards: self.cards.iter(),
                current: None,
            },
            NavTab::Feed => VisibleVideoRowsIter::Feed {
                display_rows: self.feed.display_rows.iter().enumerate(),
                items: &self.feed.items,
            },
            NavTab::Search => VisibleVideoRowsIter::Search(
                self.search.session.pagination.results.iter().enumerate(),
            ),
            NavTab::Library => {
                let svc = self.library.session.service_filter;
                match self.library.session.active_tab {
                    LibraryTab::History => VisibleVideoRowsIter::LibraryHistory {
                        service: svc,
                        next_row_idx: 0,
                        iter: self.library.session.history.iter(),
                    },
                    LibraryTab::Favorites => VisibleVideoRowsIter::LibraryFavorite {
                        service: svc,
                        next_row_idx: 0,
                        iter: self.library.session.favorites.iter(),
                    },
                    LibraryTab::WatchLater => VisibleVideoRowsIter::LibraryWatchLater {
                        service: svc,
                        next_row_idx: 0,
                        iter: self.library.session.watch_later.iter(),
                    },
                    LibraryTab::Search => {
                        if !normalize_library_search_query(&self.library.session.search_query)
                            .is_empty()
                        {
                            VisibleVideoRowsIter::LibrarySearch {
                                service: svc,
                                next_row_idx: 0,
                                iter: self.library.session.search_items.iter(),
                            }
                        } else {
                            VisibleVideoRowsIter::Empty
                        }
                    }
                    LibraryTab::Playlists => VisibleVideoRowsIter::LibraryPlaylist {
                        service: svc,
                        next_row_idx: 0,
                        iter: self.library.session.playlist.items.iter(),
                    },
                    LibraryTab::Stats => VisibleVideoRowsIter::Empty,
                }
            }
            NavTab::Settings => VisibleVideoRowsIter::Empty,
        }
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
                let svc = self.library.session.service_filter;
                self.active_tab == NavTab::Library
                    && svc.matches_video_id(sel_vid)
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
        if let Some(direction) = resolve_shell_tab_nav(
            ShellTabNavGuard {
                modal_open: self.is_modal_open(),
                setup_open: self.setup_open,
                overlay_open: self.context_menu.is_open()
                    || self.feed.dropdown.is_some()
                    || self.play_dropdown.is_some(),
                has_ime_marked_text: self.has_any_text_input_marked_text(cx),
                consumed_by_modal_action,
            },
            &ev.keystroke.key,
            mods.control,
            mods.alt,
            mods.platform,
            mods.shift,
        ) {
            match direction {
                ShellTabNavDirection::Next => window.focus_next(cx),
                ShellTabNavDirection::Prev => window.focus_prev(cx),
            }
            return;
        }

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
                let mut len = 0usize;
                let mut cur = -1isize;
                for row in self.visible_video_rows() {
                    if cur < 0
                        && self
                            .shortcut_selected
                            .as_ref()
                            .is_some_and(|sel| row.matches_key(sel))
                    {
                        cur = len as isize;
                    }
                    len += 1;
                }
                let delta = if action == ShortcutAction::ListNext {
                    1
                } else {
                    -1
                };
                let next = move_index(cur, delta, len);
                let target = (next >= 0)
                    .then(|| {
                        self.visible_video_rows()
                            .nth(next as usize)
                            .map(|r| r.to_owned_row())
                    })
                    .flatten();
                self.shortcut_selected = target.as_ref().map(|r| r.key.clone());
                if let Some(sel) = target {
                    match sel.scroll_target {
                        ShortcutScrollTarget::Related {
                            instance_id,
                            row_idx,
                        } => {
                            if let Some(entry) = self.cards.get(&instance_id) {
                                entry
                                    .related
                                    .scroll_handle
                                    .scroll_to_item(row_idx, ScrollStrategy::Center);
                            }
                            self.ensure_related_thumbnails_around(
                                instance_id,
                                row_idx,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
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
                let Some(sel) = self.shortcut_selected.as_ref().and_then(|sel_key| {
                    self.visible_video_rows()
                        .find(|row| row.matches_key(sel_key))
                        .map(|row| row.to_owned_row())
                }) else {
                    self.shortcut_selected = None;
                    return;
                };
                match sel.play_target {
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
            ShortcutAction::ListQueueAdd => {
                let Some(sel) = self.shortcut_selected.as_ref().and_then(|sel_key| {
                    self.visible_video_rows()
                        .find(|row| row.matches_key(sel_key))
                        .map(|row| row.to_owned_row())
                }) else {
                    self.shortcut_selected = None;
                    return;
                };
                self.queue_add_video_ref(sel.video, cx);
            }
            ShortcutAction::QueueToggle => {
                self.toggle_queue_panel(cx);
                cx.notify();
            }
        }
    }

    // ---- サムネイル非同期取得（ImageCache + mqdefault.jpg フォールバック） ----

    /// 指定インスタンスの関連動画パネルについて、実可視範囲 `[anchor, anchor + visible_count)` を
    /// 最優先に先読み窓内のサムネイル取得をイベント駆動で起動する。
    pub(in crate::shell) fn ensure_related_thumbnails_around(
        &mut self,
        instance_id: u32,
        anchor: usize,
        visible_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != NavTab::Play {
            return;
        }
        let Some(entry) = self.cards.get(&instance_id) else {
            return;
        };
        if !entry.related.open || entry.related.loading || entry.related.items.is_empty() {
            return;
        }
        let total = entry.related.items.len();
        let vis_count = visible_count.max(1);
        let anchor = anchor.min(total - 1);
        let visible_range = anchor..anchor.saturating_add(vis_count).min(total);
        let covered =
            prefetch_window_for_visible(total, anchor, vis_count, RELATED_THUMB_PREFETCH_WINDOW);
        let indices =
            ordered_prefetch_indices(total, anchor, vis_count, RELATED_THUMB_PREFETCH_WINDOW);
        let pending: Vec<(String, Option<String>)> = indices
            .into_iter()
            .filter_map(|idx| {
                entry
                    .related
                    .items
                    .get(idx)
                    .map(|it| (it.video_id.clone(), it.thumbnail_url.clone()))
            })
            .collect();
        if let Some(entry_mut) = self.cards.get_mut(&instance_id) {
            entry_mut.related.prefetch_guard.record(
                visible_range,
                RELATED_PREFETCH_BUCKET_SIZE,
                covered,
            );
        }
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    pub(super) fn ensure_visible_related_thumbnails(&mut self, cx: &mut Context<Self>) {
        if self.active_tab != NavTab::Play {
            return;
        }
        let open_ids: Vec<u32> = self
            .cards
            .iter()
            .filter_map(|(&instance_id, entry)| {
                (entry.related.open && !entry.related.loading && !entry.related.items.is_empty())
                    .then_some(instance_id)
            })
            .collect();
        for instance_id in open_ids {
            self.ensure_related_thumbnails_around(
                instance_id,
                0,
                DEFAULT_PREFETCH_VISIBLE_COUNT,
                cx,
            );
        }
    }

    /// サムネイル取得完了に伴う UI 再描画を 16ms 単発タイマーで集約する。
    ///
    /// 未武装のときだけ 1 本の `Task` を起動し、完了時に `thumb_notify_task = None` へ戻して
    /// 1 回だけ `cx.notify()` する（アイドル時タイマー 0 本で M5 == 0.0 を維持）。
    pub(in crate::shell) fn schedule_thumb_notify(&mut self, cx: &mut Context<Self>) {
        if self.thumb_notify_task.is_some() {
            return;
        }
        self.thumb_notify_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.thumb_notify_task = None;
                cx.notify();
            });
        }));
    }

    pub(in crate::shell) fn ensure_thumbnail_fetch(
        &mut self,
        video_id: &str,
        thumbnail_url: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let (_, fallback_url) = resolve_thumbnail_pair(video_id, thumbnail_url);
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
        let decoder = Arc::clone(&self.thumb_decoder);
        let rt = self.rt_handle.clone();
        let url_req = url.clone();
        let thumb_gen = self.thumbs.generation();
        cx.spawn(async move |this, cx| {
            let outcome: Result<(), ThumbFetchError> = match rt
                .spawn(async move {
                    cache
                        .fetch_or_get_validated(url_req, decoder, is_allowed_thumbnail_url)
                        .await
                })
                .await
            {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(err)) => Err(err),
                Err(join_err) if join_err.is_cancelled() => Err(ThumbFetchError::Cancelled),
                Err(join_err) => Err(ThumbFetchError::Failed(format!(
                    "thumbnail fetch task join error: {join_err}"
                ))),
            };
            let _ = this.update(cx, |view, cx| {
                // 手動キャッシュクリア前の旧世代タスク完了は無視し、新世代状態を汚さない
                if view.thumbs.generation() != thumb_gen {
                    return;
                }
                let action = apply_thumb_fetch_outcome(
                    &mut view.thumbs,
                    &url,
                    is_fallback,
                    fallback_url.as_deref(),
                    outcome,
                );
                if let Some(fb) = action.fallback_to_fetch {
                    view.ensure_thumbnail_fetch(&video_id, Some(&fb), cx);
                }
                if action.should_notify {
                    view.schedule_thumb_notify(cx);
                }
            });
        })
        .detach();
    }
}

/// サムネイル取得完了後の後続アクション（単体テスト容易化のため純粋関数化）。
#[derive(Debug, PartialEq, Eq)]
struct ThumbFetchPostAction {
    should_notify: bool,
    fallback_to_fetch: Option<String>,
}

/// サムネイル取得結果を `ThumbnailTracker` へ反映し、再描画通知とフォールバック要否を返す。
///
/// `ThumbFetchError::Cancelled` では `cancel_in_flight` のみ実行し、`failed` 登録・
/// フォールバック起動・`cx.notify()` のいずれも抑止して永久空欄化と不要起床を防ぐ。
fn apply_thumb_fetch_outcome(
    thumbs: &mut ThumbnailTracker,
    url: &str,
    is_fallback: bool,
    fallback_url: Option<&str>,
    outcome: Result<(), ThumbFetchError>,
) -> ThumbFetchPostAction {
    match outcome {
        Ok(()) => {
            thumbs.finish_ok(url);
            ThumbFetchPostAction {
                should_notify: true,
                fallback_to_fetch: None,
            }
        }
        Err(ThumbFetchError::Cancelled) => {
            thumbs.cancel_in_flight(url);
            ThumbFetchPostAction {
                should_notify: false,
                fallback_to_fetch: None,
            }
        }
        Err(ThumbFetchError::Failed(_)) => {
            thumbs.finish_err(url);
            let fallback_to_fetch = if !is_fallback {
                fallback_url.map(str::to_string)
            } else {
                None
            };
            ThumbFetchPostAction {
                should_notify: true,
                fallback_to_fetch,
            }
        }
    }
}

/// 可視動画行の借用参照（ショートカット走査中の全行クローンと `Vec` 確保を回避する）。
#[derive(Clone, Copy)]
enum VisibleVideoRowRef<'a> {
    Related {
        instance_id: u32,
        row_idx: usize,
        item: &'a SearchResult,
    },
    Feed {
        display_idx: usize,
        item: &'a FeedItem,
    },
    Search {
        row_idx: usize,
        item: &'a SearchResult,
    },
    LibraryHistory {
        row_idx: usize,
        item: &'a WatchHistory,
    },
    LibraryFavorite {
        row_idx: usize,
        item: &'a FavoriteEntry,
    },
    LibraryWatchLater {
        row_idx: usize,
        item: &'a WatchLaterEntry,
    },
    LibrarySearch {
        row_idx: usize,
        item: &'a LibrarySearchItem,
    },
    LibraryPlaylist {
        row_idx: usize,
        item: &'a PlaylistEntry,
    },
}

impl VisibleVideoRowRef<'_> {
    /// 現在の選択キーとアロケーションなしで一致判定する。
    fn matches_key(&self, key: &ShortcutRowKey) -> bool {
        match (self, key) {
            (
                Self::Related {
                    instance_id, item, ..
                },
                ShortcutRowKey::Related(k_inst, k_vid),
            ) => *instance_id == *k_inst && item.video_id == *k_vid,
            (Self::Feed { item, .. }, ShortcutRowKey::Feed(k_vid)) => item.video_id == *k_vid,
            (Self::Search { item, .. }, ShortcutRowKey::Search(k_vid)) => item.video_id == *k_vid,
            (
                Self::LibraryHistory { item, .. },
                ShortcutRowKey::Library(LibraryShortcutTab::History, k_vid),
            ) => item.video_id == *k_vid,
            (
                Self::LibraryFavorite { item, .. },
                ShortcutRowKey::Library(LibraryShortcutTab::Favorites, k_vid),
            ) => item.video_id == *k_vid,
            (
                Self::LibraryWatchLater { item, .. },
                ShortcutRowKey::Library(LibraryShortcutTab::WatchLater, k_vid),
            ) => item.video_id == *k_vid,
            (
                Self::LibrarySearch { item, .. },
                ShortcutRowKey::Library(LibraryShortcutTab::Search, k_vid),
            ) => item.video_id == *k_vid,
            (
                Self::LibraryPlaylist { item, .. },
                ShortcutRowKey::Library(LibraryShortcutTab::Playlists, k_vid),
            ) => item.video_id == *k_vid,
            _ => false,
        }
    }

    /// 選択操作確定時の対象 1 件のみ所有型 `VisibleVideoRow` へ実体化する。
    fn to_owned_row(self) -> VisibleVideoRow {
        match self {
            Self::Related {
                instance_id,
                row_idx,
                item,
            } => VisibleVideoRow {
                key: ShortcutRowKey::Related(instance_id, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Related {
                    instance_id,
                    row_idx,
                },
                video: video_ref_from_search(item),
                play_target: ShortcutPlayTarget::Related(item.video_id.clone()),
            },
            Self::Feed { display_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Feed(item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Feed { display_idx },
                video: video_ref_from_feed(item),
                play_target: ShortcutPlayTarget::Feed(Box::new(item.clone())),
            },
            Self::Search { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Search(item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Search { row_idx },
                video: video_ref_from_search(item),
                play_target: ShortcutPlayTarget::Search(item.video_id.clone()),
            },
            Self::LibraryHistory { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Library(LibraryShortcutTab::History, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Library {
                    tab: LibraryShortcutTab::History,
                    row_idx,
                },
                video: video_ref_from_history(item),
                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
            },
            Self::LibraryFavorite { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Library(LibraryShortcutTab::Favorites, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Library {
                    tab: LibraryShortcutTab::Favorites,
                    row_idx,
                },
                video: video_ref_from_favorite(item),
                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
            },
            Self::LibraryWatchLater { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Library(LibraryShortcutTab::WatchLater, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Library {
                    tab: LibraryShortcutTab::WatchLater,
                    row_idx,
                },
                video: video_ref_from_watch_later(item),
                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
            },
            Self::LibrarySearch { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Library(LibraryShortcutTab::Search, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Library {
                    tab: LibraryShortcutTab::Search,
                    row_idx,
                },
                video: video_ref_from_library_search(item),
                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
            },
            Self::LibraryPlaylist { row_idx, item } => VisibleVideoRow {
                key: ShortcutRowKey::Library(LibraryShortcutTab::Playlists, item.video_id.clone()),
                scroll_target: ShortcutScrollTarget::Library {
                    tab: LibraryShortcutTab::Playlists,
                    row_idx,
                },
                video: video_ref_from_playlist_entry(item),
                play_target: ShortcutPlayTarget::Library(item.video_id.clone()),
            },
        }
    }
}

/// アクティブ画面の可視動画行をゼロ確保で順次走査する借用イテレータ。
enum VisibleVideoRowsIter<'a> {
    Related {
        cards: std::collections::btree_map::Iter<'a, u32, PlayerCardEntry>,
        current: Option<(
            u32,
            std::iter::Enumerate<std::slice::Iter<'a, SearchResult>>,
        )>,
    },
    Feed {
        display_rows: std::iter::Enumerate<std::slice::Iter<'a, FeedDisplayRow>>,
        items: &'a [FeedItem],
    },
    Search(std::iter::Enumerate<std::slice::Iter<'a, SearchResult>>),
    LibraryHistory {
        service: LibraryServiceFilter,
        next_row_idx: usize,
        iter: std::slice::Iter<'a, WatchHistory>,
    },
    LibraryFavorite {
        service: LibraryServiceFilter,
        next_row_idx: usize,
        iter: std::slice::Iter<'a, FavoriteEntry>,
    },
    LibraryWatchLater {
        service: LibraryServiceFilter,
        next_row_idx: usize,
        iter: std::slice::Iter<'a, WatchLaterEntry>,
    },
    LibrarySearch {
        service: LibraryServiceFilter,
        next_row_idx: usize,
        iter: std::slice::Iter<'a, LibrarySearchItem>,
    },
    LibraryPlaylist {
        service: LibraryServiceFilter,
        next_row_idx: usize,
        iter: std::slice::Iter<'a, PlaylistEntry>,
    },
    Empty,
}

fn next_filtered_library_row<'a, T>(
    iter: &mut std::slice::Iter<'a, T>,
    next_row_idx: &mut usize,
    service: LibraryServiceFilter,
    video_id: impl Fn(&T) -> &str,
) -> Option<(usize, &'a T)> {
    for item in iter.by_ref() {
        if service.matches_video_id(video_id(item)) {
            let row_idx = *next_row_idx;
            *next_row_idx += 1;
            return Some((row_idx, item));
        }
    }
    None
}

impl<'a> Iterator for VisibleVideoRowsIter<'a> {
    type Item = VisibleVideoRowRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Related { cards, current } => loop {
                if let Some((instance_id, items)) = current.as_mut() {
                    if let Some((row_idx, item)) = items.next() {
                        return Some(VisibleVideoRowRef::Related {
                            instance_id: *instance_id,
                            row_idx,
                            item,
                        });
                    }
                    *current = None;
                }
                let (&instance_id, entry) = cards.next()?;
                if entry.related.open && !entry.related.loading {
                    *current = Some((instance_id, entry.related.items.iter().enumerate()));
                }
            },
            Self::Feed {
                display_rows,
                items,
            } => loop {
                let (display_idx, row) = display_rows.next()?;
                if let FeedDisplayRow::Item { item_index } = row {
                    if let Some(item) = items.get(*item_index) {
                        return Some(VisibleVideoRowRef::Feed { display_idx, item });
                    }
                }
            },
            Self::Search(iter) => iter
                .next()
                .map(|(row_idx, item)| VisibleVideoRowRef::Search { row_idx, item }),
            Self::LibraryHistory {
                service,
                next_row_idx,
                iter,
            } => next_filtered_library_row(iter, next_row_idx, *service, |it| &it.video_id)
                .map(|(row_idx, item)| VisibleVideoRowRef::LibraryHistory { row_idx, item }),
            Self::LibraryFavorite {
                service,
                next_row_idx,
                iter,
            } => next_filtered_library_row(iter, next_row_idx, *service, |it| &it.video_id)
                .map(|(row_idx, item)| VisibleVideoRowRef::LibraryFavorite { row_idx, item }),
            Self::LibraryWatchLater {
                service,
                next_row_idx,
                iter,
            } => next_filtered_library_row(iter, next_row_idx, *service, |it| &it.video_id)
                .map(|(row_idx, item)| VisibleVideoRowRef::LibraryWatchLater { row_idx, item }),
            Self::LibrarySearch {
                service,
                next_row_idx,
                iter,
            } => next_filtered_library_row(iter, next_row_idx, *service, |it| &it.video_id)
                .map(|(row_idx, item)| VisibleVideoRowRef::LibrarySearch { row_idx, item }),
            Self::LibraryPlaylist {
                service,
                next_row_idx,
                iter,
            } => next_filtered_library_row(iter, next_row_idx, *service, |it| &it.video_id)
                .map(|(row_idx, item)| VisibleVideoRowRef::LibraryPlaylist { row_idx, item }),
            Self::Empty => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_feed_item(video_id: &str) -> FeedItem {
        FeedItem {
            video_id: video_id.to_string(),
            channel_id: "UCtest".to_string(),
            channel_title: Some("TestCh".to_string()),
            title: format!("Title {video_id}"),
            thumbnail_url: None,
            published_at: None,
            kind: "video".to_string(),
            is_read: false,
            broadcast_state: None,
            broadcast_start_ms: None,
            description: None,
        }
    }

    #[test]
    fn visible_video_rows_iter_feed_skips_headers_and_matches_keys() {
        let items = vec![make_feed_item("jNQXAC9IVRw"), make_feed_item("dQw4w9WgXcQ")];
        let display_rows = [
            FeedDisplayRow::ChannelHeader {
                channel_id: "UCtest".to_string(),
                title: "TestCh".to_string(),
                count: 2,
            },
            FeedDisplayRow::Item { item_index: 1 },
            FeedDisplayRow::Item { item_index: 99 },
            FeedDisplayRow::Item { item_index: 0 },
            FeedDisplayRow::LoadMore,
        ];

        let iter = VisibleVideoRowsIter::Feed {
            display_rows: display_rows.iter().enumerate(),
            items: &items,
        };
        let collected: Vec<VisibleVideoRow> = iter.map(|r| r.to_owned_row()).collect();
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0].key, ShortcutRowKey::Feed("dQw4w9WgXcQ".into()));
        assert!(matches!(
            collected[0].scroll_target,
            ShortcutScrollTarget::Feed { display_idx: 1 }
        ));
        assert_eq!(collected[1].key, ShortcutRowKey::Feed("jNQXAC9IVRw".into()));
        assert!(matches!(
            collected[1].scroll_target,
            ShortcutScrollTarget::Feed { display_idx: 3 }
        ));

        let key = ShortcutRowKey::Feed("jNQXAC9IVRw".into());
        let mut iter2 = VisibleVideoRowsIter::Feed {
            display_rows: display_rows.iter().enumerate(),
            items: &items,
        };
        let found = iter2.find(|r| r.matches_key(&key)).expect("found");
        assert!(found.matches_key(&key));
        assert!(!found.matches_key(&ShortcutRowKey::Search("jNQXAC9IVRw".into())));
        let owned = found.to_owned_row();
        assert_eq!(owned.video.video_id, "jNQXAC9IVRw");
    }

    #[test]
    fn thumb_fetch_cancelled_clears_in_flight_without_failed_fallback_or_notify() {
        use crate::image_cache::{ImageCache, ImageCacheConfig};

        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let mut thumbs = ThumbnailTracker::new();
        let vid = "jNQXAC9IVRw";
        let primary = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";
        let fallback = "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg";

        assert!(thumbs.mark_in_flight(primary));
        let cancel_action = apply_thumb_fetch_outcome(
            &mut thumbs,
            primary,
            false,
            Some(fallback),
            Err(ThumbFetchError::Cancelled),
        );
        assert_eq!(
            cancel_action,
            ThumbFetchPostAction {
                should_notify: false,
                fallback_to_fetch: None,
            }
        );

        // キャンセル後は永久空欄化せず、同じプライマリ URL が再び NeedsFetch かつ再投入可能であること
        match thumbs.resolve(&cache, vid, Some(fallback)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, primary);
                assert!(!is_fallback);
            }
            other => panic!("expected retryable primary NeedsFetch after cancel, got {other:?}"),
        }
        assert!(thumbs.mark_in_flight(primary));

        // 実失敗時は failed 登録＋フォールバック起動＋通知あり
        let fail_action = apply_thumb_fetch_outcome(
            &mut thumbs,
            primary,
            false,
            Some(fallback),
            Err(ThumbFetchError::Failed("HTTP 404".to_string())),
        );
        assert_eq!(
            fail_action,
            ThumbFetchPostAction {
                should_notify: true,
                fallback_to_fetch: Some(fallback.to_string()),
            }
        );
        match thumbs.resolve(&cache, vid, Some(fallback)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, fallback);
                assert!(is_fallback);
            }
            other => panic!("expected fallback NeedsFetch after Failed, got {other:?}"),
        }
    }

    #[test]
    fn shell_tab_nav_respects_modal_overlay_ime_and_modifiers() {
        let open_guard = ShellTabNavGuard {
            modal_open: false,
            setup_open: false,
            overlay_open: false,
            has_ime_marked_text: false,
            consumed_by_modal_action: false,
        };
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "tab", false, false, false, false),
            Some(ShellTabNavDirection::Next)
        );
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "Tab", false, false, false, true),
            Some(ShellTabNavDirection::Prev)
        );
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "tab", true, false, false, false),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "tab", false, true, false, false),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "tab", false, false, true, false),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(open_guard, "enter", false, false, false, false),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(
                ShellTabNavGuard {
                    modal_open: true,
                    ..open_guard
                },
                "tab",
                false,
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(
                ShellTabNavGuard {
                    setup_open: true,
                    ..open_guard
                },
                "tab",
                false,
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(
                ShellTabNavGuard {
                    overlay_open: true,
                    ..open_guard
                },
                "tab",
                false,
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(
                ShellTabNavGuard {
                    has_ime_marked_text: true,
                    ..open_guard
                },
                "tab",
                false,
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            resolve_shell_tab_nav(
                ShellTabNavGuard {
                    consumed_by_modal_action: true,
                    ..open_guard
                },
                "tab",
                false,
                false,
                false,
                false
            ),
            None
        );
    }

    #[test]
    fn modal_prev_focus_preserves_and_restores_nav_tab() {
        let mut modal_prev: Option<ModalPrevFocus> = None;
        let mut mouse_down_prev: Option<ModalPrevFocus> = None;

        // Tab+Enter で未保存確認モーダルを開いた際のナビタブ退避（先着保持）
        capture_modal_prev_focus_target(
            &mut modal_prev,
            &mut mouse_down_prev,
            Some(ModalPrevFocus(ModalPrevFocusKind::NavTab(3))),
        );
        capture_modal_prev_focus_target(
            &mut modal_prev,
            &mut mouse_down_prev,
            Some(ModalPrevFocus(ModalPrevFocusKind::NavTab(1))),
        );

        // モーダル表示中は取り出さず保持し続ける
        assert!(take_modal_prev_focus_if_all_closed(false, true, &mut modal_prev).is_none());
        assert!(take_modal_prev_focus_if_all_closed(true, false, &mut modal_prev).is_none());

        // 全モーダル閉鎖後に元のナビタブインデックスが復元対象として取り出されスロットは空になる
        let restored = take_modal_prev_focus_if_all_closed(false, false, &mut modal_prev);
        assert!(matches!(
            restored,
            Some(ModalPrevFocus(ModalPrevFocusKind::NavTab(3)))
        ));
        assert!(modal_prev.is_none());
    }

    #[test]
    fn visible_video_rows_iter_library_filters_service_and_compacts_row_idx() {
        let mk_hist = |vid: &str| WatchHistory {
            video_id: vid.to_string(),
            title: format!("Title {vid}"),
            channel_id: None,
            channel_title: None,
            position_sec: 0,
            duration_sec: None,
            completed: false,
            last_watched_at: String::new(),
        };
        let history = [
            mk_hist("dQw4w9WgXcQ"),
            mk_hist("tw:vod:101"),
            mk_hist("jNQXAC9IVRw"),
            mk_hist("tw:live:shroud"),
        ];
        let rows: Vec<VisibleVideoRow> = VisibleVideoRowsIter::LibraryHistory {
            service: LibraryServiceFilter::Twitch,
            next_row_idx: 0,
            iter: history.iter(),
        }
        .map(|r| r.to_owned_row())
        .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].key,
            ShortcutRowKey::Library(LibraryShortcutTab::History, "tw:vod:101".into())
        );
        assert!(matches!(
            rows[0].scroll_target,
            ShortcutScrollTarget::Library {
                tab: LibraryShortcutTab::History,
                row_idx: 0
            }
        ));
        assert_eq!(
            rows[1].key,
            ShortcutRowKey::Library(LibraryShortcutTab::History, "tw:live:shroud".into())
        );
        assert!(matches!(
            rows[1].scroll_target,
            ShortcutScrollTarget::Library {
                tab: LibraryShortcutTab::History,
                row_idx: 1
            }
        ));
    }
}
