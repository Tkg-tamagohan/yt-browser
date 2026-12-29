//! `pages::library` の単体テスト。

use ytb_core::model::{
    FavoriteEntry, HistoryChannelStat, HistoryCursor, HistoryDayStat, HistoryPage, HistoryStats,
    LibrarySearchItem, LibrarySource, PlaylistEntry, WatchHistory, WatchLaterEntry,
};

use super::*;

fn sample_history(vid: &str) -> WatchHistory {
    WatchHistory {
        video_id: vid.to_string(),
        title: format!("Title {vid}"),
        channel_id: Some("UCtest".to_string()),
        channel_title: Some("Channel".to_string()),
        position_sec: 10,
        duration_sec: Some(100),
        last_watched_at: "2026-04-01T10:00:00Z".to_string(),
        completed: false,
    }
}

fn sample_cursor(rowid: i64) -> HistoryCursor {
    HistoryCursor {
        last_watched_at: "2026-04-01T10:00:00Z".to_string(),
        rowid,
    }
}

/// LP-01: 履歴検索・初回読込の要求世代管理（旧世代応答の破棄）と次ページ追記・重複除去。
#[test]
fn lp_01_history_generation_and_cursor_pagination() {
    let mut s = LibrarySessionState::new();
    let req1 = s.begin_history_load();
    let req2 = s.set_history_query("rust".to_string());
    assert_ne!(req1, req2);

    // 旧世代 req1 の応答は破棄される
    assert!(!s.apply_history_initial(
        req1,
        HistoryPage {
            items: vec![sample_history("stale000001")],
            next_cursor: Some(sample_cursor(1)),
        },
    ));
    assert!(s.history.is_empty());

    // 最新世代 req2 の応答が適用される
    assert!(s.apply_history_initial(
        req2,
        HistoryPage {
            items: vec![sample_history("vid00000001"), sample_history("vid00000002")],
            next_cursor: Some(sample_cursor(2)),
        },
    ));
    assert!(s.history_has_more);
    assert_eq!(s.history_virtual_row_count(), 3);

    // さらに読み込む（二重開始はガードで抑止）
    let (more_req, cur, q) = s.begin_history_load_more().expect("load more");
    assert_eq!(more_req, req2);
    assert_eq!(cur.rowid, 2);
    assert_eq!(q, "rust");
    assert!(s.begin_history_load_more().is_none());

    assert!(s.apply_history_load_more(
        more_req,
        HistoryPage {
            items: vec![sample_history("vid00000002"), sample_history("vid00000003")],
            next_cursor: None,
        },
    ));
    let ids: Vec<&str> = s.history.iter().map(|h| h.video_id.as_str()).collect();
    assert_eq!(ids, vec!["vid00000001", "vid00000002", "vid00000003"]);
    assert!(!s.history_has_more);
    assert_eq!(s.history_virtual_row_count(), 3);
}

/// LP-02: 全表示行を削除して空になっても `history_has_more` と `history_cursor` を維持し、次ページ継続可能。
#[test]
fn lp_02_history_empty_after_delete_keeps_cursor_for_load_more() {
    let mut s = LibrarySessionState::new();
    let req = s.begin_history_load();
    assert!(s.apply_history_initial(
        req,
        HistoryPage {
            items: vec![sample_history("vid00000001")],
            next_cursor: Some(sample_cursor(10)),
        },
    ));
    assert!(s.remove_history_local("vid00000001"));
    assert!(s.history.is_empty());
    assert!(s.history_has_more);
    assert_eq!(s.history_virtual_row_count(), 0);

    // 空状態からでも次ページ取得を開始できる
    let (more_req, cur, _) = s.begin_history_load_more().expect("can still load more");
    assert_eq!(cur.rowid, 10);
    assert!(s.apply_history_load_more(
        more_req,
        HistoryPage {
            items: vec![sample_history("vid00000002")],
            next_cursor: None,
        },
    ));
    assert_eq!(s.history.len(), 1);
    assert_eq!(s.history[0].video_id, "vid00000002");
}

/// LP-03: 先頭再読込（`begin_history_load`）進行中は「さらに読み込む」を抑止し、
/// 進行中の「さらに読み込む」は検索語変更で世代失効して破棄される。
#[test]
fn lp_03_history_load_more_invalidated_by_new_query() {
    let mut s = LibrarySessionState::new();
    let req1 = s.begin_history_load();
    assert!(s.apply_history_initial(
        req1,
        HistoryPage {
            items: vec![sample_history("vid00000001")],
            next_cursor: Some(sample_cursor(1)),
        },
    ));
    // 先頭再読込の進行中は同一世代＋旧カーソルでの追加読込を抑止する
    let reload_req = s.begin_history_load();
    assert!(s.begin_history_load_more().is_none());
    assert!(s.apply_history_initial(
        reload_req,
        HistoryPage {
            items: vec![sample_history("vid00000001")],
            next_cursor: Some(sample_cursor(1)),
        },
    ));

    let (more_req, _, _) = s.begin_history_load_more().unwrap();

    // 検索語変更で世代が進む
    let _req2 = s.set_history_query("new".to_string());
    assert!(!s.apply_history_load_more(
        more_req,
        HistoryPage {
            items: vec![sample_history("vid00000002")],
            next_cursor: None,
        },
    ));
}

/// LP-04: 横断検索は空・空白入力で即空にし、旧世代の応答を破棄する。
#[test]
fn lp_04_cross_search_empty_and_generation_guard() {
    let mut s = LibrarySessionState::new();
    let (req1, q1) = s.set_search_query("  music  ".to_string());
    assert_eq!(q1.as_deref(), Some("music"));
    assert!(s.search_loading);

    // 空白のみ入力で即座に未検索・空へ戻る
    let (req2, q2) = s.set_search_query("   ".to_string());
    assert!(q2.is_none());
    assert!(!s.search_loading);
    assert!(s.search_items.is_empty());
    assert_ne!(req1, req2);

    // 遅れて到着した req1 の応答は破棄される
    assert!(!s.apply_search(
        req1,
        vec![LibrarySearchItem {
            video_id: "jNQXAC9IVRw".to_string(),
            title: "Stale".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            sources: vec![LibrarySource::History],
        }],
    ));
    assert!(s.search_items.is_empty());
}

/// LP-05: 視聴統計タブの要求世代管理（旧世代破棄・失敗時 loading 解除）。
#[test]
fn lp_05_stats_generation_guard_and_error_recovery() {
    let mut s = LibrarySessionState::new();
    let req1 = s.begin_stats_load();
    let req2 = s.begin_stats_load();
    assert!(s.stats_loading);

    // 旧世代 req1 の応答は破棄
    assert!(!s.apply_stats(
        req1,
        HistoryStats {
            total_sec: 10,
            entry_count: 1,
            by_channel: vec![],
            by_day: vec![],
        },
    ));
    assert!(s.stats.is_none());

    // 最新世代 req2 の応答を適用
    assert!(s.apply_stats(
        req2,
        HistoryStats {
            total_sec: 3660,
            entry_count: 2,
            by_channel: vec![HistoryChannelStat {
                channel_id: Some("UC1".to_string()),
                channel_title: Some("Ch1".to_string()),
                total_sec: 3660,
                entry_count: 2,
            }],
            by_day: vec![HistoryDayStat {
                day: "2026-04-01".to_string(),
                total_sec: 3660,
                entry_count: 2,
            }],
        },
    ));
    assert!(!s.stats_loading);
    assert_eq!(s.stats.as_ref().unwrap().total_sec, 3660);

    // 再読込失敗時は既存 stats を保持しつつ loading を解除
    let req3 = s.begin_stats_load();
    assert!(s.finish_stats_err(req3));
    assert!(!s.stats_loading);
    assert_eq!(s.stats.as_ref().unwrap().total_sec, 3660);
}

/// LP-06: 4 帯域幅判定・キュー展開時（パネル幅 340px）しきい値・固定高仮想リスト行高が見切れゼロ要件を満たす。
#[test]
fn lp_06_narrow_breakpoints_and_row_heights() {
    assert_eq!(LIBRARY_NARROW_BREAKPOINT_PX, 520.0);
    assert!(!library_is_narrow_layout(1000.0, false));
    assert!(!library_is_narrow_layout(600.0, false));
    assert!(library_is_narrow_layout(600.0, true));
    assert_eq!(
        library_row_width_band(260.0),
        LibraryRowWidthBand::UltraNarrow
    );
    assert!(!library_is_narrow_layout(520.0, false));
    assert!(library_is_narrow_layout(519.0, false));
    // キュー展開（340px）境界: 859px -> 実効 519px < 520px (narrow)、860px -> 実効 520px (medium)
    assert!(library_is_narrow_layout(859.0, true));
    assert!(!library_is_narrow_layout(860.0, true));
    // 統計タブは実効幅 700px 未満で縦積み（最小幅 600px は開閉とも縦積み、キュー展開時は 1039px -> 699px で縦積み、1040px -> 700px で 2 カラム）
    assert!(library_stats_is_narrow(600.0, false));
    assert!(library_stats_is_narrow(600.0, true));
    assert!(!library_stats_is_narrow(700.0, false));
    assert!(library_stats_is_narrow(699.0, false));
    assert!(library_stats_is_narrow(1039.0, true));
    assert!(!library_stats_is_narrow(1040.0, true));

    // 4 帯域の境界値と ActionsPlacement 対応
    assert_eq!(library_row_width_band(600.0), LibraryRowWidthBand::Wide);
    assert_eq!(library_row_width_band(599.9), LibraryRowWidthBand::Medium);
    assert_eq!(library_row_width_band(520.0), LibraryRowWidthBand::Medium);
    assert_eq!(library_row_width_band(519.9), LibraryRowWidthBand::Narrow);
    assert_eq!(library_row_width_band(360.0), LibraryRowWidthBand::Narrow);
    assert_eq!(
        library_row_width_band(359.9),
        LibraryRowWidthBand::UltraNarrow
    );
    assert_eq!(
        LibraryRowWidthBand::Wide.actions_placement(),
        ActionsPlacement::Below
    );
    assert_eq!(
        LibraryRowWidthBand::Medium.actions_placement(),
        ActionsPlacement::Below
    );
    assert_eq!(
        LibraryRowWidthBand::Narrow.actions_placement(),
        ActionsPlacement::FullWidthBelow
    );
    assert_eq!(
        LibraryRowWidthBand::UltraNarrow.actions_placement(),
        ActionsPlacement::FullWidthBelow
    );

    // 4 帯域 × 両密度の固定行高
    let cases = [
        (600.0_f32, 114.0_f32, 98.0_f32, ActionsPlacement::Below, 1),
        (520.0, 140.0, 124.0, ActionsPlacement::Below, 2),
        (360.0, 146.0, 130.0, ActionsPlacement::FullWidthBelow, 2),
        (359.0, 172.0, 156.0, ActionsPlacement::FullWidthBelow, 3),
    ];
    // `.line_height(px(16.0))` 統一時の最悪補足行高（横断検索バッジ枠線 2px 込み = 18px）
    const TITLE_2LINES_PX: f32 = 38.0;
    const SUB_MAX_PX: f32 = 18.0;
    const ACTION_CHIP_PX: f32 = 22.0;
    const ACTION_GAP_PX: f32 = 4.0;
    const FULL_WIDTH_GAP_PX: f32 = 6.0;
    const BORDER_B_PX: f32 = 1.0;

    for (eff, comf_h, comp_h, placement, action_rows) in cases {
        assert_eq!(library_row_width_band(eff).actions_placement(), placement);
        assert_eq!(
            library_virtual_row_height(eff, Density::Comfortable),
            comf_h
        );
        assert_eq!(library_virtual_row_height(eff, Density::Compact), comp_h);

        let actions_h =
            ACTION_CHIP_PX * action_rows as f32 + ACTION_GAP_PX * (action_rows - 1) as f32;
        for (density, row_h) in [(Density::Comfortable, comf_h), (Density::Compact, comp_h)] {
            let m = density.metrics();
            let thumb_h = m.thumb_md * 9.0 / 16.0;
            let meta_top_h =
                TITLE_2LINES_PX + m.row_sub_margin_top + SUB_MAX_PX + m.row_sub_margin_bottom;
            let required = match placement {
                ActionsPlacement::Below => {
                    2.0 * m.row_pad_y + thumb_h.max(meta_top_h + actions_h) + BORDER_B_PX
                }
                ActionsPlacement::FullWidthBelow => {
                    2.0 * m.row_pad_y
                        + thumb_h.max(meta_top_h)
                        + FULL_WIDTH_GAP_PX
                        + actions_h
                        + BORDER_B_PX
                }
                ActionsPlacement::Side => unreachable!(),
            };
            assert!(
                row_h >= required,
                "eff={eff}, density={density:?}: row_h={row_h} < required={required}"
            );
        }
    }
}

/// LP-07: 先行する一覧取得応答が削除・解除の完了後に遅れて到着しても、削除済み項目が一覧へ復活しない。
#[test]
fn lp_07_stale_list_fetch_does_not_resurrect_removed_items() {
    let mut s = LibrarySessionState::new();

    // お気に入り: 先行 load 中に remove_favorite_local が走ると旧応答は世代不一致で破棄される
    let fav_req = s.begin_favorites_load();
    s.favorites.push(FavoriteEntry {
        video_id: "fav00000001".to_string(),
        title: "Fav".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        added_at: "2026-04-01T10:00:00Z".to_string(),
    });
    assert!(s.remove_favorite_local("fav00000001"));
    assert!(!s.apply_favorites(
        fav_req,
        vec![FavoriteEntry {
            video_id: "fav00000001".to_string(),
            title: "Stale Fav".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            added_at: "2026-04-01T10:00:00Z".to_string(),
        }],
    ));
    assert!(s.favorites.is_empty());

    // あとで見る: 先行 load 中に remove_watch_later_local が走ると旧応答は世代不一致で破棄される
    let wl_req = s.begin_watch_later_load();
    s.watch_later.push(WatchLaterEntry {
        video_id: "wl000000001".to_string(),
        title: "WL".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        added_at: "2026-04-01T10:00:00Z".to_string(),
    });
    assert!(s.remove_watch_later_local("wl000000001"));
    assert!(!s.apply_watch_later(
        wl_req,
        vec![WatchLaterEntry {
            video_id: "wl000000001".to_string(),
            title: "Stale WL".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            added_at: "2026-04-01T10:00:00Z".to_string(),
        }],
    ));
    assert!(s.watch_later.is_empty());

    // 履歴: 追加読み込み進行中に削除された動画は次ページ応答から除外され復活しない
    let h_req = s.begin_history_load();
    assert!(s.apply_history_initial(
        h_req,
        HistoryPage {
            items: vec![sample_history("vid00000001")],
            next_cursor: Some(sample_cursor(1)),
        },
    ));
    let (more_req, _, _) = s.begin_history_load_more().expect("load more");
    assert!(!s.remove_history_local("vid00000002"));
    assert!(s.apply_history_load_more(
        more_req,
        HistoryPage {
            items: vec![sample_history("vid00000002"), sample_history("vid00000003")],
            next_cursor: None,
        },
    ));
    let ids: Vec<&str> = s.history.iter().map(|h| h.video_id.as_str()).collect();
    assert_eq!(ids, vec!["vid00000001", "vid00000003"]);
}

/// LP-08: プレイリストタブの縦積みしきい値・キュー展開時 4 帯域判定・固定高仮想リスト行高が見切れゼロ要件を満たす。
#[test]
fn lp_08_playlist_breakpoints_and_row_heights() {
    assert!(!library_playlists_is_stacked(700.0, false));
    assert!(library_playlists_is_stacked(699.0, false));
    assert!(library_playlists_is_stacked(1039.0, true));
    assert!(!library_playlists_is_stacked(1040.0, true));

    // 2 ペイン表示（左 260 + ギャップ 16 = 276px）＋キュー展開（340px）:
    // 1135px -> 右ペイン幅 519px < 520px (narrow)、1136px -> 520px (medium)、1256px -> 640px (wide)
    assert!(library_playlist_items_is_narrow(1135.0, true));
    assert!(!library_playlist_items_is_narrow(1136.0, true));
    assert!(!library_playlist_items_is_narrow(1280.0, true));
    assert_eq!(
        library_playlist_row_width_band(library_playlist_items_effective_width(1255.0, true)),
        LibraryRowWidthBand::Medium
    );
    assert_eq!(
        library_playlist_row_width_band(library_playlist_items_effective_width(1256.0, true)),
        LibraryRowWidthBand::Wide
    );
    // キュー閉じ: 795px -> 右ペイン幅 519px (narrow)、796px -> 520px (medium)、916px -> 640px (wide)
    assert!(library_playlist_items_is_narrow(795.0, false));
    assert!(!library_playlist_items_is_narrow(796.0, false));
    assert_eq!(
        library_playlist_row_width_band(library_playlist_items_effective_width(915.0, false)),
        LibraryRowWidthBand::Medium
    );
    assert_eq!(
        library_playlist_row_width_band(library_playlist_items_effective_width(916.0, false)),
        LibraryRowWidthBand::Wide
    );

    // 4 帯域の境界値
    assert_eq!(
        library_playlist_row_width_band(640.0),
        LibraryRowWidthBand::Wide
    );
    assert_eq!(
        library_playlist_row_width_band(639.9),
        LibraryRowWidthBand::Medium
    );
    assert_eq!(
        library_playlist_row_width_band(520.0),
        LibraryRowWidthBand::Medium
    );
    assert_eq!(
        library_playlist_row_width_band(519.9),
        LibraryRowWidthBand::Narrow
    );
    assert_eq!(
        library_playlist_row_width_band(360.0),
        LibraryRowWidthBand::Narrow
    );
    assert_eq!(
        library_playlist_row_width_band(359.9),
        LibraryRowWidthBand::UltraNarrow
    );

    // 4 帯域 × 両密度の固定行高と見切れゼロ検証（補足行 `.line_height(px(16.0))` 前提）
    let cases = [
        (640.0_f32, 112.0_f32, 96.0_f32, ActionsPlacement::Below, 1),
        (520.0, 138.0, 122.0, ActionsPlacement::Below, 2),
        (360.0, 146.0, 128.0, ActionsPlacement::FullWidthBelow, 2),
        (359.0, 172.0, 154.0, ActionsPlacement::FullWidthBelow, 3),
    ];
    const TITLE_2LINES_PX: f32 = 38.0;
    const SUB_LINE_PX: f32 = 16.0;
    const ACTION_CHIP_PX: f32 = 22.0;
    const ACTION_GAP_PX: f32 = 4.0;
    const FULL_WIDTH_GAP_PX: f32 = 6.0;
    const BORDER_B_PX: f32 = 1.0;

    for (pane_w, comf_h, comp_h, placement, action_rows) in cases {
        assert_eq!(
            library_playlist_row_width_band(pane_w).actions_placement(),
            placement
        );
        assert_eq!(
            library_playlist_row_height(pane_w, Density::Comfortable),
            comf_h
        );
        assert_eq!(
            library_playlist_row_height(pane_w, Density::Compact),
            comp_h
        );

        let actions_h =
            ACTION_CHIP_PX * action_rows as f32 + ACTION_GAP_PX * (action_rows - 1) as f32;
        for (density, row_h) in [(Density::Comfortable, comf_h), (Density::Compact, comp_h)] {
            let m = density.metrics();
            let thumb_h = m.thumb_md * 9.0 / 16.0;
            let meta_top_h =
                TITLE_2LINES_PX + m.row_sub_margin_top + SUB_LINE_PX + m.row_sub_margin_bottom;
            let required = match placement {
                ActionsPlacement::Below => {
                    2.0 * m.row_pad_y + thumb_h.max(meta_top_h + actions_h) + BORDER_B_PX
                }
                ActionsPlacement::FullWidthBelow => {
                    2.0 * m.row_pad_y
                        + thumb_h.max(meta_top_h)
                        + FULL_WIDTH_GAP_PX
                        + actions_h
                        + BORDER_B_PX
                }
                ActionsPlacement::Side => unreachable!(),
            };
            assert!(
                row_h >= required,
                "pane_w={pane_w}, density={density:?}: row_h={row_h} < required={required}"
            );
        }
    }
}

/// LP-09: `playlist_virtual_row_count` が `pl_has_more` の有無と空状態で正しく算出される。
#[test]
fn lp_09_playlist_virtual_row_count() {
    let mut s = LibrarySessionState::new();
    assert_eq!(s.playlist_virtual_row_count(), 0);
    s.playlist.pl_has_more = true;
    // 空状態時は 0（空ボックス側に「さらに読み込む」を出す）
    assert_eq!(s.playlist_virtual_row_count(), 0);

    s.playlist.items.push(PlaylistEntry {
        video_id: "vid00000001".to_string(),
        title: "V1".to_string(),
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
        position: 0,
        published_at: None,
        import_epoch: Some(1),
    });
    assert_eq!(s.playlist_virtual_row_count(), 2);
    s.playlist.pl_has_more = false;
    assert_eq!(s.playlist_virtual_row_count(), 1);
}

/// LP-10: `set_service_filter` が旧サービス世代・カーソル・項目を失効させ、
/// プレイリスト絞り込み中は並替・一括操作を抑止し、解除後に復元することを確認する（#703）。
#[test]
fn lp_10_service_filter_invalidates_paging_and_guards_playlist_mutation() {
    let mut s = LibrarySessionState::new();
    let old_hist_req = s.begin_history_load();
    s.history_loaded_service = Some(LibraryServiceFilter::All);
    s.history_cursor = Some(HistoryCursor {
        last_watched_at: "2026-01-01 00:00:00".to_string(),
        rowid: 42,
    });
    s.history_has_more = true;
    s.history_loading_more = true;

    let pl_id = 7;
    s.playlist.selected_id = Some(pl_id);
    let old_pl_req = s.playlist.select_playlist(pl_id);
    s.playlist_loaded_service = Some(LibraryServiceFilter::All);
    s.playlist.apply_initial_items(
        old_pl_req,
        pl_id,
        vec![
            PlaylistEntry {
                video_id: "vid00000001".to_string(),
                title: "YT1".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 0,
                published_at: None,
                import_epoch: Some(1),
            },
            PlaylistEntry {
                video_id: "tw:vod:1001".to_string(),
                title: "TW1".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 1,
                published_at: None,
                import_epoch: Some(1),
            },
        ],
    );
    assert!(s.playlist.can_move_item(0, 1));
    assert!(s.playlist.can_bulk_op(pl_id));

    // 同一フィルタへの再選択は無変更
    assert!(!s.set_service_filter(LibraryServiceFilter::All));
    assert_eq!(s.playlist.items.len(), 2);

    // Twitch へ切替: 旧世代・カーソル・項目を破棄し、並替・一括操作を抑止する
    assert!(s.set_service_filter(LibraryServiceFilter::Twitch));
    assert!(!s.history_req.is_current(old_hist_req));
    assert!(s.history_loaded_service.is_none());
    assert!(s.history_cursor.is_none());
    assert!(!s.history_has_more);
    assert!(!s.history_loading_more);
    assert!(!s.playlist.items_req.is_current(old_pl_req));
    assert!(s.playlist_loaded_service.is_none());
    assert!(s.playlist.items.is_empty());
    assert!(s.playlist.items_service_filtered);
    assert!(!s.playlist.can_bulk_op(pl_id));

    let next_pl_req = s.playlist.select_playlist(pl_id);
    s.playlist.apply_initial_items(
        next_pl_req,
        pl_id,
        vec![
            PlaylistEntry {
                video_id: "tw:vod:1001".to_string(),
                title: "TW1".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 1,
                published_at: None,
                import_epoch: Some(1),
            },
            PlaylistEntry {
                video_id: "tw:live:foo".to_string(),
                title: "TW2".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 2,
                published_at: None,
                import_epoch: Some(1),
            },
        ],
    );
    assert!(!s.playlist.can_move_item(0, 1));
    assert!(!s.playlist.can_bulk_op(pl_id));

    // All へ往復しても loaded_service は None となり、再読込必要状態・編集許可状態へ戻る
    assert!(s.set_service_filter(LibraryServiceFilter::All));
    assert!(s.playlist_loaded_service.is_none());
    assert!(!s.playlist.items_service_filtered);
    assert!(s.playlist.can_bulk_op(pl_id));
}

/// LP-11: 並替・一括操作進行中にサービス切替等で `items_req` が進んだ場合、
/// 表示中タブでは現行サービスでの再読込、別タブ滞在中では失効（`playlist_loaded_service = None`）、
/// 別プレイリスト選択時・同世代では無操作となること、および `apply_local_item_move` が
/// `items_service_filtered` / `reorder_busy` を防御することを確認する（#703）。
#[test]
fn lp_11_post_mutation_sync_action_and_local_move_guards() {
    let mut s = LibrarySessionState::new();
    let pl_id = 11;
    s.active_tab = LibraryTab::Playlists;
    s.playlist.selected_id = Some(pl_id);
    let req_before = s.playlist.select_playlist(pl_id);
    s.playlist_loaded_service = Some(LibraryServiceFilter::All);
    s.playlist.apply_initial_items(
        req_before,
        pl_id,
        vec![
            PlaylistEntry {
                video_id: "vid00000001".to_string(),
                title: "YT1".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 0,
                published_at: None,
                import_epoch: Some(1),
            },
            PlaylistEntry {
                video_id: "tw:vod:1001".to_string(),
                title: "TW1".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                position: 1,
                published_at: None,
                import_epoch: Some(1),
            },
        ],
    );

    // 同世代では再同期不要
    assert_eq!(
        s.resolve_post_playlist_mutation_sync(pl_id, req_before),
        PostMutationSyncAction::None
    );

    // reorder_busy 中は apply_local_item_move も抑止
    s.playlist.reorder_busy = true;
    assert!(!s.playlist.apply_local_item_move(0, 1));
    s.playlist.reorder_busy = false;

    // 並替中にサービス切替 -> Playlists タブ表示中は現行サービスで再読込が必要
    assert!(s.set_service_filter(LibraryServiceFilter::Twitch));
    assert!(!s.playlist.apply_local_item_move(0, 1));
    let filter_req = s.playlist.select_playlist(pl_id);
    s.playlist_loaded_service = Some(LibraryServiceFilter::Twitch);
    assert_eq!(
        s.resolve_post_playlist_mutation_sync(pl_id, req_before),
        PostMutationSyncAction::ReloadCurrentService
    );

    // 別タブへ移っていた場合は loaded_service を失効させて一覧をクリアする
    s.active_tab = LibraryTab::History;
    assert_eq!(
        s.resolve_post_playlist_mutation_sync(pl_id, req_before),
        PostMutationSyncAction::InvalidateLoadedService
    );
    s.invalidate_playlist_items_loaded_state();
    assert!(s.playlist_loaded_service.is_none());
    assert!(s.playlist.items.is_empty());
    assert!(!s.playlist.items_req.is_current(filter_req));

    // 別プレイリストへ切り替わっていた場合は無操作
    s.active_tab = LibraryTab::Playlists;
    s.playlist.selected_id = Some(99);
    assert_eq!(
        s.resolve_post_playlist_mutation_sync(pl_id, req_before),
        PostMutationSyncAction::None
    );
}
