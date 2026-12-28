use std::collections::{HashMap, HashSet};

use ytb_core::model::{Category, Channel, FeedItem};

use crate::components::video_row::{ActionsPlacement, ThumbSize};
use crate::theme::Density;

use super::layout::{
    feed_channel_row_height, feed_channel_row_is_stacked, feed_channels_narrow_list_height,
    feed_effective_width, feed_is_narrow_layout, feed_list_effective_width, feed_row_width_band,
    feed_virtual_row_height, normalize_feed_category_filters, should_close_feed_dropdown,
    FeedDropdownKind, FeedDropdownState, FeedRowWidthBand, FEED_CHANNELS_NARROW_MAX_HEIGHT_PX,
    FEED_CHANNEL_ROW_HEIGHT_PX, FEED_CHANNEL_ROW_STACKED_HEIGHT_PX,
    FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX,
};
use super::rows::feed_block_disabled;
use super::state::{
    build_feed_row_displays, feed_reload_is_unchanged, fill_visible_channel_indices,
    FeedRowDisplay, FeedSnapshotCacheState,
};

fn sample_channel(id: &str, category_id: Option<i64>) -> Channel {
    Channel {
        channel_id: id.to_string(),
        title: id.to_string(),
        thumbnail_url: None,
        category_id,
        subscribed_at: String::new(),
        last_polled_at: None,
        service: "youtube".to_string(),
        handle: None,
    }
}

fn dropdown_state(kind: FeedDropdownKind) -> FeedDropdownState {
    FeedDropdownState {
        kind,
        anchor_x: 120.0,
        anchor_y: 240.0,
    }
}

/// FP-01: `should_close_feed_dropdown` は購読解除または左列カテゴリ絞込条件外で
/// 対象行が消滅した `ChannelCategory` ドロップダウンのみ閉じる。
#[test]
fn fp_01_should_close_feed_dropdown_on_channel_removal_and_category_filter() {
    let dd_a = dropdown_state(FeedDropdownKind::ChannelCategory("UC_A".to_string()));
    let ch_a_cat10 = sample_channel("UC_A", Some(10));
    let ch_a_cat20 = sample_channel("UC_A", Some(20));
    let ch_a_none = sample_channel("UC_A", None);
    let ch_b_cat10 = sample_channel("UC_B", Some(10));

    // すべて表示（None）: 対象チャンネルが残存すれば維持、購読解除で消滅すれば閉じる
    assert!(!should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_cat10.clone(), ch_b_cat10.clone()],
        None
    ));
    assert!(should_close_feed_dropdown(
        Some(&dd_a),
        std::slice::from_ref(&ch_b_cat10),
        None
    ));
    assert!(should_close_feed_dropdown(Some(&dd_a), &[], None));

    // 指定カテゴリ絞込（Some(10)）: 一致なら維持、別カテゴリ・未分類へ変更されたら閉じる
    assert!(!should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_cat10.clone(), ch_b_cat10.clone()],
        Some(10)
    ));
    assert!(should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_cat20.clone(), ch_b_cat10.clone()],
        Some(10)
    ));
    assert!(should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_none.clone(), ch_b_cat10.clone()],
        Some(10)
    ));

    // 未分類絞込（Some(0)）: 未分類なら維持、カテゴリ付与されたら閉じる
    assert!(!should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_none, ch_b_cat10.clone()],
        Some(0)
    ));
    assert!(should_close_feed_dropdown(
        Some(&dd_a),
        &[ch_a_cat10, ch_b_cat10],
        Some(0)
    ));
}

/// FP-02: `should_close_feed_dropdown` は全チャンネル消滅時のみ `ChanCatFilter` を閉じ、
/// 常設ドロップダウンおよび未開状態は常に維持する。
#[test]
fn fp_02_should_close_feed_dropdown_on_chan_cat_filter_and_persistent_kinds() {
    let dd_chan_filter = dropdown_state(FeedDropdownKind::ChanCatFilter);
    let ch_cat20 = sample_channel("UC_B", Some(20));

    // チャンネルが 1 件以上あれば左列パネルとフィルタボタンは存続する（表示一致 0 件でも維持）
    assert!(!should_close_feed_dropdown(
        Some(&dd_chan_filter),
        &[ch_cat20],
        Some(10)
    ));
    // 最後の 1 件が解除されて channels が空になるとパネルごと消滅するため閉じる
    assert!(should_close_feed_dropdown(Some(&dd_chan_filter), &[], None));

    // 常設ドロップダウンと未開状態は channels が空でも維持
    for persistent_kind in [
        FeedDropdownKind::SubCategory,
        FeedDropdownKind::FeedFilterCat,
        FeedDropdownKind::FeedFilterKind,
    ] {
        let dd = dropdown_state(persistent_kind);
        assert!(!should_close_feed_dropdown(Some(&dd), &[], None));
    }
    assert!(!should_close_feed_dropdown(None, &[], None));
}

/// FP-03: `normalize_feed_category_filters` が消滅したカテゴリ ID を `None` へ戻し、`Some(0)`（未分類）と現存 ID は維持する。
#[test]
fn fp_03_normalize_feed_category_filters_clears_stale_ids() {
    let cats = vec![Category {
        id: 10,
        name: "Music".to_string(),
        sort_order: 0,
    }];
    let mut filter_cat = Some(99);
    let mut chan_cat_filter = Some(0);
    let mut sub_category = Some(99);
    normalize_feed_category_filters(
        &mut filter_cat,
        &mut chan_cat_filter,
        &mut sub_category,
        &cats,
    );
    assert_eq!(filter_cat, None);
    assert_eq!(chan_cat_filter, Some(0));
    assert_eq!(sub_category, None);

    let mut filter_cat2 = Some(10);
    let mut chan_cat_filter2 = Some(10);
    let mut sub_category2 = Some(10);
    normalize_feed_category_filters(
        &mut filter_cat2,
        &mut chan_cat_filter2,
        &mut sub_category2,
        &cats,
    );
    assert_eq!(filter_cat2, Some(10));
    assert_eq!(chan_cat_filter2, Some(10));
    assert_eq!(sub_category2, Some(10));
}

/// FP-04: キュー幅減算・2 カラム／狭幅判定・右ペイン実効幅・4 幅帯境界値・
/// `ActionsPlacement`・両密度行高・見切れゼロ（高さバジェット余裕）を検証する。
#[test]
fn fp_04_width_bands_and_virtual_row_heights() {
    // キュー開閉による実効幅減算と下限クランプ
    assert_eq!(feed_effective_width(1280.0, false), 1280.0);
    assert_eq!(feed_effective_width(1280.0, true), 940.0);
    assert_eq!(feed_effective_width(600.0, false), 600.0);
    assert_eq!(feed_effective_width(600.0, true), 260.0);
    assert_eq!(feed_effective_width(300.0, true), 0.0);
    assert_eq!(feed_effective_width(-10.0, false), 0.0);

    // 狭幅 1 カラム境界（最小幅 600px はキュー開閉とも狭幅、キュー閉: 760px、キュー開: 1100px）
    assert!(feed_is_narrow_layout(600.0, false));
    assert!(feed_is_narrow_layout(600.0, true));
    assert!(feed_is_narrow_layout(759.0, false));
    assert!(!feed_is_narrow_layout(760.0, false));
    assert!(feed_is_narrow_layout(1099.0, true));
    assert!(!feed_is_narrow_layout(1100.0, true));

    // 購読チャンネル行の 2 段積み境界（実効幅 420px 未満、キュー開時は 760px 未満で 2 段化）
    assert_eq!(FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX, 420.0);
    assert!(feed_channel_row_is_stacked(419.9, false));
    assert!(!feed_channel_row_is_stacked(420.0, false));
    assert!(!feed_channel_row_is_stacked(600.0, false));
    assert!(feed_channel_row_is_stacked(600.0, true));
    assert!(feed_channel_row_is_stacked(759.9, true));
    assert!(!feed_channel_row_is_stacked(760.0, true));
    assert!(!feed_channel_row_is_stacked(1280.0, true));

    // 購読チャンネル仮想リストの固定行高と狭幅時の表示高さ上限
    assert_eq!(
        feed_channel_row_height(419.9, false),
        FEED_CHANNEL_ROW_STACKED_HEIGHT_PX
    );
    assert_eq!(
        feed_channel_row_height(420.0, false),
        FEED_CHANNEL_ROW_HEIGHT_PX
    );
    assert_eq!(
        feed_channel_row_height(759.9, true),
        FEED_CHANNEL_ROW_STACKED_HEIGHT_PX
    );
    assert_eq!(
        feed_channel_row_height(760.0, true),
        FEED_CHANNEL_ROW_HEIGHT_PX
    );
    assert_eq!(
        feed_channels_narrow_list_height(0, FEED_CHANNEL_ROW_HEIGHT_PX),
        0.0
    );
    assert_eq!(feed_channels_narrow_list_height(2, 46.0), 92.0);
    assert_eq!(
        feed_channels_narrow_list_height(10, 46.0),
        FEED_CHANNELS_NARROW_MAX_HEIGHT_PX
    );
    assert_eq!(feed_channels_narrow_list_height(5, f32::NAN), 0.0);
    assert_eq!(
        feed_channels_narrow_list_height(usize::MAX, 46.0),
        FEED_CHANNELS_NARROW_MAX_HEIGHT_PX
    );

    // リスト領域実効幅（狭幅 1 カラム時は全幅、2 カラム時は左列 340 + ギャップ 12 = 352px 減算）
    assert_eq!(feed_list_effective_width(759.0, false), 759.0);
    assert_eq!(feed_list_effective_width(600.0, true), 260.0);
    assert_eq!(feed_list_effective_width(1099.0, true), 759.0);
    assert_eq!(feed_list_effective_width(760.0, false), 408.0);
    assert_eq!(feed_list_effective_width(1100.0, true), 408.0);
    assert_eq!(feed_list_effective_width(1280.0, false), 928.0);
    assert_eq!(feed_list_effective_width(1280.0, true), 588.0);

    // 4 幅帯の境界値と ActionsPlacement・Comfortable / Compact 行高
    let cases = [
        (
            0.0_f32,
            FeedRowWidthBand::UltraNarrow,
            ActionsPlacement::FullWidthBelow,
            168.0_f32,
            152.0_f32,
        ),
        (
            339.9,
            FeedRowWidthBand::UltraNarrow,
            ActionsPlacement::FullWidthBelow,
            168.0,
            152.0,
        ),
        (
            340.0,
            FeedRowWidthBand::Narrow,
            ActionsPlacement::FullWidthBelow,
            142.0,
            126.0,
        ),
        (
            439.9,
            FeedRowWidthBand::Narrow,
            ActionsPlacement::FullWidthBelow,
            142.0,
            126.0,
        ),
        (
            440.0,
            FeedRowWidthBand::Medium,
            ActionsPlacement::Below,
            136.0,
            120.0,
        ),
        (
            539.9,
            FeedRowWidthBand::Medium,
            ActionsPlacement::Below,
            136.0,
            120.0,
        ),
        (
            540.0,
            FeedRowWidthBand::Wide,
            ActionsPlacement::Below,
            110.0,
            94.0,
        ),
        (
            928.0,
            FeedRowWidthBand::Wide,
            ActionsPlacement::Below,
            110.0,
            94.0,
        ),
    ];

    for (pane_w, expected_band, expected_placement, expected_comf, expected_comp) in cases {
        let band = feed_row_width_band(pane_w);
        assert_eq!(band, expected_band, "pane_w={pane_w}");
        assert_eq!(
            band.actions_placement(),
            expected_placement,
            "pane_w={pane_w}"
        );
        assert_eq!(
            feed_virtual_row_height(pane_w, Density::Comfortable),
            expected_comf,
            "pane_w={pane_w} comfortable"
        );
        assert_eq!(
            feed_virtual_row_height(pane_w, Density::Compact),
            expected_comp,
            "pane_w={pane_w} compact"
        );
    }

    // 見切れゼロ検証: 4 帯域 × 両密度で実描画バジェット（パディング・サムネ・2 行タイトル・
    // 1 行メタ・折り返しアクションチップ群・下罫線 1px）以上の固定行高が確保されること
    let band_specs = [
        (540.0_f32, FeedRowWidthBand::Wide, 1_usize),
        (440.0, FeedRowWidthBand::Medium, 2),
        (340.0, FeedRowWidthBand::Narrow, 2),
        (260.0, FeedRowWidthBand::UltraNarrow, 3),
    ];
    for density in [Density::Comfortable, Density::Compact] {
        let m = density.metrics();
        let thumb_h = ThumbSize::Sm.height_px(m);
        let title_h = 19.0 * 2.0;
        let sub_h = m.row_sub_margin_top + 16.0 + m.row_sub_margin_bottom;
        let pad_y = m.row_pad_y * 2.0;
        let border_h = 1.0;

        for (pane_w, band, action_rows) in band_specs {
            let actions_h = 22.0 * action_rows as f32 + 4.0 * (action_rows - 1) as f32;
            let required_h = match band.actions_placement() {
                ActionsPlacement::Below => {
                    pad_y + thumb_h.max(title_h + sub_h + actions_h) + border_h
                }
                ActionsPlacement::FullWidthBelow => {
                    let top_h = thumb_h.max(title_h + sub_h);
                    pad_y + top_h + 6.0 + actions_h + border_h
                }
                ActionsPlacement::Side => unreachable!(),
            };
            let actual_h = feed_virtual_row_height(pane_w, density);
            assert!(
                actual_h >= required_h,
                "density={density:?} band={band:?}: actual_h={actual_h} < required_h={required_h}"
            );
        }
    }
}

#[test]
fn fp_08_feed_row_display_caches_vod_time_with_tz_invalidation_and_excludes_live() {
    let vod = FeedItem {
        video_id: "jNQXAC9IVRw".to_string(),
        channel_id: "UC1".to_string(),
        channel_title: Some("Ch1".to_string()),
        title: "VOD Video".to_string(),
        thumbnail_url: None,
        published_at: Some("2025-01-15T10:30:00Z".to_string()),
        kind: "video".to_string(),
        is_read: false,
        broadcast_state: None,
        broadcast_start_ms: None,
        description: None,
    };
    let disp = FeedRowDisplay::from_item(42, &vod, Some(0));
    assert_eq!(disp.row_uid, 42);
    assert!(!disp.is_live_or_upcoming);
    assert_eq!(
        disp.vod_dot_time(&vod, 0).as_deref(),
        Some("· 2025/01/15 10:30")
    );
    // タイムゾーン変更時はキャッシュを自動更新する
    assert_eq!(
        disp.vod_dot_time(&vod, 540).as_deref(),
        Some("· 2025/01/15 19:30")
    );
    // 明示無効化後も再計算できる
    disp.invalidate_vod_time_cache();
    assert_eq!(
        disp.vod_dot_time(&vod, -300).as_deref(),
        Some("· 2025/01/15 05:30")
    );

    // Live / Upcoming 行は VOD キャッシュ対象外
    let mut live = vod.clone();
    live.broadcast_state = Some("live".to_string());
    let live_disp = FeedRowDisplay::from_item(43, &live, Some(0));
    assert!(live_disp.is_live_or_upcoming);
    assert!(live_disp.vod_time_cache.borrow().is_none());

    let mut upcoming = vod;
    upcoming.broadcast_state = Some("upcoming".to_string());
    let upcoming_disp = FeedRowDisplay::from_item(44, &upcoming, Some(0));
    assert!(upcoming_disp.is_live_or_upcoming);
    assert!(upcoming_disp.vod_time_cache.borrow().is_none());
}

#[test]
fn fp_09_row_uid_monotonic_stability_and_visible_channel_indices_match_filter() {
    let mk_item = |vid: &str| FeedItem {
        video_id: vid.to_string(),
        channel_id: "UC1".to_string(),
        channel_title: Some("Ch1".to_string()),
        title: format!("Title {vid}"),
        thumbnail_url: None,
        published_at: None,
        kind: "video".to_string(),
        is_read: false,
        broadcast_state: None,
        broadcast_start_ms: None,
        description: None,
    };
    let mut next_uid = 1u64;
    let items1 = vec![mk_item("v1"), mk_item("v2"), mk_item("v3")];
    let (d1, map1) = build_feed_row_displays(&items1, &HashMap::new(), &mut next_uid, Some(0));
    assert_eq!(
        d1.iter().map(|d| d.row_uid).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    // 先頭行 v1 削除 + 新規行 v4 追加: v2/v3 は既存 UID を維持し、v4 は単調増加 UID=4 を得る
    let items2 = vec![mk_item("v2"), mk_item("v3"), mk_item("v4")];
    let (d2, _map2) = build_feed_row_displays(&items2, &map1, &mut next_uid, Some(0));
    assert_eq!(
        d2.iter().map(|d| d.row_uid).collect::<Vec<_>>(),
        vec![2, 3, 4]
    );

    // チャンネルカテゴリフィルタのインデックスキャッシュが filter_channels_by_category と完全一致する
    let channels = vec![
        sample_channel("UCa", None),
        sample_channel("UCb", Some(10)),
        sample_channel("UCc", Some(20)),
        sample_channel("UCd", Some(10)),
    ];
    let mut cached = Vec::new();
    for filter in [None, Some(0), Some(10), Some(20), Some(99)] {
        fill_visible_channel_indices(&channels, filter, &mut cached);
        let expected_ids: Vec<&str> =
            crate::logic::feed::filter_channels_by_category(&channels, filter)
                .into_iter()
                .map(|c| c.channel_id.as_str())
                .collect();
        let actual_ids: Vec<&str> = cached
            .iter()
            .map(|&i| channels[i].channel_id.as_str())
            .collect();
        assert_eq!(actual_ids, expected_ids, "filter={filter:?}");
    }
}

/// GU-14: `feed-block` チップの無効化判定が飛行中ブロック集合と一致することを確認する。
#[test]
fn feed_block_disabled_helper_matches_in_flight_set() {
    let mut in_flight = HashSet::new();
    assert!(!feed_block_disabled(&in_flight, "UC1"));
    in_flight.insert("UC1".to_string());
    assert!(feed_block_disabled(&in_flight, "UC1"));
    assert!(!feed_block_disabled(&in_flight, "UC2"));
    in_flight.remove("UC1");
    assert!(!feed_block_disabled(&in_flight, "UC1"));
}

/// FP-10: `FeedSnapshotCacheState` の SWR 再利用・フィルタ不一致・無効化・進行中レース抑止を検証する。
#[test]
fn fp_10_snapshot_cache_reuse_invalidation_and_inflight_race() {
    let mut cache = FeedSnapshotCacheState::default();
    // コールド初期状態は再利用不可
    assert!(!cache.can_reuse("", "u=1"));
    assert!(!cache.can_reuse("u=1", "u=1"));

    // 読込成功後は同一フィルタで再利用可（空フィードでもフィルタキー非空なら可）
    cache.begin_reload();
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));
    // フィルタ変更後は不一致のため再利用不可
    assert!(!cache.can_reuse("u=1", "u=0"));
    assert!(!cache.can_reuse("u=1", "u=1|cat=10"));
    // フィルタキー空（リセット済み）は再利用不可
    assert!(!cache.can_reuse("", "u=1"));

    // 明示無効化（FeedUpdated・NG 更新・ブロック解除・show_shorts 変更・Lagged）後は再利用不可
    cache.invalidate();
    assert!(!cache.can_reuse("u=1", "u=1"));

    // 進行中レース: begin_reload 後に invalidate が起きても、旧再取得完了で valid へ戻らないこと
    cache.begin_reload();
    cache.invalidate();
    cache.finish_reload_ok();
    assert!(!cache.can_reuse("u=1", "u=1"));

    // 無効化後に開始した再取得が成功すれば再び有効化される
    cache.begin_reload();
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));
}

/// FP-11: コールド `/feed` 遷移時の空フレーム通知遅延が追い越し・完了・タイムアウト・離脱で一貫すること。
#[test]
fn fp_11_pending_enter_notify_lifecycle() {
    let mut cache = FeedSnapshotCacheState::default();
    cache.set_pending_enter_notify(1);

    // seq=2 に追い越された場合、seq=1 完了では通知消費せず seq=2 完了で消費する
    assert!(!cache.take_pending_enter_notify_on_complete(1, 2));
    assert!(cache.take_pending_enter_notify_on_complete(2, 2));
    // 完了後は seq=1 の遅延タイマーが発火しても再通知しない
    assert!(!cache.take_pending_enter_notify_on_timeout(1));

    // タイムアウト発火は一致する seq のみ 1 回消費する
    cache.set_pending_enter_notify(5);
    assert!(!cache.take_pending_enter_notify_on_timeout(4));
    assert!(cache.take_pending_enter_notify_on_timeout(5));
    assert!(!cache.take_pending_enter_notify_on_timeout(5));

    // タブ離脱やリセットで clear すると完了・タイムアウトとも通知しない
    cache.set_pending_enter_notify(7);
    cache.clear_pending_enter_notify();
    assert!(!cache.take_pending_enter_notify_on_complete(7, 7));
    assert!(!cache.take_pending_enter_notify_on_timeout(7));
}

/// FP-12: `feed_reload_is_unchanged` が一覧内容とページング状態・フィルタ一致を厳密判定すること。
#[test]
fn fp_12_feed_reload_unchanged_checks_items_and_pagination() {
    let mk_item = |vid: &str, is_read: bool| FeedItem {
        video_id: vid.to_string(),
        channel_id: "UC1".to_string(),
        channel_title: Some("Ch1".to_string()),
        title: format!("Title {vid}"),
        thumbnail_url: None,
        published_at: Some("2025-01-01T00:00:00Z".to_string()),
        kind: "video".to_string(),
        is_read,
        broadcast_state: None,
        broadcast_start_ms: None,
        description: None,
    };
    let cursor_a = ytb_core::model::FeedCursor {
        published_at: Some("2025-01-01T00:00:00Z".to_string()),
        video_id: "v1".to_string(),
        is_live: false,
    };
    let cursor_b = ytb_core::model::FeedCursor {
        published_at: Some("2025-01-01T00:00:00Z".to_string()),
        video_id: "v2".to_string(),
        is_live: false,
    };
    let items = vec![mk_item("v1", false)];
    let items_read = vec![mk_item("v1", true)];

    assert!(feed_reload_is_unchanged(
        true,
        &items,
        &items,
        Some(&cursor_a),
        Some(&cursor_a),
        true,
        true,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    // フィルタ不一致
    assert!(!feed_reload_is_unchanged(
        false,
        &items,
        &items,
        Some(&cursor_a),
        Some(&cursor_a),
        true,
        true,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    // 既読状態変化
    assert!(!feed_reload_is_unchanged(
        true,
        &items,
        &items_read,
        Some(&cursor_a),
        Some(&cursor_a),
        true,
        true,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    // カーソル変化
    assert!(!feed_reload_is_unchanged(
        true,
        &items,
        &items,
        Some(&cursor_a),
        Some(&cursor_b),
        true,
        true,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    // has_more 変化
    assert!(!feed_reload_is_unchanged(
        true,
        &items,
        &items,
        Some(&cursor_a),
        Some(&cursor_a),
        true,
        false,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
}

/// FP-13: `on_show_shorts_changed` が保存コミットとイベント到着の逆転で新スナップショットを失効させないこと。
#[test]
fn fp_13_show_shorts_changed_dedups_both_orders_and_resets() {
    let mut cache = FeedSnapshotCacheState::default();
    cache.begin_reload();
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));

    // 経路 A: 保存コミット先着 -> 新再取得開始 -> 同一値の SettingsChanged 後着
    assert!(cache.on_show_shorts_changed(true));
    assert!(!cache.can_reuse("u=1", "u=1"));
    cache.begin_reload();
    assert!(!cache.on_show_shorts_changed(true));
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));

    // 経路 B: SettingsChanged 先着 -> 保存コミット後着
    assert!(cache.on_show_shorts_changed(false));
    assert!(!cache.can_reuse("u=1", "u=1"));
    cache.begin_reload();
    assert!(!cache.on_show_shorts_changed(false));
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));

    // 再切替（false -> true）は再び無効化する
    assert!(cache.on_show_shorts_changed(true));
    assert!(!cache.can_reuse("u=1", "u=1"));

    // Lagged / import リセット後は同一値でも再無効化する
    cache.begin_reload();
    cache.finish_reload_ok();
    cache.reset_show_shorts_tracking();
    assert!(cache.on_show_shorts_changed(true));
    assert!(!cache.can_reuse("u=1", "u=1"));
}

/// FP-14: ローカル既読化は飛行中再取得時のみキャッシュを無効化し、静止時の SWR 再利用は維持すること。
#[test]
fn fp_14_local_read_invalidates_only_while_reloading() {
    let mut cache = FeedSnapshotCacheState::default();
    cache.begin_reload();
    cache.finish_reload_ok();
    assert!(cache.can_reuse("u=1", "u=1"));

    // 非リロード中のローカル既読化は通常 /play 往復の SWR とスクロール保持を壊さない
    assert!(!cache.on_local_read(false));
    assert!(cache.can_reuse("u=1", "u=1"));

    // 飛行中再取得と交差した場合は既読前スナップショットの有効化を防ぐ
    cache.begin_reload();
    assert!(cache.on_local_read(true));
    cache.finish_reload_ok();
    assert!(!cache.can_reuse("u=1", "u=1"));
}

/// FP-15: 異サービスのチャンネル選択・サービスチップ切替・`reset_for_import` が
/// 矛盾した `channel_id + service` 0 件固定を生まないよう連動すること。
#[test]
fn fp_15_service_filter_reconciles_channel_and_import_reset() {
    use super::state::{
        apply_service_filter_change, reconcile_service_on_channel_select,
        reset_feed_filters_for_import,
    };
    use crate::logic::feed::FeedServiceFilter;

    let yt_ch = sample_channel("UCyt00000000000000000001", None);
    let mut tw_ch = sample_channel("tw:u:37402112", None);
    tw_ch.service = "twitch".to_string();

    let mut filter_service = FeedServiceFilter::Twitch;

    // Twitch 絞込中に YouTube チャンネル選択 -> filter_service を All へ戻す
    reconcile_service_on_channel_select(&mut filter_service, &yt_ch.service);
    let mut filter_channel = Some(yt_ch);
    assert_eq!(filter_service, FeedServiceFilter::All);
    assert_eq!(
        filter_channel.as_ref().map(|c| c.channel_id.as_str()),
        Some("UCyt00000000000000000001")
    );

    // YouTube チャンネル選択中に Twitch 絞込へ切替 -> filter_channel を解除する
    assert!(apply_service_filter_change(
        &mut filter_service,
        &mut filter_channel,
        FeedServiceFilter::Twitch
    ));
    assert_eq!(filter_service, FeedServiceFilter::Twitch);
    assert!(filter_channel.is_none());

    // Twitch チャンネル選択中に Twitch 絞込再選択は変化なし、YouTube 切替で解除
    filter_channel = Some(tw_ch);
    assert!(!apply_service_filter_change(
        &mut filter_service,
        &mut filter_channel,
        FeedServiceFilter::Twitch
    ));
    assert!(filter_channel.is_some());
    assert!(apply_service_filter_change(
        &mut filter_service,
        &mut filter_channel,
        FeedServiceFilter::YouTube
    ));
    assert!(filter_channel.is_none());

    // data_import 後のリセットで filter_service も All に戻る
    let mut filter_cat = Some(1);
    let mut chan_cat_filter = Some(2);
    let mut sub_category = Some(3);
    let mut dropdown = Some(dropdown_state(FeedDropdownKind::ChannelCategory(
        "UC_A".to_string(),
    )));
    filter_service = FeedServiceFilter::Twitch;
    reset_feed_filters_for_import(
        &mut filter_cat,
        &mut filter_service,
        &mut chan_cat_filter,
        &mut sub_category,
        &mut filter_channel,
        &mut dropdown,
    );
    assert_eq!(filter_cat, None);
    assert_eq!(filter_service, FeedServiceFilter::All);
    assert_eq!(chan_cat_filter, None);
    assert_eq!(sub_category, None);
    assert!(filter_channel.is_none());
    assert!(dropdown.is_none());
}

/// FP-16: `tw:l:<login>` 選択中にメタ再取得で `tw:u:<id>` へ統合された場合、
/// 同一 Twitch `handle`（大小文字非依存）の `tw:u:<id>` へ追随し、無該当なら選択解除する。
#[test]
fn fp_16_reconcile_filter_channel_follows_legacy_twitch_login_to_user_id() {
    use super::state::reconcile_filter_channel_after_meta;

    let mut legacy = sample_channel("tw:l:Shroud", None);
    legacy.service = "twitch".to_string();
    legacy.handle = Some("shroud".to_string());

    let mut merged = sample_channel("tw:u:37402112", None);
    merged.service = "twitch".to_string();
    merged.handle = Some("shroud".to_string());
    merged.title = "Shroud".to_string();

    let mut yt_same_handle = sample_channel("UCyt00000000000000000002", None);
    yt_same_handle.handle = Some("shroud".to_string());

    let mut filter_channel = Some(legacy.clone());
    reconcile_filter_channel_after_meta(
        &mut filter_channel,
        &[yt_same_handle.clone(), merged.clone()],
    );
    assert_eq!(
        filter_channel.as_ref().map(|c| c.channel_id.as_str()),
        Some("tw:u:37402112")
    );

    // 統合先 `tw:u:<id>` が存在せず YouTube に同 handle だけある場合は誤追随せず解除する
    let mut filter_channel_missing = Some(legacy);
    reconcile_filter_channel_after_meta(&mut filter_channel_missing, &[yt_same_handle]);
    assert!(filter_channel_missing.is_none());

    // 既存 ID が完全一致する場合はそのまま更新後レコードを保持する
    let mut updated_merged = merged.clone();
    updated_merged.title = "Shroud Updated".to_string();
    let mut filter_channel_exact = Some(merged);
    reconcile_filter_channel_after_meta(&mut filter_channel_exact, &[updated_merged]);
    assert_eq!(
        filter_channel_exact.as_ref().map(|c| c.title.as_str()),
        Some("Shroud Updated")
    );
}
