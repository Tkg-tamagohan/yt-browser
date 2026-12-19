//! スクロールバー・オートスクロール・可視サムネイル保護範囲同期（`ShellView` の実装分割）。
//!
//! 兄弟モジュールへの直接参照を避け、親 `shell/mod.rs` の共通型および `impl ShellView` メソッド経由で連携する。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{Context, Window};

use crate::components::scrollbar::{AutoScrollBind, ScrollTargetKey};
use crate::logic::library::LibraryTab;
use crate::logic::queue::QueuePanelSideTab;

use super::{NavTab, ProtectedThumbScope, ProtectedThumbScopeKey, ShellView};

impl ShellView {
    /// いずれかのスクロールバーがドラッグ中であるか返す（排他不変条件 F-06 用）。
    pub(super) fn any_scrollbar_dragging(&self, cx: &gpui::App) -> bool {
        let fixed = [
            &self.feed.list_scrollbar,
            &self.feed.channels_scrollbar,
            &self.search.list_scrollbar,
            &self.library.history_scrollbar,
            &self.library.favorites_scrollbar,
            &self.library.watch_later_scrollbar,
            &self.library.search_scrollbar,
            &self.library.playlist_items_scrollbar,
            &self.library.playlists_list_scrollbar,
            &self.library.stats_scrollbar,
            &self.settings.sections_scrollbar,
            &self.main_scrollbar,
            &self.queue_items_scrollbar,
            &self.queue_waits_scrollbar,
            &self.queue_bookmarks_scrollbar,
        ];
        if fixed.iter().any(|sb| sb.read(cx).is_dragging()) {
            return true;
        }
        if self.cards.values().any(|card| {
            card.related
                .scrollbar
                .as_ref()
                .is_some_and(|sb| sb.read(cx).is_dragging())
        }) {
            return true;
        }
        self.chat_panels
            .values()
            .any(|panel| panel.scrollbar.read(cx).is_dragging())
    }

    /// 中ボタンオートスクロールを強制解除し、解除が発生した場合に `true` を返す。
    pub(super) fn cancel_autoscroll(&self, cx: &mut gpui::App) -> bool {
        self.autoscroll.update(cx, |a, cx| {
            if a.cancel() {
                cx.notify();
                true
            } else {
                false
            }
        })
    }

    /// 指定スロット向けのオートスクロール・スクロールバー事前フック付きバインディングを生成する。
    pub(super) fn autoscroll_bind(
        &self,
        target_key: ScrollTargetKey,
        cx: &Context<Self>,
    ) -> AutoScrollBind {
        let entity_drag = cx.entity().clone();
        let entity_block = cx.entity().clone();
        let entity_interact = cx.entity().clone();
        AutoScrollBind {
            controller: self.autoscroll.clone(),
            target_key,
            is_any_scrollbar_dragging: Rc::new(move |cx| {
                entity_drag.read(cx).any_scrollbar_dragging(cx)
            }),
            is_blocked: Some(Rc::new(move |cx| entity_block.read(cx).is_modal_blocking())),
            on_before_interact: Some(Rc::new(move |window, cx| {
                entity_interact.update(cx, |this, cx| {
                    this.dismiss_transient_overlays_for_scroll(window, cx);
                });
            })),
            pane: None,
            scrollbar: None,
        }
    }

    /// モーダル（Setup / Update / Settings 確認）が開いているか返す。
    pub(super) fn is_modal_blocking(&self) -> bool {
        self.setup_open || self.is_update_modal_open() || self.is_settings_modal_open()
    }

    /// スクロールバー左押下・中ボタン開始時に外クリック相当のフォーカス解除・IME 消去・非モーダル閉鎖を行う。
    pub(super) fn dismiss_transient_overlays_for_scroll(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_modal_blocking() {
            return;
        }
        self.mouse_down_prev_focus = None;
        window.blur(cx);
        self.clear_all_text_input_marked_text(cx);
        self.close_video_context_menu(cx);
        self.close_feed_dropdown(cx);
        self.close_play_dropdown(cx);
    }

    /// モーダル・ドロップダウン・動画コンテキストメニューのいずれかが開いているか返す。
    pub(super) fn has_blocking_overlay_open(&self) -> bool {
        self.is_modal_blocking()
            || self.context_menu.target().is_some()
            || self.play_dropdown.is_some()
            || self.feed.dropdown.is_some()
    }

    /// 指定スクロール対象スロットが現在のフレームで実際にツリーへマウントされているか返す。
    ///
    /// GPUI の `ScrollHandle` は要素がアンマウントされても最後の `bounds` / `max_offset` を保持し続けるため、
    /// 非表示・空化・タブ切替・レイアウトモード切替でアンマウントされた瞬間に孤立セッションおよび
    /// 残留ドラッグ／ホバー状態を強制解除するために使用する。
    pub(super) fn is_autoscroll_target_mounted(
        &self,
        key: ScrollTargetKey,
        fixed_scroll: bool,
    ) -> bool {
        match key {
            ScrollTargetKey::MainScroll => !fixed_scroll,
            ScrollTargetKey::FeedList => {
                self.active_tab == NavTab::Feed
                    && !self.feed.items.is_empty()
                    && !self.feed.display_rows.is_empty()
            }
            ScrollTargetKey::FeedChannels => {
                self.active_tab == NavTab::Feed && !self.feed.visible_channel_indices().is_empty()
            }
            ScrollTargetKey::SearchList => {
                self.active_tab == NavTab::Search
                    && !self.search.session.pagination.results.is_empty()
            }
            ScrollTargetKey::LibraryHistory => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::History
                    && !self.library.session.history.is_empty()
            }
            ScrollTargetKey::LibraryFavorites => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Favorites
                    && !self.library.session.favorites.is_empty()
            }
            ScrollTargetKey::LibraryWatchLater => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::WatchLater
                    && !self.library.session.watch_later.is_empty()
            }
            ScrollTargetKey::LibrarySearch => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Search
                    && !self.library.session.search_items.is_empty()
            }
            ScrollTargetKey::LibraryPlaylistItems => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Playlists
                    && self.library.session.playlist.selected_id.is_some_and(|id| {
                        self.library
                            .session
                            .video_actions
                            .playlists
                            .iter()
                            .any(|p| p.id == id)
                    })
                    && !self.library.session.playlist.items.is_empty()
            }
            ScrollTargetKey::LibraryPlaylists => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Playlists
                    && !self.library.session.video_actions.playlists.is_empty()
            }
            ScrollTargetKey::LibraryStats => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Stats
                    && self
                        .library
                        .session
                        .stats
                        .as_ref()
                        .is_some_and(|s| s.entry_count > 0)
            }
            ScrollTargetKey::SettingsBody => self.active_tab == NavTab::Settings,
            ScrollTargetKey::RelatedPanel(inst) => {
                self.active_tab == NavTab::Play
                    && u32::try_from(inst)
                        .ok()
                        .and_then(|id| self.cards.get(&id))
                        .is_some_and(|c| {
                            c.related.open && !c.related.loading && !c.related.items.is_empty()
                        })
            }
            ScrollTargetKey::EmbeddedChat(inst) => {
                self.active_tab == NavTab::Play
                    && self
                        .cards
                        .get(&inst)
                        .is_some_and(|c| self.is_chat_panel_open(inst, &c.state.video_id))
            }
            ScrollTargetKey::QueueItems => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab.is_none()
                    && self.selected_queue_has_items()
            }
            ScrollTargetKey::QueueWaits => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Waits)
                    && !self.live_waits.is_empty()
            }
            ScrollTargetKey::QueueBookmarks => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Bookmarks)
                    && !self.bookmarks.is_empty()
            }
            ScrollTargetKey::ChatPopup => false,
        }
    }

    /// 現在フレームでアンマウントされている全スクロールバーのドラッグ／ホバー残留状態を解除する。
    ///
    /// アンマウントされた `vertical_scrollbar_overlay` はウィンドウ `MouseMoveEvent` / `MouseUpEvent`
    /// リスナーを登録できなくなるため、ドラッグ中にタブ切替や一覧空化が起きると `is_dragging()` が
    /// 残留して全ペインの中ボタンオートスクロールやチャット自動追従を阻害するのを防ぐ。
    pub(super) fn reset_unmounted_scrollbars(&self, fixed_scroll: bool, cx: &mut gpui::App) {
        let fixed = [
            (ScrollTargetKey::MainScroll, &self.main_scrollbar),
            (ScrollTargetKey::FeedList, &self.feed.list_scrollbar),
            (ScrollTargetKey::FeedChannels, &self.feed.channels_scrollbar),
            (ScrollTargetKey::SearchList, &self.search.list_scrollbar),
            (
                ScrollTargetKey::LibraryHistory,
                &self.library.history_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryFavorites,
                &self.library.favorites_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryWatchLater,
                &self.library.watch_later_scrollbar,
            ),
            (
                ScrollTargetKey::LibrarySearch,
                &self.library.search_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryPlaylistItems,
                &self.library.playlist_items_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryPlaylists,
                &self.library.playlists_list_scrollbar,
            ),
            (ScrollTargetKey::LibraryStats, &self.library.stats_scrollbar),
            (
                ScrollTargetKey::SettingsBody,
                &self.settings.sections_scrollbar,
            ),
            (ScrollTargetKey::QueueItems, &self.queue_items_scrollbar),
            (ScrollTargetKey::QueueWaits, &self.queue_waits_scrollbar),
            (
                ScrollTargetKey::QueueBookmarks,
                &self.queue_bookmarks_scrollbar,
            ),
        ];
        for (key, sb) in fixed {
            let active = {
                let s = sb.read(cx);
                s.is_dragging() || s.is_hovered()
            };
            if active && !self.is_autoscroll_target_mounted(key, fixed_scroll) {
                sb.update(cx, |s, cx| {
                    s.reset_interaction(cx);
                });
            }
        }
        for (&inst, card) in &self.cards {
            if let Some(sb) = &card.related.scrollbar {
                let active = {
                    let s = sb.read(cx);
                    s.is_dragging() || s.is_hovered()
                };
                if active
                    && !self.is_autoscroll_target_mounted(
                        ScrollTargetKey::RelatedPanel(u64::from(inst)),
                        fixed_scroll,
                    )
                {
                    sb.update(cx, |s, cx| {
                        s.reset_interaction(cx);
                    });
                }
            }
        }
        for (&inst, panel) in &self.chat_panels {
            let active = {
                let s = panel.scrollbar.read(cx);
                s.is_dragging() || s.is_hovered()
            };
            if active
                && !self
                    .is_autoscroll_target_mounted(ScrollTargetKey::EmbeddedChat(inst), fixed_scroll)
            {
                panel.scrollbar.update(cx, |s, cx| {
                    s.reset_interaction(cx);
                });
            }
        }
    }

    /// 保持している全スクロールバーのドラッグ状態を強制解除し、解除が発生した場合に `true` を返す。
    pub(super) fn cancel_all_scrollbar_drags(&self, cx: &mut gpui::App) -> bool {
        let mut changed = false;
        let fixed = [
            &self.feed.list_scrollbar,
            &self.feed.channels_scrollbar,
            &self.search.list_scrollbar,
            &self.library.history_scrollbar,
            &self.library.favorites_scrollbar,
            &self.library.watch_later_scrollbar,
            &self.library.search_scrollbar,
            &self.library.playlist_items_scrollbar,
            &self.library.playlists_list_scrollbar,
            &self.library.stats_scrollbar,
            &self.settings.sections_scrollbar,
            &self.main_scrollbar,
            &self.queue_items_scrollbar,
            &self.queue_waits_scrollbar,
            &self.queue_bookmarks_scrollbar,
        ];
        for sb in fixed {
            changed |= sb.update(cx, |s, cx| s.cancel_drag(cx));
        }
        for card in self.cards.values() {
            if let Some(sb) = &card.related.scrollbar {
                changed |= sb.update(cx, |s, cx| s.cancel_drag(cx));
            }
        }
        for panel in self.chat_panels.values() {
            changed |= panel.scrollbar.update(cx, |s, cx| s.cancel_drag(cx));
        }
        changed
    }

    /// 仮想リスト可視範囲のサムネイル URL 群を `ImageCache` の保護集合へ同期する。
    ///
    /// 前フレームと同一スコープであれば `ImageCache` 内部 `Mutex` を一切取得せず即座に戻る。
    /// 読み取り済み URL の保護集合同期のみを行い、非同期画像取得は起動しない。
    pub(super) fn sync_protected_thumbnail_keys(&mut self, scope: ProtectedThumbScope) {
        if self.protected_thumb_scope.as_ref() == Some(&scope) {
            return;
        }
        let keys: HashSet<String> = scope
            .urls
            .iter()
            .filter(|url| !url.is_empty())
            .cloned()
            .collect();
        self.image_cache.set_protected_keys(keys);
        self.protected_thumb_scope = Some(scope);
        self.protected_thumb_scope_key = None;
    }

    /// 世代＋可視範囲キーで先行ガードし、変化時のみ `build_urls` を評価して保護集合を更新する。
    ///
    /// 定常フレームでは URL 文字列配列の構築自体を完全にスキップし、`ImageCache` ロックも取得しない。
    pub(super) fn sync_protected_thumbnail_keys_scoped(
        &mut self,
        key: ProtectedThumbScopeKey,
        build_urls: impl FnOnce(&Self) -> Vec<String>,
    ) {
        if self.protected_thumb_scope_key.as_ref() == Some(&key) {
            return;
        }
        let urls = build_urls(self);
        let keys: HashSet<String> = urls.into_iter().filter(|url| !url.is_empty()).collect();
        self.image_cache.set_protected_keys(keys);
        self.protected_thumb_scope_key = Some(key);
        self.protected_thumb_scope = None;
    }

    /// サムネイル保護集合を解除する（既に未保護であれば `ImageCache` ロックを行わない）。
    pub(super) fn clear_protected_thumbnail_keys(&mut self) {
        let had_scope = self.protected_thumb_scope.take().is_some();
        let had_key = self.protected_thumb_scope_key.take().is_some();
        if had_scope || had_key {
            self.image_cache.set_protected_keys(HashSet::new());
        }
    }
}
