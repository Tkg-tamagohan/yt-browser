//! `/feed` 画面の状態管理・プリコンピュート ViewModel・世代付き更新。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{App, AppContext, Entity, SharedString, UniformListScrollHandle};
use ytb_core::model::{Category, Channel, FeedCursor, FeedFilter, FeedItem, VideoRef};

use crate::components::scrollbar::{ScrollablePane, VerticalScrollbarView};
use crate::components::text_input::TextInput;
use crate::i18n::{t, Language};
use crate::logic::feed::{
    build_feed_display_rows, can_load_more_feed, channel_matches_category_filter, feed_filter_key,
    fmt_published_date_time, mark_feed_item_read, merge_feed_load_more, merge_feed_reload,
    ChannelCategoryQueue, FeedDisplayRow, FeedKindFilter, FeedLoadMoreParams, FeedReloadParams,
    FeedServiceFilter, PrefetchGuard,
};
use crate::logic::video_actions::{video_ref_from_feed, VideoActionState};
use crate::theme::Theme;

use super::layout::{
    normalize_feed_category_filters, FeedDropdownKind, FeedDropdownState, FeedReloadApplyResult,
};

/// VOD/アーカイブ行の日時整形キャッシュエントリ（`published_at` と `tz_offset_minutes` キー付き）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VodTimeCacheEntry {
    tz_offset_minutes: i32,
    published_at: Option<String>,
    /// `"· <formatted>"` を事前結合した表示文字列（空時は `None`）。
    dot_label: Option<SharedString>,
}

fn build_vod_time_cache(published_at: Option<&str>, tz_offset_minutes: i32) -> VodTimeCacheEntry {
    let formatted = fmt_published_date_time(published_at, tz_offset_minutes);
    let dot_label = if formatted.is_empty() {
        None
    } else {
        Some(SharedString::from(format!("· {formatted}")))
    };
    VodTimeCacheEntry {
        tz_offset_minutes,
        published_at: published_at.map(str::to_string),
        dot_label,
    }
}

/// `/feed` 仮想リスト動画行のプリコンピュート ViewModel。
///
/// データロード時に構築し、単調採番 `row_uid: u64` を `("feed-row", row_uid)` /
/// `("va-fav", row_uid)` 等の `ElementId` に採用して毎フレーム文字列確保と
/// リスト変動時のホバー/ツールチップずれを同時に排除する。
#[derive(Clone, Debug)]
pub struct FeedRowDisplay {
    pub row_uid: u64,
    pub video_id: SharedString,
    pub title: SharedString,
    pub channel_id: SharedString,
    pub channel_name: SharedString,
    pub trigger_key: SharedString,
    pub video_ref: Rc<VideoRef>,
    pub item_rc: Rc<FeedItem>,
    /// `Live` / `Upcoming` 行は現在時刻依存のため VOD 事前キャッシュ対象外とし軽量再計算する。
    pub is_live_or_upcoming: bool,
    pub(super) vod_time_cache: RefCell<Option<VodTimeCacheEntry>>,
}

impl FeedRowDisplay {
    pub fn from_item(row_uid: u64, item: &FeedItem, tz_offset_minutes: Option<i32>) -> Self {
        let is_live_or_upcoming = matches!(
            item.broadcast_state.as_deref(),
            Some("live") | Some("upcoming")
        );
        let vod_time_cache = if !is_live_or_upcoming {
            tz_offset_minutes.map(|tz| build_vod_time_cache(item.published_at.as_deref(), tz))
        } else {
            None
        };
        let channel_name = item.channel_title.as_deref().unwrap_or(&item.channel_id);
        Self {
            row_uid,
            video_id: SharedString::from(item.video_id.clone()),
            title: SharedString::from(item.title.clone()),
            channel_id: SharedString::from(item.channel_id.clone()),
            channel_name: SharedString::from(channel_name.to_string()),
            trigger_key: SharedString::from(format!("feed-{}", item.video_id)),
            video_ref: Rc::new(video_ref_from_feed(item)),
            item_rc: Rc::new(item.clone()),
            is_live_or_upcoming,
            vod_time_cache: RefCell::new(vod_time_cache),
        }
    }

    /// VOD/アーカイブ行向けの事前整形済み `"· YYYY/MM/DD HH:MM"` を返す。
    ///
    /// `published_at` と `tz_offset_minutes` が一致すれば 0-alloc でキャッシュを返し、
    /// `tz_offset_minutes` 変更や `published_at` 変化時のみ再整形して更新する。
    pub fn vod_dot_time(&self, item: &FeedItem, tz_offset_minutes: i32) -> Option<SharedString> {
        debug_assert!(!self.is_live_or_upcoming);
        if let Some(ref entry) = *self.vod_time_cache.borrow() {
            if entry.tz_offset_minutes == tz_offset_minutes
                && entry.published_at.as_deref() == item.published_at.as_deref()
            {
                return entry.dot_label.clone();
            }
        }
        let next = build_vod_time_cache(item.published_at.as_deref(), tz_offset_minutes);
        let res = next.dot_label.clone();
        *self.vod_time_cache.borrow_mut() = Some(next);
        res
    }

    /// タイムゾーン変更時に VOD 日時キャッシュを無効化する。
    pub fn invalidate_vod_time_cache(&self) {
        *self.vod_time_cache.borrow_mut() = None;
    }
}

/// `items` から `FeedRowDisplay` 一覧を構築し、既存 `video_id` の `row_uid` を維持しつつ新規項目へ単調採番する。
pub(super) fn build_feed_row_displays(
    items: &[FeedItem],
    prev_uids: &HashMap<String, u64>,
    next_row_uid: &mut u64,
    tz_offset_minutes: Option<i32>,
) -> (Vec<FeedRowDisplay>, HashMap<String, u64>) {
    let mut next_uid_map = HashMap::with_capacity(items.len());
    let mut displays = Vec::with_capacity(items.len());
    for item in items {
        let row_uid = if let Some(&existing) = prev_uids.get(&item.video_id) {
            existing
        } else {
            let uid = *next_row_uid;
            *next_row_uid = next_row_uid.wrapping_add(1).max(1);
            uid
        };
        next_uid_map.insert(item.video_id.clone(), row_uid);
        displays.push(FeedRowDisplay::from_item(row_uid, item, tz_offset_minutes));
    }
    (displays, next_uid_map)
}

/// `chan_cat_filter` に一致する `channels` のインデックス列を `out` へ再構築する。
pub(super) fn fill_visible_channel_indices(
    channels: &[Channel],
    chan_cat_filter: Option<i64>,
    out: &mut Vec<usize>,
) {
    out.clear();
    for (idx, ch) in channels.iter().enumerate() {
        if channel_matches_category_filter(ch.category_id, chan_cat_filter) {
            out.push(idx);
        }
    }
}

/// 購読チャンネル一覧行のプリコンピュート ViewModel（毎フレームの `Rc::new(ch.clone())` を廃止）。
#[derive(Clone, Debug)]
pub struct FeedChannelDisplay {
    pub row_uid: u64,
    pub channel: Rc<Channel>,
    pub title: SharedString,
    pub dd_kind: FeedDropdownKind,
}

/// `/feed` 再入場時の stale-while-revalidate スナップショット有効状態と
/// コールド遷移時の空フレーム通知遅延を追跡する軽量状態機械。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FeedSnapshotCacheState {
    epoch: u64,
    pending_epoch: u64,
    valid: bool,
    pending_enter_notify_seq: Option<u64>,
    last_seen_show_shorts: Option<bool>,
}

impl FeedSnapshotCacheState {
    pub(super) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.valid = false;
    }

    /// `feed.show_shorts` の保存コミットと `SettingsChanged` イベント到着順が逆転しても、
    /// 同一値への重複通知で進行中の新スナップショットを失効させないよう値変化時のみ無効化する。
    pub(super) fn on_show_shorts_changed(&mut self, enabled: bool) -> bool {
        if self.last_seen_show_shorts == Some(enabled) {
            return false;
        }
        self.last_seen_show_shorts = Some(enabled);
        self.invalidate();
        true
    }

    /// `RecvError::Lagged` や `data_import` 後に `feed.show_shorts` の既知値をリセットする。
    pub(super) fn reset_show_shorts_tracking(&mut self) {
        self.last_seen_show_shorts = None;
    }

    /// ローカル既読化時に先頭再取得が飛行中なら、既読化前スナップショットによる有効化を防ぐ。
    pub(super) fn on_local_read(&mut self, reloading: bool) -> bool {
        if reloading {
            self.invalidate();
            true
        } else {
            false
        }
    }

    pub(super) fn begin_reload(&mut self) {
        self.pending_epoch = self.epoch;
    }

    pub(super) fn finish_reload_ok(&mut self) {
        self.valid = self.pending_epoch == self.epoch;
    }

    pub(super) fn can_reuse(&self, items_filter_key: &str, current_filter_key: &str) -> bool {
        self.valid && !items_filter_key.is_empty() && items_filter_key == current_filter_key
    }

    pub(super) fn set_pending_enter_notify(&mut self, seq: u64) {
        self.pending_enter_notify_seq = Some(seq);
    }

    pub(super) fn take_pending_enter_notify_on_complete(
        &mut self,
        seq: u64,
        latest_load_seq: u64,
    ) -> bool {
        seq == latest_load_seq && self.pending_enter_notify_seq.take().is_some()
    }

    pub(super) fn take_pending_enter_notify_on_timeout(&mut self, seq: u64) -> bool {
        if self.pending_enter_notify_seq == Some(seq) {
            self.pending_enter_notify_seq = None;
            true
        } else {
            false
        }
    }

    pub(super) fn clear_pending_enter_notify(&mut self) {
        self.pending_enter_notify_seq = None;
    }
}

/// 同一フィルタの再取得結果が現在表示中の一覧・ページング状態と完全一致するか判定する。
#[allow(clippy::too_many_arguments)]
pub(super) fn feed_reload_is_unchanged(
    same_filter: bool,
    prev_items: &[FeedItem],
    next_items: &[FeedItem],
    prev_feed_cursor: Option<&FeedCursor>,
    next_feed_cursor: Option<&FeedCursor>,
    prev_feed_has_more: bool,
    next_feed_has_more: bool,
    prev_gap_boundary: Option<&FeedCursor>,
    next_gap_boundary: Option<&FeedCursor>,
    prev_deep_cursor: Option<&FeedCursor>,
    next_deep_cursor: Option<&FeedCursor>,
    prev_deep_has_more: bool,
    next_deep_has_more: bool,
) -> bool {
    same_filter
        && prev_items == next_items
        && prev_feed_cursor == next_feed_cursor
        && prev_feed_has_more == next_feed_has_more
        && prev_gap_boundary == next_gap_boundary
        && prev_deep_cursor == next_deep_cursor
        && prev_deep_has_more == next_deep_has_more
}

/// `/feed` 画面の状態一式。
pub struct FeedPageState {
    pub items: Vec<FeedItem>,
    pub channels: Vec<Channel>,
    pub categories: Vec<Category>,
    pub sub_input: Entity<TextInput>,
    pub sub_category: Option<i64>,
    pub new_cat_input: Entity<TextInput>,
    pub unread_only: bool,
    /// `None` = すべて / `Some(0)` = 未分類 / `Some(id)` = カテゴリ ID。
    pub filter_cat: Option<i64>,
    pub filter_kind: FeedKindFilter,
    pub filter_service: FeedServiceFilter,
    /// 登録チャンネル一覧の表示用カテゴリ絞込（`None` = すべて / `Some(0)` = 未分類 / `Some(id)`）。
    pub chan_cat_filter: Option<i64>,
    pub group_by_channel: bool,
    pub filter_channel: Option<Channel>,
    pub backfilling: bool,
    pub subscribe_busy: bool,
    pub create_cat_busy: bool,
    pub mark_all_read_busy: bool,
    pub unsubscribe_in_flight: HashSet<String>,
    pub mark_read_in_flight: HashSet<String>,
    pub channel_category_queue: ChannelCategoryQueue,
    pub feed_cursor: Option<FeedCursor>,
    pub feed_has_more: bool,
    pub gap_boundary: Option<FeedCursor>,
    pub deep_cursor: Option<FeedCursor>,
    pub deep_has_more: bool,
    pub loading_more: bool,
    /// 先頭ページの再取得（フィルタ切替・イベント再同期等）が進行中か。
    pub reloading: bool,
    /// フィルタ切替・再取得の完了順逆転を防ぐ単調増加世代。
    pub load_seq: u64,
    /// チャンネル・カテゴリ一覧の再取得競合を防ぐ単調増加世代。
    pub meta_seq: u64,
    pub items_filter_key: String,
    /// 直近スナップショットの SWR 再利用可否およびコールド遷移通知遅延状態。
    snapshot_cache: FeedSnapshotCacheState,
    /// 初回データ読込を実行済みか。
    pub initialized: bool,
    /// 行アクション（お気に入り・プレイリスト・あとで見る）の状態。
    pub video_actions: VideoActionState,
    /// 通常・グループ両モード共用の仮想リスト表示行キャッシュ。
    pub display_rows: Vec<FeedDisplayRow>,
    /// `items` と 1:1 対応するプリコンピュート行 ViewModel キャッシュ。
    pub row_displays: Vec<FeedRowDisplay>,
    /// `display_rows` / `items` 変化ごとに単調増加する世代（`ProtectedThumbScope` 先行ガード用）。
    pub display_generation: u64,
    /// 動画行 `ElementId` 用の単調増加採番カウンタ。
    next_row_uid: u64,
    /// `video_id -> row_uid` の安定対応表（リスト先頭増減時も既存行の `row_uid` を維持）。
    row_uid_by_video_id: HashMap<String, u64>,
    /// VOD 日時キャッシュ構築済みのタイムゾーンオフセット（変更時に一括無効化）。
    cached_tz_offset_minutes: Option<i32>,
    /// `channels` と 1:1 対応するプリコンピュートチャンネル行キャッシュ。
    pub channel_displays: Vec<FeedChannelDisplay>,
    /// チャンネル行用の単調増加採番カウンタ。
    next_channel_uid: u64,
    /// `channel_id -> row_uid` の安定対応表。
    channel_uid_by_id: HashMap<String, u64>,
    /// `filter_channels_by_category` 結果のインデックスキャッシュ。
    visible_channel_indices: Vec<usize>,
    /// 仮想リスト用スクロールハンドル（通常・グループ両モード共用）。
    pub list_scroll_handle: UniformListScrollHandle,
    /// 仮想リスト用スクロールバー状態。
    pub list_scrollbar: Entity<VerticalScrollbarView>,
    /// 仮想リスト用スクロールペイン。
    pub list_pane: Entity<ScrollablePane>,
    /// 購読チャンネル一覧用仮想リストスクロールハンドル。
    pub channels_scroll_handle: UniformListScrollHandle,
    /// 購読チャンネル一覧用スクロールバー状態。
    pub channels_scrollbar: Entity<VerticalScrollbarView>,
    /// 購読チャンネル一覧用スクロールペイン。
    pub channels_pane: Entity<ScrollablePane>,
    /// サムネイル先読み済みの直近スクロールバケットおよび被覆範囲ガード（毎フレーム再取得防止）。
    pub prefetch_guard: PrefetchGuard,
    /// 開いているドロップダウン状態。
    pub dropdown: Option<FeedDropdownState>,
}

impl FeedPageState {
    pub fn new(
        sub_input: Entity<TextInput>,
        new_cat_input: Entity<TextInput>,
        cx: &mut App,
    ) -> Self {
        Self {
            items: Vec::new(),
            channels: Vec::new(),
            categories: Vec::new(),
            sub_input,
            sub_category: None,
            new_cat_input,
            unread_only: true,
            filter_cat: None,
            filter_kind: FeedKindFilter::All,
            filter_service: FeedServiceFilter::All,
            chan_cat_filter: None,
            group_by_channel: false,
            filter_channel: None,
            backfilling: false,
            subscribe_busy: false,
            create_cat_busy: false,
            mark_all_read_busy: false,
            unsubscribe_in_flight: HashSet::new(),
            mark_read_in_flight: HashSet::new(),
            channel_category_queue: ChannelCategoryQueue::new(),
            feed_cursor: None,
            feed_has_more: false,
            gap_boundary: None,
            deep_cursor: None,
            deep_has_more: false,
            loading_more: false,
            reloading: false,
            load_seq: 0,
            meta_seq: 0,
            items_filter_key: String::new(),
            snapshot_cache: FeedSnapshotCacheState::default(),
            initialized: false,
            video_actions: VideoActionState::new(true),
            display_rows: Vec::new(),
            row_displays: Vec::new(),
            display_generation: 0,
            next_row_uid: 1,
            row_uid_by_video_id: HashMap::new(),
            cached_tz_offset_minutes: None,
            channel_displays: Vec::new(),
            next_channel_uid: 1,
            channel_uid_by_id: HashMap::new(),
            visible_channel_indices: Vec::new(),
            list_scroll_handle: UniformListScrollHandle::new(),
            list_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            list_pane: cx.new(|_| ScrollablePane::new()),
            channels_scroll_handle: UniformListScrollHandle::new(),
            channels_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            channels_pane: cx.new(|_| ScrollablePane::new()),
            prefetch_guard: PrefetchGuard::default(),
            dropdown: None,
        }
    }

    /// 現在のフィルタ条件から `FeedFilter` を組み立てる。
    pub fn build_filter(&self, cursor: Option<FeedCursor>) -> FeedFilter {
        FeedFilter {
            unread_only: self.unread_only,
            category_id: self.filter_cat,
            days: None,
            kind: self.filter_kind.as_api_str().map(str::to_string),
            cursor,
            channel_id: self.filter_channel.as_ref().map(|c| c.channel_id.clone()),
            service: self.filter_service.as_api_str().map(str::to_string),
        }
    }

    /// 現在のフィルタキーを返す。
    pub fn current_filter_key(&self) -> String {
        feed_filter_key(
            self.unread_only,
            self.filter_cat,
            self.filter_kind,
            self.filter_channel.as_ref().map(|c| c.channel_id.as_str()),
            self.filter_service,
        )
    }

    /// 仮想リスト用の表示行配列とプリコンピュート ViewModel 群を現在の状態から再構築する。
    pub fn rebuild_display_rows(&mut self) {
        self.display_rows =
            build_feed_display_rows(&self.items, self.group_by_channel, self.feed_has_more);
        let (displays, next_uid_map) = build_feed_row_displays(
            &self.items,
            &self.row_uid_by_video_id,
            &mut self.next_row_uid,
            self.cached_tz_offset_minutes,
        );
        self.row_uid_by_video_id = next_uid_map;
        self.row_displays = displays;
        self.display_generation = self.display_generation.wrapping_add(1);
    }

    /// タイムゾーンオフセットを同期し、変化時は全行の VOD 日時キャッシュを無効化する。
    pub fn sync_tz_offset_minutes(&mut self, tz_offset_minutes: i32) {
        if self.cached_tz_offset_minutes == Some(tz_offset_minutes) {
            return;
        }
        self.cached_tz_offset_minutes = Some(tz_offset_minutes);
        for disp in &self.row_displays {
            disp.invalidate_vod_time_cache();
        }
    }

    /// 購読チャンネル一覧のプリコンピュート表示キャッシュと可視インデックスキャッシュを再構築する。
    pub fn rebuild_channel_cache(&mut self) {
        let mut next_uid_map = HashMap::with_capacity(self.channels.len());
        let mut displays = Vec::with_capacity(self.channels.len());
        for ch in &self.channels {
            let row_uid = if let Some(&existing) = self.channel_uid_by_id.get(&ch.channel_id) {
                existing
            } else {
                let uid = self.next_channel_uid;
                self.next_channel_uid = self.next_channel_uid.wrapping_add(1).max(1);
                uid
            };
            next_uid_map.insert(ch.channel_id.clone(), row_uid);
            displays.push(FeedChannelDisplay {
                row_uid,
                channel: Rc::new(ch.clone()),
                title: SharedString::from(ch.title.clone()),
                dd_kind: FeedDropdownKind::ChannelCategory(ch.channel_id.clone()),
            });
        }
        self.channel_uid_by_id = next_uid_map;
        self.channel_displays = displays;
        self.rebuild_visible_channel_indices();
    }

    /// `chan_cat_filter` に一致する `channels` のインデックス一覧を再構築する。
    pub fn rebuild_visible_channel_indices(&mut self) {
        fill_visible_channel_indices(
            &self.channels,
            self.chan_cat_filter,
            &mut self.visible_channel_indices,
        );
    }

    /// キャッシュ済みの可視チャンネルインデックス一覧を返す（毎フレーム 0-alloc）。
    pub fn visible_channel_indices(&self) -> &[usize] {
        &self.visible_channel_indices
    }

    /// 購読チャンネル表示用カテゴリ絞込を更新し、可視インデックスキャッシュを即時同期する。
    pub fn set_chan_cat_filter(&mut self, cat: Option<i64>) {
        if self.chan_cat_filter == cat {
            return;
        }
        self.chan_cat_filter = cat;
        self.rebuild_visible_channel_indices();
    }

    /// 指定チャンネルのローカルカテゴリを更新し、共有キャッシュ・可視インデックスを同期する。
    pub fn set_channel_category_local(&mut self, channel_id: &str, category_id: Option<i64>) {
        if let Some((idx, ch)) = self
            .channels
            .iter_mut()
            .enumerate()
            .find(|(_, c)| c.channel_id == channel_id)
        {
            ch.category_id = category_id;
            if let Some(disp) = self.channel_displays.get_mut(idx) {
                disp.channel = Rc::new(ch.clone());
            }
            self.rebuild_visible_channel_indices();
        }
    }

    /// 先頭ページ再取得を開始し、新世代 `(seq, filter, filter_key)` を返す。
    pub fn begin_reload(&mut self) -> (u64, FeedFilter, String) {
        self.load_seq = self.load_seq.wrapping_add(1);
        self.reloading = true;
        self.loading_more = false;
        self.snapshot_cache.begin_reload();
        (
            self.load_seq,
            self.build_filter(None),
            self.current_filter_key(),
        )
    }

    /// タブ外更新イベント・NG ルール変更・表示設定変更に伴い直近スナップショットキャッシュを無効化する。
    pub fn invalidate_snapshot_cache(&mut self) {
        self.snapshot_cache.invalidate();
    }

    /// `feed.show_shorts` が前回認識値と異なるときのみスナップショットキャッシュを無効化する。
    pub fn on_feed_show_shorts_changed(&mut self, enabled: bool) {
        self.snapshot_cache.on_show_shorts_changed(enabled);
    }

    /// `RecvError::Lagged` 等でイベントが欠落した際に `feed.show_shorts` 認識値をリセットし無効化する。
    pub fn reset_show_shorts_tracking_and_invalidate(&mut self) {
        self.snapshot_cache.reset_show_shorts_tracking();
        self.snapshot_cache.invalidate();
    }

    /// `/feed` 再入場時に直近スナップショットを即時描画（SWR）へ再利用できるか判定する。
    pub fn can_reuse_snapshot_on_enter(&self) -> bool {
        self.snapshot_cache
            .can_reuse(&self.items_filter_key, &self.current_filter_key())
    }

    /// `/feed` 遷移前の準備を行い、直近スナップショットを再利用できれば `true` を返す。
    /// 無効化済みまたはフィルタ不一致時は古い一覧の誤表示を防ぐため表示中一覧キャッシュを消去する。
    pub fn prepare_enter_feed(&mut self) -> bool {
        self.initialized = true;
        if self.can_reuse_snapshot_on_enter() {
            return true;
        }
        self.clear_items_state();
        false
    }

    pub fn set_pending_enter_notify(&mut self, seq: u64) {
        self.snapshot_cache.set_pending_enter_notify(seq);
    }

    pub fn take_pending_enter_notify_on_complete(&mut self, seq: u64) -> bool {
        self.snapshot_cache
            .take_pending_enter_notify_on_complete(seq, self.load_seq)
    }

    pub fn take_pending_enter_notify_on_timeout(&mut self, seq: u64) -> bool {
        self.snapshot_cache
            .take_pending_enter_notify_on_timeout(seq)
    }

    pub fn clear_pending_enter_notify(&mut self) {
        self.snapshot_cache.clear_pending_enter_notify();
    }

    /// 次ページ追記（「さらに読み込む」）を発火してよい状態か。
    /// 先頭再取得中やフィルタ条件と表示中一覧の不一致時は誤カーソル送信を防ぐため `false`。
    pub fn can_load_more(&self) -> bool {
        can_load_more_feed(
            self.feed_cursor.is_some(),
            self.loading_more,
            self.reloading,
            &self.current_filter_key(),
            &self.items_filter_key,
        )
    }

    /// 先頭ページ再取得の失敗完了を処理する。最新世代なら `reloading` を解除し `true` を返す。
    pub fn finish_reload_err(&mut self, seq: u64) -> bool {
        if seq != self.load_seq {
            return false;
        }
        self.reloading = false;
        true
    }

    /// チャンネル・カテゴリメタの世代を進めて返す。
    pub fn bump_meta_seq(&mut self) -> u64 {
        self.meta_seq = self.meta_seq.wrapping_add(1);
        self.meta_seq
    }

    /// チャンネル・カテゴリ一覧の再取得結果を反映する。旧世代なら破棄して `false`。
    pub fn apply_meta(
        &mut self,
        seq: u64,
        channels: Vec<Channel>,
        categories: Vec<Category>,
    ) -> bool {
        if seq != self.meta_seq {
            return false;
        }
        let old_filter_key = self.current_filter_key();
        reconcile_filter_channel_after_meta(&mut self.filter_channel, &channels);
        normalize_feed_category_filters(
            &mut self.filter_cat,
            &mut self.chan_cat_filter,
            &mut self.sub_category,
            &categories,
        );
        let new_filter_key = self.current_filter_key();
        if old_filter_key != new_filter_key {
            self.invalidate_snapshot_cache();
        }
        if old_filter_key == new_filter_key
            && self.channels == channels
            && self.categories == categories
        {
            return false;
        }
        self.channels = channels;
        self.categories = categories;
        self.rebuild_channel_cache();
        true
    }

    /// 先頭ページ再取得の結果を反映する。旧世代なら破棄して `FeedReloadApplyResult::Stale` を返す。
    pub fn apply_reload(
        &mut self,
        seq: u64,
        filter_key: String,
        res: Vec<FeedItem>,
    ) -> FeedReloadApplyResult {
        if seq != self.load_seq {
            return FeedReloadApplyResult::Stale;
        }
        self.reloading = false;
        self.snapshot_cache.finish_reload_ok();
        let same_filter = filter_key == self.items_filter_key;
        let merged = merge_feed_reload(FeedReloadParams {
            res,
            prev_items: &self.items,
            same_filter,
            prev_feed_cursor: self.feed_cursor.clone(),
            prev_feed_has_more: self.feed_has_more,
            prev_gap_boundary: self.gap_boundary.clone(),
            prev_deep_cursor: self.deep_cursor.clone(),
            prev_deep_has_more: self.deep_has_more,
            page_size: None,
        });
        if feed_reload_is_unchanged(
            same_filter,
            &self.items,
            &merged.items,
            self.feed_cursor.as_ref(),
            merged.feed_cursor.as_ref(),
            self.feed_has_more,
            merged.feed_has_more,
            self.gap_boundary.as_ref(),
            merged.gap_boundary.as_ref(),
            self.deep_cursor.as_ref(),
            merged.deep_cursor.as_ref(),
            self.deep_has_more,
            merged.deep_has_more,
        ) {
            return FeedReloadApplyResult::Unchanged;
        }
        self.items = merged.items;
        self.feed_cursor = merged.feed_cursor;
        self.feed_has_more = merged.feed_has_more;
        self.gap_boundary = merged.gap_boundary;
        self.deep_cursor = merged.deep_cursor;
        self.deep_has_more = merged.deep_has_more;
        self.items_filter_key = filter_key;
        self.prefetch_guard.clear();
        self.rebuild_display_rows();
        if !same_filter {
            self.list_scroll_handle = UniformListScrollHandle::new();
        }
        FeedReloadApplyResult::Applied { same_filter }
    }

    /// 次ページ追記（「さらに読み込む」）の結果を反映する。旧世代なら破棄して `false` を返す。
    pub fn apply_load_more(&mut self, seq: u64, res: Vec<FeedItem>) -> bool {
        if seq != self.load_seq {
            return false;
        }
        let merged = merge_feed_load_more(FeedLoadMoreParams {
            res,
            prev_items: &self.items,
            prev_feed_cursor: self.feed_cursor.clone(),
            gap_boundary: self.gap_boundary.clone(),
            deep_cursor: self.deep_cursor.clone(),
            deep_has_more: self.deep_has_more,
            page_size: None,
        });
        self.items = merged.items;
        self.feed_cursor = merged.feed_cursor;
        self.feed_has_more = merged.feed_has_more;
        self.gap_boundary = merged.gap_boundary;
        self.deep_cursor = merged.deep_cursor;
        self.deep_has_more = merged.deep_has_more;
        self.rebuild_display_rows();
        true
    }

    /// 指定動画を一覧上で既読化する（未読のみ表示中は除去）。
    /// 先頭再取得が飛行中の場合は、既読化前スナップショットの有効キャッシュ確定を防ぐ。
    pub fn mark_item_read_local(&mut self, video_id: &str) {
        self.snapshot_cache.on_local_read(self.reloading);
        self.items = mark_feed_item_read(&self.items, video_id, self.unread_only);
        self.rebuild_display_rows();
    }

    /// チャンネルブロック成功時に該当チャンネルの項目を一覧から即時除外し、
    /// ブロック前 WAL スナップショットの復活や欠損キャッシュ再利用を防ぐため無効化する。
    pub fn remove_channel_items(&mut self, channel_id: &str) {
        self.invalidate_snapshot_cache();
        self.items.retain(|x| x.channel_id != channel_id);
        self.rebuild_display_rows();
    }

    /// チャンネル別グループ表示トグルを切り替える。
    pub fn toggle_group_by_channel(&mut self) {
        self.group_by_channel = !self.group_by_channel;
        self.dropdown = None;
        self.prefetch_guard.clear();
        self.list_scroll_handle = UniformListScrollHandle::new();
        self.rebuild_display_rows();
    }

    /// チャンネル購読解除後にチャンネル一覧・絞り込み状態・一覧内キャッシュ項目を更新する。
    pub fn remove_unsubscribed_channel(&mut self, channel_id: &str) {
        self.channels.retain(|c| c.channel_id != channel_id);
        self.rebuild_channel_cache();
        if self
            .filter_channel
            .as_ref()
            .is_some_and(|c| c.channel_id == channel_id)
        {
            self.filter_channel = None;
        }
        self.remove_channel_items(channel_id);
    }

    /// チャンネル別フィードへ切り替える（カテゴリ解除＋未読のみ解除＋異サービス絞り込み解除）。
    pub fn select_channel_feed(&mut self, ch: Channel) {
        reconcile_service_on_channel_select(&mut self.filter_service, &ch.service);
        self.filter_channel = Some(ch);
        self.filter_cat = None;
        self.unread_only = false;
        self.dropdown = None;
    }

    /// サービス絞り込みを切り替える。選択中チャンネルが別サービスならチャンネル絞り込みも解除する。
    pub fn select_service_filter(&mut self, svc: FeedServiceFilter) -> bool {
        if !apply_service_filter_change(&mut self.filter_service, &mut self.filter_channel, svc) {
            return false;
        }
        self.dropdown = None;
        true
    }

    /// チャンネル絞り込みを解除する。
    pub fn clear_channel_feed(&mut self) {
        self.filter_channel = None;
        self.dropdown = None;
    }

    /// ドロップダウンを開閉する。同一種別が既に開いていれば閉じる。
    pub fn toggle_dropdown(
        &mut self,
        kind: FeedDropdownKind,
        anchor_x: f32,
        anchor_y: f32,
    ) -> bool {
        if self.dropdown.as_ref().is_some_and(|d| d.kind == kind) {
            self.dropdown = None;
            return false;
        }
        self.dropdown = Some(FeedDropdownState {
            kind,
            anchor_x,
            anchor_y,
        });
        true
    }

    /// ドロップダウンを閉じる。閉じた場合 `true`。
    pub fn close_dropdown(&mut self) -> bool {
        self.dropdown.take().is_some()
    }

    /// 現在の表示順（通常・グループ両モード共通の `display_rows` 順）で
    /// 動画行の `(display_row_index, FeedItem)` を返す（一覧ショートカット・スクロール追従用）。
    #[allow(dead_code)]
    pub fn display_order_items(&self) -> Vec<(usize, FeedItem)> {
        self.display_rows
            .iter()
            .enumerate()
            .filter_map(|(display_idx, row)| match row {
                FeedDisplayRow::Item { item_index } => self
                    .items
                    .get(*item_index)
                    .map(|it| (display_idx, it.clone())),
                FeedDisplayRow::ChannelHeader { .. } | FeedDisplayRow::LoadMore => None,
            })
            .collect()
    }

    /// テーマ・言語変更を `/feed` 内の入力欄へ反映する。
    pub fn sync_theme_and_lang(&self, theme: Theme, lang: Language, cx: &mut App) {
        let sub_ph = SharedString::new_static(t(lang, "feed.subscribe.placeholder"));
        let cat_ph = SharedString::new_static(t(lang, "feed.category.placeholder"));
        self.sub_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(sub_ph, cx);
        });
        self.new_cat_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(cat_ph, cx);
        });
    }

    /// テーマ変更のみを入力欄へ反映する。
    pub fn sync_theme(&self, theme: Theme, cx: &mut App) {
        self.sub_input
            .update(cx, |inp, cx| inp.set_theme(theme, cx));
        self.new_cat_input
            .update(cx, |inp, cx| inp.set_theme(theme, cx));
    }

    fn clear_items_state(&mut self) {
        self.items.clear();
        self.display_rows.clear();
        self.row_displays.clear();
        self.row_uid_by_video_id.clear();
        self.display_generation = self.display_generation.wrapping_add(1);
        self.feed_cursor = None;
        self.feed_has_more = false;
        self.gap_boundary = None;
        self.deep_cursor = None;
        self.deep_has_more = false;
        self.reloading = false;
        self.loading_more = false;
        self.items_filter_key.clear();
        self.prefetch_guard.clear();
        self.list_scroll_handle = UniformListScrollHandle::new();
    }

    /// M6 計測用に表示済みフィード一覧とスナップショットキャッシュをクリアして再読込可能な状態へ戻す。
    pub fn reset_for_m6_run(&mut self) {
        self.invalidate_snapshot_cache();
        self.clear_pending_enter_notify();
        self.clear_items_state();
    }

    /// `data_import` 後の全再同期向けに選択フィルタ・一覧・カーソルを初期化する。
    pub fn reset_for_import(&mut self) {
        reset_feed_filters_for_import(
            &mut self.filter_cat,
            &mut self.filter_service,
            &mut self.chan_cat_filter,
            &mut self.sub_category,
            &mut self.filter_channel,
            &mut self.dropdown,
        );
        self.rebuild_visible_channel_indices();
        self.snapshot_cache.reset_show_shorts_tracking();
        self.reset_for_m6_run();
    }
}

/// メタ再取得後に選択中チャンネルを追随させる。
/// 旧 `tw:l:<login>` が `tw:u:<id>` へ統合されて完全一致しない場合は、
/// 同一 Twitch `handle` の `tw:u:<id>` 行へ切り替える。
pub(super) fn reconcile_filter_channel_after_meta(
    filter_channel: &mut Option<Channel>,
    channels: &[Channel],
) {
    let Some(fc) = filter_channel.as_ref() else {
        return;
    };
    if let Some(updated) = channels.iter().find(|c| c.channel_id == fc.channel_id) {
        *filter_channel = Some(updated.clone());
    } else if let Some(login) = fc.channel_id.strip_prefix("tw:l:") {
        let login_lower = login.to_ascii_lowercase();
        *filter_channel = channels
            .iter()
            .find(|c| {
                c.channel_id.starts_with("tw:u:")
                    && c.service == "twitch"
                    && c.handle
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&login_lower))
            })
            .cloned();
    } else {
        *filter_channel = None;
    }
}

pub(super) fn reconcile_service_on_channel_select(
    filter_service: &mut FeedServiceFilter,
    channel_service: &str,
) {
    if filter_service
        .as_api_str()
        .is_some_and(|svc| !svc.eq_ignore_ascii_case(channel_service))
    {
        *filter_service = FeedServiceFilter::All;
    }
}

pub(super) fn apply_service_filter_change(
    filter_service: &mut FeedServiceFilter,
    filter_channel: &mut Option<Channel>,
    next: FeedServiceFilter,
) -> bool {
    if *filter_service == next {
        return false;
    }
    *filter_service = next;
    if let Some(api_svc) = next.as_api_str() {
        if filter_channel
            .as_ref()
            .is_some_and(|c| !c.service.eq_ignore_ascii_case(api_svc))
        {
            *filter_channel = None;
        }
    }
    true
}

pub(super) fn reset_feed_filters_for_import(
    filter_cat: &mut Option<i64>,
    filter_service: &mut FeedServiceFilter,
    chan_cat_filter: &mut Option<i64>,
    sub_category: &mut Option<i64>,
    filter_channel: &mut Option<Channel>,
    dropdown: &mut Option<FeedDropdownState>,
) {
    *filter_cat = None;
    *filter_service = FeedServiceFilter::All;
    *chan_cat_filter = None;
    *sub_category = None;
    *filter_channel = None;
    *dropdown = None;
}
