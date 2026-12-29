//! ライブラリ画面 `/library` の独立ページモジュール（状態機械・描画関数・単体テスト）。
//!
//! 3 層一方向依存を維持するため `shell` へ逆参照せず、非同期操作はコールバック経由で注入される。
//! 6 タブ（履歴・お気に入り・プレイリスト・あとで見る・横断検索・視聴統計）の本実装を提供する。

mod playlists;
mod rows;
mod state;
mod stats;
#[cfg(test)]
mod tests;

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, App, SharedString, Window};
use ytb_core::model::{PlaylistEntry, VideoRef};

use crate::components::scrollbar::AutoScrollBind;
use crate::components::video_actions::compact_action_chip;
use crate::components::video_row::ActionsPlacement;
use crate::i18n::{t, Language};
use crate::logic::library::{normalize_library_search_query, LibraryServiceFilter, LibraryTab};
use crate::theme::{Density, Theme};

pub use playlists::{render_library_playlist_item_row, render_library_playlist_load_more_row};
pub use rows::{
    render_library_favorite_row, render_library_history_load_more_row, render_library_history_row,
    render_library_search_row, render_library_watch_later_row, LibraryRowRenderCtx,
};
#[cfg(test)]
pub use state::LibrarySessionState;
pub use state::{LibraryPageState, PostMutationSyncAction};

/// ライブラリ一覧のサムネイル先読みウィンドウ半径（可視先頭前後 24 件ずつ）。
pub const LIBRARY_THUMB_PREFETCH_WINDOW: usize = 24;
/// スクロール先読みの再起動単位（8 行ごとにバケット更新）。
pub const LIBRARY_PREFETCH_BUCKET_SIZE: usize = 8;

/// 右側キューパネル展開時の固定幅（`shell/queue.rs` のパネル幅 340px と一致）。
pub const LIBRARY_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;
/// 動画行のアクション群をサムネイル下へ全幅折り返しする実効幅しきい値（px）。
pub const LIBRARY_NARROW_BREAKPOINT_PX: f32 = 520.0;
/// `/library` 通常一覧でアクション群が 1 段に収まる実効幅しきい値（px）。
pub const LIBRARY_WIDE_BREAKPOINT_PX: f32 = 600.0;
/// `/library` プレイリスト項目ペインでアクション群が 1 段に収まる実効幅しきい値（px）。
pub const LIBRARY_PLAYLIST_WIDE_BREAKPOINT_PX: f32 = 640.0;
/// 動画行のアクション群がサムネイル下全幅で 3 段折り返しとなる実効幅しきい値（px）。
pub const LIBRARY_ULTRA_NARROW_BREAKPOINT_PX: f32 = 360.0;
/// 視聴統計の 2 カラム表示を縦積みへ切り替える実効幅しきい値（px、`LibraryStats.svelte` の 700px 準拠）。
pub const LIBRARY_STATS_NARROW_BREAKPOINT_PX: f32 = 700.0;
/// プレイリストタブの左右 2 ペインを縦積みへ切り替える実効幅しきい値（px、`LibraryPlaylists.svelte` の 700px 準拠）。
pub const LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX: f32 = 700.0;
/// プレイリストタブ左ペインの固定幅（px、`LibraryPlaylists.svelte` の 260px 準拠）。
pub const LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX: f32 = 260.0;
/// プレイリストタブ左右ペイン間のギャップ（px）。
pub const LIBRARY_PLAYLISTS_PANE_GAP_PX: f32 = 16.0;

/// `/library` 動画行の幅帯（仮想リスト固定行高と `ActionsPlacement` の唯一の決定元）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryRowWidthBand {
    /// 広幅: アクション群が右ペイン内で 1 段に収まる（`ActionsPlacement::Below`）。
    Wide,
    /// 中幅: アクション群が右ペイン内で最大 2 段に折り返す（`ActionsPlacement::Below`）。
    Medium,
    /// 狭幅: アクション群をサムネイル下全幅へ逃がし最大 2 段に収める（`ActionsPlacement::FullWidthBelow`）。
    Narrow,
    /// 極狭幅: サムネイル下全幅でアクション群が最大 3 段に折り返す（`ActionsPlacement::FullWidthBelow`）。
    UltraNarrow,
}

impl LibraryRowWidthBand {
    /// この幅帯に対応する `video_row` のアクション配置を返す。
    pub const fn actions_placement(self) -> ActionsPlacement {
        match self {
            Self::Wide | Self::Medium => ActionsPlacement::Below,
            Self::Narrow | Self::UltraNarrow => ActionsPlacement::FullWidthBelow,
        }
    }
}

/// キューパネル開閉を考慮した `/library` の実効コンテンツ幅を返す。
pub fn library_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - LIBRARY_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 狭い実効幅のため、アクション群をサムネイル下の全幅へ折り返すレイアウトを使うべきか。
#[cfg(test)]
pub fn library_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_NARROW_BREAKPOINT_PX
}

/// 視聴統計タブを 1 カラム縦積みにすべきか（実効幅 700px 未満）。
pub fn library_stats_is_narrow(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_STATS_NARROW_BREAKPOINT_PX
}

/// プレイリストタブの左右 2 ペインを縦積み（1 カラム）に切り替えるべきか（実効幅 700px 未満）。
pub fn library_playlists_is_stacked(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX
}

/// プレイリストタブ右ペイン（項目一覧）の実効幅を返す。
pub fn library_playlist_items_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    let eff = library_effective_width(viewport_width, queue_open);
    if eff < LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX {
        eff
    } else {
        (eff - LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX - LIBRARY_PLAYLISTS_PANE_GAP_PX).max(0.0)
    }
}

/// プレイリスト項目行でアクション群をサムネイル下全幅へ折り返すべきか。
#[cfg(test)]
pub fn library_playlist_items_is_narrow(viewport_width: f32, queue_open: bool) -> bool {
    library_playlist_items_effective_width(viewport_width, queue_open)
        < LIBRARY_NARROW_BREAKPOINT_PX
}

/// `/library` 通常一覧（履歴・お気に入り・あとで見る・横断検索）の実効幅から 4 帯域を判定する。
pub fn library_row_width_band(eff_width: f32) -> LibraryRowWidthBand {
    if eff_width >= LIBRARY_WIDE_BREAKPOINT_PX {
        LibraryRowWidthBand::Wide
    } else if eff_width >= LIBRARY_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Medium
    } else if eff_width >= LIBRARY_ULTRA_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Narrow
    } else {
        LibraryRowWidthBand::UltraNarrow
    }
}

/// `/library` プレイリスト項目ペインの実効幅から 4 帯域を判定する。
pub fn library_playlist_row_width_band(pane_width: f32) -> LibraryRowWidthBand {
    if pane_width >= LIBRARY_PLAYLIST_WIDE_BREAKPOINT_PX {
        LibraryRowWidthBand::Wide
    } else if pane_width >= LIBRARY_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Medium
    } else if pane_width >= LIBRARY_ULTRA_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Narrow
    } else {
        LibraryRowWidthBand::UltraNarrow
    }
}

/// 仮想リスト 1 行の固定高さ（`uniform_list` 用、`/library` 通常一覧）。
/// `ThumbSize::Md` 16:9 サムネイル・2 行クランプ済みタイトル・1 行補足行（`line_height = 16px`、
/// 横断検索バッジは枠線込み 18px）・幅帯に応じた折り返しアクションチップ群・下罫線（1px）を
/// 見切れゼロで収める高さを確保する。
pub fn library_virtual_row_height(eff_width: f32, density: Density) -> f32 {
    match (density, library_row_width_band(eff_width)) {
        (Density::Comfortable, LibraryRowWidthBand::Wide) => 114.0,
        (Density::Compact, LibraryRowWidthBand::Wide) => 98.0,
        (Density::Comfortable, LibraryRowWidthBand::Medium) => 140.0,
        (Density::Compact, LibraryRowWidthBand::Medium) => 124.0,
        (Density::Comfortable, LibraryRowWidthBand::Narrow) => 146.0,
        (Density::Compact, LibraryRowWidthBand::Narrow) => 130.0,
        (Density::Comfortable, LibraryRowWidthBand::UltraNarrow) => 172.0,
        (Density::Compact, LibraryRowWidthBand::UltraNarrow) => 156.0,
    }
}

/// プレイリスト項目仮想リスト 1 行の固定高さ（`leading` 順位＋最大 7 アクションチップ見切れゼロ）。
pub fn library_playlist_row_height(pane_width: f32, density: Density) -> f32 {
    match (density, library_playlist_row_width_band(pane_width)) {
        (Density::Comfortable, LibraryRowWidthBand::Wide) => 112.0,
        (Density::Compact, LibraryRowWidthBand::Wide) => 96.0,
        (Density::Comfortable, LibraryRowWidthBand::Medium) => 138.0,
        (Density::Compact, LibraryRowWidthBand::Medium) => 122.0,
        (Density::Comfortable, LibraryRowWidthBand::Narrow) => 146.0,
        (Density::Compact, LibraryRowWidthBand::Narrow) => 128.0,
        (Density::Comfortable, LibraryRowWidthBand::UltraNarrow) => 172.0,
        (Density::Compact, LibraryRowWidthBand::UltraNarrow) => 154.0,
    }
}

/// ライブラリ画面のイベントコールバック型エイリアス群。
pub type LibraryClickCb = Rc<dyn Fn(&mut Window, &mut App)>;
pub type LibraryTabCb = Rc<dyn Fn(LibraryTab, &mut Window, &mut App)>;
pub type LibraryServiceCb = Rc<dyn Fn(LibraryServiceFilter, &mut Window, &mut App)>;
pub type LibraryPlayCb = Rc<dyn Fn(String, bool, &mut Window, &mut App)>;
pub type LibraryVideoIdCb = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type LibraryPlaylistIdCb = Rc<dyn Fn(i64, &mut Window, &mut App)>;
pub type LibraryIndexCb = Rc<dyn Fn(usize, &mut Window, &mut App)>;
pub type LibraryMoveCb = Rc<dyn Fn(usize, isize, &mut Window, &mut App)>;
pub type LibraryPlaylistEntryCb = Rc<dyn Fn(PlaylistEntry, &mut Window, &mut App)>;
pub type LibraryVideoActionToggleCb = Rc<dyn Fn(VideoRef, bool, &mut Window, &mut App)>;
pub type LibraryVideoActionCb = Rc<dyn Fn(VideoRef, &mut Window, &mut App)>;
pub type LibraryMenuToggleCb = Rc<dyn Fn(String, VideoRef, f32, f32, &mut Window, &mut App)>;
pub type LibraryContextMenuCb = Rc<dyn Fn(VideoRef, f32, f32, &mut Window, &mut App)>;

/// プレイリスト項目行ごとのコールバック束。
#[derive(Clone)]
pub struct LibraryPlaylistRowCallbacks {
    pub on_play: LibraryPlayCb,
    pub on_play_queue: LibraryIndexCb,
    pub on_move_item: LibraryMoveCb,
    pub on_remove_item: LibraryPlaylistEntryCb,
    pub on_queue_add: LibraryVideoActionCb,
    pub on_queue_play_next: LibraryVideoActionCb,
    pub on_open_context_menu: LibraryContextMenuCb,
    pub on_hover: LibraryHoverCb,
}

/// 選択中プレイリストのキュー表示用スナップショット。
#[derive(Clone, Debug)]
pub struct PlaylistQueueBadge {
    pub playlist_name: String,
    pub index: usize,
    pub count: usize,
    pub running: bool,
}

/// プレイリストタブ外枠のコールバック束。
pub struct LibraryPlaylistCallbacks {
    pub on_create_playlist: LibraryClickCb,
    pub on_import_playlist: LibraryClickCb,
    pub on_select_playlist: LibraryPlaylistIdCb,
    pub on_begin_rename: LibraryPlaylistIdCb,
    pub on_commit_rename: LibraryPlaylistIdCb,
    pub on_move_list: LibraryMoveCb,
    pub on_delete_playlist: LibraryPlaylistIdCb,
    pub on_sync_playlist: LibraryClickCb,
    pub on_queue_stop: LibraryPlaylistIdCb,
    pub on_sort_by_published: LibraryClickCb,
    pub on_reverse_items: LibraryClickCb,
    pub on_load_more_items: LibraryClickCb,
    pub playlists_list_autoscroll: Option<AutoScrollBind>,
}

/// ライブラリ単一コレクションタブ（お気に入り・あとで見る）の表示状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryCollectionViewState {
    Items,
    Loading,
    Empty,
}

/// 一覧要素有無と読込中フラグから表示状態を決定する。
pub fn library_collection_view_state(has_items: bool, loading: bool) -> LibraryCollectionViewState {
    if has_items {
        LibraryCollectionViewState::Items
    } else if loading {
        LibraryCollectionViewState::Loading
    } else {
        LibraryCollectionViewState::Empty
    }
}

/// 動画行ごとのコールバック束（履歴・お気に入り・あとで見る・横断検索で共用）。
pub type LibraryHoverCb = Rc<dyn Fn(String, bool, &mut Window, &mut App) + 'static>;

#[derive(Clone)]
pub struct LibraryRowCallbacks {
    pub on_play: LibraryPlayCb,
    pub on_remove_history: LibraryVideoIdCb,
    pub on_remove_favorite: LibraryVideoIdCb,
    pub on_remove_watch_later: LibraryVideoIdCb,
    pub on_toggle_fav: LibraryVideoActionToggleCb,
    pub on_toggle_playlist_menu: LibraryMenuToggleCb,
    pub on_open_context_menu: LibraryContextMenuCb,
    pub on_toggle_watch_later: LibraryVideoActionToggleCb,
    pub on_queue_add: LibraryVideoActionCb,
    pub on_queue_play_next: LibraryVideoActionCb,
    pub on_hover: LibraryHoverCb,
}

/// ライブラリページ外枠のコールバック束。
pub struct LibraryPageCallbacks {
    pub on_select_tab: LibraryTabCb,
    pub on_select_service: LibraryServiceCb,
    pub on_history_load_more: LibraryClickCb,
    pub on_stats_reload: LibraryClickCb,
    pub stats_autoscroll: Option<AutoScrollBind>,
    pub playlist: LibraryPlaylistCallbacks,
}

/// `/library` 画面全体の骨格（見出し・6 タブ切替バー・各タブ本体）を描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_library_page(
    state: &LibraryPageState,
    list_element: Option<AnyElement>,
    new_playlist_name_text: &str,
    import_url_text: &str,
    selected_playlist_queue: Option<PlaylistQueueBadge>,
    playlists_stacked: bool,
    stats_narrow: bool,
    tz_offset_minutes: i32,
    theme: Theme,
    lang: Language,
    callbacks: LibraryPageCallbacks,
    cx: &mut App,
) -> AnyElement {
    // 6 タブバー（旧仕様準拠: 下線区切り・枠なし・アクティブ時は上角丸背景＋直線アンダーライン）
    let mut tab_bar = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1()
        .border_b_1()
        .border_color(theme.border);

    for tab in LibraryTab::ALL {
        let active = state.session.active_tab == tab;
        let on_tab = Rc::clone(&callbacks.on_select_tab);
        tab_bar = tab_bar.child(
            div()
                .id(("ytb-lib-tab", tab as usize))
                .relative()
                .px_4()
                .py_2()
                .text_sm()
                .whitespace_nowrap()
                .when(active, |el| {
                    el.rounded_t_md()
                        .bg(theme.bg_hover)
                        .text_color(theme.fg)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .when(!active, |el| {
                    el.text_color(theme.fg_muted)
                        .hover(move |s| s.text_color(theme.fg))
                })
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |_, win, cx| on_tab(tab, win, cx))
                .child(t(lang, tab.label_key()).to_string())
                .when(active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.0))
                            .bg(theme.accent),
                    )
                }),
        );
    }

    if state.session.active_tab != LibraryTab::Stats {
        let mut service_chips = div().flex().items_center().gap_1().ml_auto();
        for &svc in LibraryServiceFilter::ALL {
            let active = state.session.service_filter == svc;
            let on_svc = Rc::clone(&callbacks.on_select_service);
            service_chips = service_chips.child(compact_action_chip(
                SharedString::from(format!("ytb-lib-svc-{}", svc as usize)),
                t(lang, svc.label_key()),
                active,
                false,
                false,
                theme,
                move |_, win, cx| on_svc(svc, win, cx),
            ));
        }
        tab_bar = tab_bar.child(service_chips);
    }

    let tab_body: AnyElement = match state.session.active_tab {
        LibraryTab::History => {
            let search_bar = div()
                .w_full()
                .max_w(px(420.0))
                .child(state.history_search_input.clone());

            let content: AnyElement = if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else if state.session.history_loading {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "common.loading").to_string())
                    .into_any_element()
            } else {
                let has_search_query = !state.session.history_query.trim().is_empty();
                let empty_key = if has_search_query {
                    "library.history.searchEmpty"
                } else {
                    "library.history.empty"
                };
                let mut empty_box = div().p_4().flex().flex_col().items_start().gap_2().child(
                    div().text_xs().text_color(theme.fg_muted).child(
                        t(
                            lang,
                            library_empty_message_key(
                                state.session.service_filter,
                                empty_key,
                                state.session.history_has_more,
                                has_search_query,
                            ),
                        )
                        .to_string(),
                    ),
                );
                // 既表示行を全件削除して空になっても `has_more` が真なら次ページを読み込める
                if state.session.history_has_more {
                    let on_more = Rc::clone(&callbacks.on_history_load_more);
                    let busy = state.session.history_loading || state.session.history_loading_more;
                    let label = if busy {
                        t(lang, "common.loading")
                    } else {
                        t(lang, "library.history.loadMore")
                    };
                    empty_box = empty_box.child(compact_action_chip(
                        SharedString::from("lib-hist-load-more-empty"),
                        label,
                        false,
                        false,
                        busy,
                        theme,
                        move |_, win, cx| on_more(win, cx),
                    ));
                }
                empty_box.into_any_element()
            };

            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(search_bar)
                .child(content)
                .into_any_element()
        }
        LibraryTab::Favorites => match (
            library_collection_view_state(list_element.is_some(), state.session.favorites_loading),
            list_element,
        ) {
            (LibraryCollectionViewState::Items, Some(list_el)) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(list_el)
                .into_any_element(),
            (LibraryCollectionViewState::Loading, _) => div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "common.loading").to_string())
                .into_any_element(),
            (LibraryCollectionViewState::Empty, _) | (LibraryCollectionViewState::Items, None) => {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(
                        t(
                            lang,
                            library_empty_message_key(
                                state.session.service_filter,
                                "library.favorite.empty",
                                false,
                                false,
                            ),
                        )
                        .to_string(),
                    )
                    .into_any_element()
            }
        },
        LibraryTab::Playlists => playlists::render_library_playlists_body(
            state,
            list_element,
            new_playlist_name_text,
            import_url_text,
            selected_playlist_queue,
            playlists_stacked,
            tz_offset_minutes,
            theme,
            lang,
            callbacks.playlist,
            cx,
        ),
        LibraryTab::WatchLater => match (
            library_collection_view_state(
                list_element.is_some(),
                state.session.watch_later_loading,
            ),
            list_element,
        ) {
            (LibraryCollectionViewState::Items, Some(list_el)) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(list_el)
                .into_any_element(),
            (LibraryCollectionViewState::Loading, _) => div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "common.loading").to_string())
                .into_any_element(),
            (LibraryCollectionViewState::Empty, _) | (LibraryCollectionViewState::Items, None) => {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(
                        t(
                            lang,
                            library_empty_message_key(
                                state.session.service_filter,
                                "library.watchLater.empty",
                                false,
                                false,
                            ),
                        )
                        .to_string(),
                    )
                    .into_any_element()
            }
        },
        LibraryTab::Search => {
            let search_bar = div()
                .w_full()
                .max_w(px(420.0))
                .child(state.cross_search_input.clone());

            let q_trimmed = normalize_library_search_query(&state.session.search_query);
            let content: AnyElement = if q_trimmed.is_empty() {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.search.hint").to_string())
                    .into_any_element()
            } else if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else if state.session.search_loading {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "common.loading").to_string())
                    .into_any_element()
            } else {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(
                        t(
                            lang,
                            library_empty_message_key(
                                state.session.service_filter,
                                "library.search.empty",
                                false,
                                true,
                            ),
                        )
                        .to_string(),
                    )
                    .into_any_element()
            };

            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(search_bar)
                .child(content)
                .into_any_element()
        }
        LibraryTab::Stats => stats::render_library_stats_body(
            state,
            stats_narrow,
            theme,
            lang,
            callbacks.on_stats_reload,
            callbacks.stats_autoscroll,
            cx,
        ),
    };

    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(tab_bar)
        .child(tab_body)
        .into_any_element()
}

/// サービス絞り込み適用中の 0 件表示メッセージを専用キーへ切り替える。
/// 検索クエリが有効な場合は不一致文言（`default_key`）を優先し、
/// 未読込ページが残っている場合は「読み込んだ範囲にない」文言へ切り替える。
pub(super) fn library_empty_message_key(
    service_filter: LibraryServiceFilter,
    default_key: &'static str,
    has_more: bool,
    has_search_query: bool,
) -> &'static str {
    if service_filter == LibraryServiceFilter::All || has_search_query {
        default_key
    } else if has_more {
        "library.serviceFilter.emptyLoaded"
    } else {
        "library.serviceFilter.empty"
    }
}

#[cfg(test)]
mod ux_tests {
    use super::*;

    /// LB-EMPTY-01: お気に入り・あとで見るの読込中と空表示を分離し、エラー時は最新世代のみ解除する。
    #[test]
    fn lb_empty_01_favorites_and_watch_later_loading_vs_empty() {
        let mut s = LibrarySessionState::new();
        assert_eq!(
            library_collection_view_state(!s.favorites.is_empty(), s.favorites_loading),
            LibraryCollectionViewState::Empty
        );
        assert_eq!(
            library_collection_view_state(!s.watch_later.is_empty(), s.watch_later_loading),
            LibraryCollectionViewState::Empty
        );

        let fav_req1 = s.begin_favorites_load();
        assert!(s.favorites_loading);
        assert_eq!(
            library_collection_view_state(!s.favorites.is_empty(), s.favorites_loading),
            LibraryCollectionViewState::Loading
        );
        let fav_req2 = s.begin_favorites_load();
        assert!(!s.finish_favorites_err(fav_req1));
        assert!(s.favorites_loading);
        assert!(s.finish_favorites_err(fav_req2));
        assert!(!s.favorites_loading);
        assert_eq!(
            library_collection_view_state(!s.favorites.is_empty(), s.favorites_loading),
            LibraryCollectionViewState::Empty
        );

        let fav_req3 = s.begin_favorites_load();
        assert!(s.favorites_loading);
        assert!(s.apply_favorites(fav_req3, Vec::new()));
        assert!(!s.favorites_loading);
        assert_eq!(
            library_collection_view_state(!s.favorites.is_empty(), s.favorites_loading),
            LibraryCollectionViewState::Empty
        );

        // 読込中にローカル除去で世代失効させた後、遅れて到着した先行応答でも loading が固着しない
        let fav_stale = s.begin_favorites_load();
        assert!(s.favorites_loading);
        assert!(!s.remove_favorite_local("vid-missing"));
        assert!(!s.favorites_loading);
        assert!(!s.apply_favorites(fav_stale, Vec::new()));
        assert!(!s.finish_favorites_err(fav_stale));
        assert!(!s.favorites_loading);
        assert_eq!(
            library_collection_view_state(!s.favorites.is_empty(), s.favorites_loading),
            LibraryCollectionViewState::Empty
        );

        let wl_req1 = s.begin_watch_later_load();
        assert!(s.watch_later_loading);
        assert_eq!(
            library_collection_view_state(!s.watch_later.is_empty(), s.watch_later_loading),
            LibraryCollectionViewState::Loading
        );
        let wl_req2 = s.begin_watch_later_load();
        assert!(!s.finish_watch_later_err(wl_req1));
        assert!(s.watch_later_loading);
        assert!(s.finish_watch_later_err(wl_req2));
        assert!(!s.watch_later_loading);
        assert_eq!(
            library_collection_view_state(!s.watch_later.is_empty(), s.watch_later_loading),
            LibraryCollectionViewState::Empty
        );

        let wl_req3 = s.begin_watch_later_load();
        assert!(s.apply_watch_later(wl_req3, Vec::new()));
        assert!(!s.watch_later_loading);
        assert_eq!(
            library_collection_view_state(!s.watch_later.is_empty(), s.watch_later_loading),
            LibraryCollectionViewState::Empty
        );

        let wl_stale = s.begin_watch_later_load();
        assert!(s.watch_later_loading);
        assert!(!s.remove_watch_later_local("vid-missing"));
        assert!(!s.watch_later_loading);
        assert!(!s.apply_watch_later(wl_stale, Vec::new()));
        assert!(!s.finish_watch_later_err(wl_stale));
        assert!(!s.watch_later_loading);
        assert_eq!(
            library_collection_view_state(!s.watch_later.is_empty(), s.watch_later_loading),
            LibraryCollectionViewState::Empty
        );
    }

    /// LB-EMPTY-02: サービス絞り込み中は 0 件メッセージを専用キーへ切り替え（未読込ページ残あり時はLoaded文言）、`All` および検索クエリ有効時はタブ既定キーを保つ。
    #[test]
    fn lb_empty_02_service_filter_empty_message_key() {
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::All,
                "library.history.empty",
                false,
                false
            ),
            "library.history.empty"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::All,
                "library.history.empty",
                true,
                false
            ),
            "library.history.empty"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::YouTube,
                "library.history.empty",
                false,
                false
            ),
            "library.serviceFilter.empty"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::Twitch,
                "library.playlist.empty",
                true,
                false
            ),
            "library.serviceFilter.emptyLoaded"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::YouTube,
                "library.history.searchEmpty",
                false,
                true
            ),
            "library.history.searchEmpty"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::Twitch,
                "library.history.searchEmpty",
                true,
                true
            ),
            "library.history.searchEmpty"
        );
        assert_eq!(
            library_empty_message_key(
                LibraryServiceFilter::Twitch,
                "library.search.empty",
                false,
                true
            ),
            "library.search.empty"
        );
    }
}
