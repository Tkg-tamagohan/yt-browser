//! 購読フィード画面 `/feed` の純粋ロジック（`src/lib/feed-page-logic.ts`・`feed-settings.ts`・`ui-prefs.ts` 準拠）。
//!
//! - 全順序比較 `feed_item_compare`（ライブ中最優先 → `published_at` 降順 NULL 末尾 → `video_id` 昇順）
//! - 放送バッジ・時刻表示 `broadcast_display_of`
//! - 再取得結合 `merge_feed_reload`・次ページ追記 `merge_feed_load_more`
//! - 既読反映 `mark_feed_item_read`・チャンネル別グループ化 `group_feed_items_by_channel`
//! - 設定解釈 `on_off_enabled` / `off_disabled_enabled` / `player_navigate_on_play`

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use ytb_core::db::FEED_LIST_LIMIT;
#[cfg(test)]
use ytb_core::model::Channel;
use ytb_core::model::{FeedCursor, FeedItem};
use ytb_core::util::iso8601_ms;

/// 再生開始時に `/` へ遷移する設定キー（`src/lib/ui-prefs.ts` と同一）。
pub const SETTING_PLAYER_NAVIGATE_ON_PLAY: &str = "player.navigate_on_play";

/// サービス絞り込みフィルタの選択肢（`/feed`・`/library` 共通）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FeedServiceFilter {
    #[default]
    All,
    YouTube,
    Twitch,
}

impl FeedServiceFilter {
    pub const ALL: &'static [FeedServiceFilter] = &[
        FeedServiceFilter::All,
        FeedServiceFilter::YouTube,
        FeedServiceFilter::Twitch,
    ];

    pub const fn as_api_str(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::YouTube => Some("youtube"),
            Self::Twitch => Some("twitch"),
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::All => "feed.filters.serviceAll",
            Self::YouTube => "feed.filters.serviceYoutube",
            Self::Twitch => "feed.filters.serviceTwitch",
        }
    }
}

/// フィード種別フィルタの選択肢。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FeedKindFilter {
    #[default]
    All,
    Video,
    Short,
    Live,
    LiveNow,
    Upcoming,
}

impl FeedKindFilter {
    pub const ALL: &'static [FeedKindFilter] = &[
        FeedKindFilter::All,
        FeedKindFilter::Video,
        FeedKindFilter::Short,
        FeedKindFilter::Live,
        FeedKindFilter::LiveNow,
        FeedKindFilter::Upcoming,
    ];

    pub fn as_api_str(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Video => Some("video"),
            Self::Short => Some("short"),
            Self::Live => Some("live"),
            Self::LiveNow => Some("live_now"),
            Self::Upcoming => Some("upcoming"),
        }
    }

    pub fn value_str(self) -> &'static str {
        self.as_api_str().unwrap_or("")
    }

    #[allow(dead_code)]
    pub fn from_value_str(s: &str) -> Self {
        match s {
            "video" => Self::Video,
            "short" => Self::Short,
            "live" => Self::Live,
            "live_now" => Self::LiveNow,
            "upcoming" => Self::Upcoming,
            _ => Self::All,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::All => "feed.filters.all",
            Self::Video => "feed.filters.kindVideo",
            Self::Short => "feed.filters.kindShort",
            Self::Live => "feed.filters.kindLive",
            Self::LiveNow => "feed.filters.kindLiveNow",
            Self::Upcoming => "feed.filters.kindUpcoming",
        }
    }
}

/// on/off 系設定値の共有解釈（`feed-settings.ts` の `onOffEnabled` と同一）。
/// 明示的なオン系値（`on` / `true` / `1` / `yes`、前後空白・大小文字許容）のみ `true`。
#[cfg(test)]
pub fn on_off_enabled(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        )
    })
}

/// 既定オン系設定値の共有解釈（`feed-settings.ts` の `offDisabledEnabled` と同一）。
/// 未設定時は `true`、明示的なオフ系値（`off` / `false` / `0` / `no`、前後空白・大小文字許容）のみ `false`。
pub fn off_disabled_enabled(raw: Option<&str>) -> bool {
    raw.is_none_or(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "0" | "no"
        )
    })
}

/// `player.navigate_on_play` の保存値を解釈する（既定 `true`、明示的なオフ系値のみ `false`）。
pub fn player_navigate_on_play(raw: Option<&str>) -> bool {
    off_disabled_enabled(raw)
}

/// フィード項目がライブ配信中（`broadcast_state == "live"`）か。
pub fn is_feed_item_live(item: &FeedItem) -> bool {
    item.broadcast_state.as_deref() == Some("live")
}

/// フィード項目からページングカーソルを生成する。
pub fn feed_cursor_of(item: &FeedItem) -> FeedCursor {
    FeedCursor {
        published_at: item.published_at.clone(),
        video_id: item.video_id.clone(),
        is_live: is_feed_item_live(item),
    }
}

/// ソートキー `(is_live, published_at, video_id)` の全順序比較。
/// ライブ中最優先 → `published_at` 降順（`None` は末尾）→ `video_id` 昇順。
pub fn feed_sort_key_compare(
    a_live: bool,
    a_published: Option<&str>,
    a_video_id: &str,
    b_live: bool,
    b_published: Option<&str>,
    b_video_id: &str,
) -> Ordering {
    if a_live != b_live {
        return if a_live {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    match (a_published, b_published) {
        (None, None) => a_video_id.cmp(b_video_id),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(ap), Some(bp)) => bp.cmp(ap).then_with(|| a_video_id.cmp(b_video_id)),
    }
}

/// `FeedItem` 同士の全順序比較（`db/feed.rs` および `feed-page-logic.ts` と同一）。
pub fn feed_item_compare(a: &FeedItem, b: &FeedItem) -> Ordering {
    feed_sort_key_compare(
        is_feed_item_live(a),
        a.published_at.as_deref(),
        &a.video_id,
        is_feed_item_live(b),
        b.published_at.as_deref(),
        &b.video_id,
    )
}

/// `FeedCursor` 同士の全順序比較。
pub fn feed_cursor_compare(a: &FeedCursor, b: &FeedCursor) -> Ordering {
    feed_sort_key_compare(
        a.is_live,
        a.published_at.as_deref(),
        &a.video_id,
        b.is_live,
        b.published_at.as_deref(),
        &b.video_id,
    )
}

/// 項目が指定カーソルより後（古い側）に並ぶかを返す。
pub fn feed_item_sorts_after(item: &FeedItem, cursor: &FeedCursor) -> bool {
    feed_sort_key_compare(
        is_feed_item_live(item),
        item.published_at.as_deref(),
        &item.video_id,
        cursor.is_live,
        cursor.published_at.as_deref(),
        &cursor.video_id,
    ) == Ordering::Greater
}

/// 放送バッジ種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadcastBadge {
    Live,
    Upcoming,
}

/// フィード行の時刻表示種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadcastTimeKind {
    Started,
    Scheduled,
    ScheduledUnknown,
    Published,
    None,
}

/// フィード行の放送バッジと時刻表示の解決結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BroadcastDisplay {
    pub badge: Option<BroadcastBadge>,
    pub time_kind: BroadcastTimeKind,
    pub formatted_time: String,
}

/// Howard Hinnant のアルゴリズムで 1970-01-01 起点日数から `(year, month, day)` を求める。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn local_parts(ms: i64, offset_minutes: i32) -> (i64, u32, u32, i64, i64) {
    let local_sec = ms.div_euclid(1_000) + i64::from(offset_minutes) * 60;
    let days = local_sec.div_euclid(86_400);
    let secs_in_day = local_sec.rem_euclid(86_400);
    let hour = secs_in_day / 3_600;
    let minute = (secs_in_day % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute)
}

/// ライブ開始時刻・開始予定時刻（epoch ms）を整形する。
/// `None` や `<= 0` は空文字。当年は `M/D HH:MM`、異年は `YYYY/M/D HH:MM`。
pub fn fmt_broadcast_date_time(ms: Option<i64>, now_ms: i64, tz_offset_minutes: i32) -> String {
    let Some(ms) = ms.filter(|&v| v > 0) else {
        return String::new();
    };
    let (year, month, day, hour, minute) = local_parts(ms, tz_offset_minutes);
    let (now_year, _, _, _, _) = local_parts(now_ms, tz_offset_minutes);
    if year == now_year {
        format!("{month}/{day} {hour:02}:{minute:02}")
    } else {
        format!("{year}/{month}/{day} {hour:02}:{minute:02}")
    }
}

/// 公開日時（ISO 8601 または SQLite `"YYYY-MM-DD HH:MM:SS"`）をローカル表記へ整形する。
/// 解釈不能な非空文字列は生文字列をそのまま返す。
pub fn fmt_published_date_time(iso: Option<&str>, tz_offset_minutes: i32) -> String {
    let Some(raw) = iso.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match iso8601_ms(raw) {
        Some(ms) => {
            let (year, month, day, hour, minute) = local_parts(ms, tz_offset_minutes);
            format!("{year:04}/{month:02}/{day:02} {hour:02}:{minute:02}")
        }
        None => raw.to_string(),
    }
}

/// フィード行の放送バッジと時刻表示種別を決める純粋関数（FR-96）。
pub fn broadcast_display_of(
    item: &FeedItem,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> BroadcastDisplay {
    match item.broadcast_state.as_deref() {
        Some("live") => {
            let started =
                fmt_broadcast_date_time(item.broadcast_start_ms, now_ms, tz_offset_minutes);
            if !started.is_empty() {
                return BroadcastDisplay {
                    badge: Some(BroadcastBadge::Live),
                    time_kind: BroadcastTimeKind::Started,
                    formatted_time: started,
                };
            }
            let pub_str = fmt_published_date_time(item.published_at.as_deref(), tz_offset_minutes);
            if !pub_str.is_empty() {
                return BroadcastDisplay {
                    badge: Some(BroadcastBadge::Live),
                    time_kind: BroadcastTimeKind::Published,
                    formatted_time: pub_str,
                };
            }
            BroadcastDisplay {
                badge: Some(BroadcastBadge::Live),
                time_kind: BroadcastTimeKind::None,
                formatted_time: String::new(),
            }
        }
        Some("upcoming") => {
            let scheduled =
                fmt_broadcast_date_time(item.broadcast_start_ms, now_ms, tz_offset_minutes);
            if !scheduled.is_empty() {
                return BroadcastDisplay {
                    badge: Some(BroadcastBadge::Upcoming),
                    time_kind: BroadcastTimeKind::Scheduled,
                    formatted_time: scheduled,
                };
            }
            BroadcastDisplay {
                badge: Some(BroadcastBadge::Upcoming),
                time_kind: BroadcastTimeKind::ScheduledUnknown,
                formatted_time: String::new(),
            }
        }
        _ => {
            let pub_str = fmt_published_date_time(item.published_at.as_deref(), tz_offset_minutes);
            if !pub_str.is_empty() {
                BroadcastDisplay {
                    badge: None,
                    time_kind: BroadcastTimeKind::Published,
                    formatted_time: pub_str,
                }
            } else {
                BroadcastDisplay {
                    badge: None,
                    time_kind: BroadcastTimeKind::None,
                    formatted_time: String::new(),
                }
            }
        }
    }
}

/// 同一フィルタ判定用のキー文字列を生成する。
pub fn feed_filter_key(
    unread_only: bool,
    category_id: Option<i64>,
    kind: FeedKindFilter,
    channel_id: Option<&str>,
    service: FeedServiceFilter,
) -> String {
    let unread = if unread_only { "1" } else { "0" };
    let cat = category_id.map(|id| id.to_string()).unwrap_or_default();
    let ch = channel_id.unwrap_or("");
    let svc = service.as_api_str().unwrap_or("");
    format!("{unread}|{cat}|{}|{ch}|{svc}", kind.value_str())
}

/// 再取得 / 追記マージの結果。
#[derive(Debug, Clone)]
pub struct FeedMergeResult {
    pub items: Vec<FeedItem>,
    pub feed_cursor: Option<FeedCursor>,
    pub feed_has_more: bool,
    pub gap_boundary: Option<FeedCursor>,
    pub deep_cursor: Option<FeedCursor>,
    pub deep_has_more: bool,
}

/// `merge_feed_reload` の入力。
pub struct FeedReloadParams<'a> {
    pub res: Vec<FeedItem>,
    pub prev_items: &'a [FeedItem],
    pub same_filter: bool,
    pub prev_feed_cursor: Option<FeedCursor>,
    pub prev_feed_has_more: bool,
    pub prev_gap_boundary: Option<FeedCursor>,
    pub prev_deep_cursor: Option<FeedCursor>,
    pub prev_deep_has_more: bool,
    pub page_size: Option<usize>,
}

/// 再取得時に先頭ページと保持済み過去ページを結合し、重複排除・全順序再ソートを行う（FR-25・FR-96）。
pub fn merge_feed_reload(params: FeedReloadParams<'_>) -> FeedMergeResult {
    let page_size = params.page_size.unwrap_or(FEED_LIST_LIMIT);
    let last_cursor = params.res.last().map(feed_cursor_of);
    let tail: Vec<FeedItem> = match &last_cursor {
        Some(lc) if params.res.len() >= page_size && params.same_filter => params
            .prev_items
            .iter()
            .filter(|i| feed_item_sorts_after(i, lc))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };

    let (gap_boundary, deep_cursor, deep_has_more) = if let Some(head) = tail.first() {
        let (dc, dhm) = if params.prev_gap_boundary.is_none() {
            (params.prev_feed_cursor, params.prev_feed_has_more)
        } else {
            (params.prev_deep_cursor, params.prev_deep_has_more)
        };
        (Some(feed_cursor_of(head)), dc, dhm)
    } else {
        (None, None, false)
    };

    let feed_has_more = params.res.len() >= page_size;
    let seen: HashSet<String> = params.res.iter().map(|i| i.video_id.clone()).collect();
    let mut items = params.res;
    for item in tail {
        if !seen.contains(&item.video_id) {
            items.push(item);
        }
    }
    items.sort_by(feed_item_compare);

    FeedMergeResult {
        items,
        feed_cursor: last_cursor,
        feed_has_more,
        gap_boundary,
        deep_cursor,
        deep_has_more,
    }
}

/// `merge_feed_load_more` の入力。
pub struct FeedLoadMoreParams<'a> {
    pub res: Vec<FeedItem>,
    pub prev_items: &'a [FeedItem],
    pub prev_feed_cursor: Option<FeedCursor>,
    pub gap_boundary: Option<FeedCursor>,
    pub deep_cursor: Option<FeedCursor>,
    pub deep_has_more: bool,
    pub page_size: Option<usize>,
}

/// 追記（「さらに読み込む」）時に状態遷移由来の重複を除外して再ソートし、
/// `gap_boundary` / `deep_cursor` を更新する（FR-25・FR-96）。
pub fn merge_feed_load_more(params: FeedLoadMoreParams<'_>) -> FeedMergeResult {
    let page_size = params.page_size.unwrap_or(FEED_LIST_LIMIT);
    let res_len = params.res.len();
    let last_cursor = params.res.last().map(feed_cursor_of);

    let incoming_ids: HashSet<String> = params.res.iter().map(|i| i.video_id.clone()).collect();
    let mut items: Vec<FeedItem> = params
        .prev_items
        .iter()
        .filter(|i| !incoming_ids.contains(&i.video_id))
        .cloned()
        .collect();
    items.extend(params.res);
    items.sort_by(feed_item_compare);

    if let (Some(lc), Some(gb)) = (&last_cursor, &params.gap_boundary) {
        if feed_cursor_compare(lc, gb) != Ordering::Less {
            return FeedMergeResult {
                items,
                feed_cursor: params.deep_cursor.or(last_cursor),
                feed_has_more: params.deep_has_more,
                gap_boundary: None,
                deep_cursor: None,
                deep_has_more: false,
            };
        }
    }

    let feed_has_more = res_len >= page_size;
    FeedMergeResult {
        items,
        feed_cursor: last_cursor.or(params.prev_feed_cursor),
        feed_has_more,
        gap_boundary: if feed_has_more {
            params.gap_boundary
        } else {
            None
        },
        deep_cursor: if feed_has_more {
            params.deep_cursor
        } else {
            None
        },
        deep_has_more: feed_has_more && params.deep_has_more,
    }
}

/// 指定動画を一覧上で既読化し、未読のみ表示中なら一覧から取り除く（FR-20・FR-92）。
pub fn mark_feed_item_read(items: &[FeedItem], video_id: &str, unread_only: bool) -> Vec<FeedItem> {
    if unread_only {
        return items
            .iter()
            .filter(|i| i.video_id != video_id)
            .cloned()
            .collect();
    }
    items
        .iter()
        .map(|i| {
            let mut copy = i.clone();
            if copy.video_id == video_id {
                copy.is_read = true;
            }
            copy
        })
        .collect()
}

/// チャンネル別グループ表示の 1 セクション。
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct ChannelGroup {
    pub channel_id: String,
    pub title: String,
    pub entries: Vec<FeedItem>,
}

/// チャンネル別表示用のグルーピング。初出順を維持し、各グループ内は一覧順そのままにする。
/// `channel_title` が欠落しているときは `channel_id` へフォールバックする。
#[cfg(test)]
pub fn group_feed_items_by_channel(items: &[FeedItem]) -> Vec<ChannelGroup> {
    let mut index_by_channel: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<ChannelGroup> = Vec::new();
    for item in items {
        if let Some(&idx) = index_by_channel.get(item.channel_id.as_str()) {
            groups[idx].entries.push(item.clone());
        } else {
            let idx = groups.len();
            index_by_channel.insert(item.channel_id.as_str(), idx);
            groups.push(ChannelGroup {
                channel_id: item.channel_id.clone(),
                title: item
                    .channel_title
                    .clone()
                    .unwrap_or_else(|| item.channel_id.clone()),
                entries: vec![item.clone()],
            });
        }
    }
    groups
}

/// チャンネルのカテゴリ ID が現在のカテゴリ絞込条件（`None`=すべて / `Some(0)`=未分類 / `Some(id)`）に一致するか。
pub fn channel_matches_category_filter(
    channel_category: Option<i64>,
    filter_cat: Option<i64>,
) -> bool {
    match filter_cat {
        None => true,
        Some(0) => channel_category.is_none(),
        Some(id) => channel_category == Some(id),
    }
}

/// 表示中項目が 0 件でも `feed_has_more` が真なら空状態下に「さらに読み込む」ボタンを表示するか。
pub fn should_show_empty_load_more(item_count: usize, feed_has_more: bool) -> bool {
    item_count == 0 && feed_has_more
}

/// 登録チャンネル一覧の表示用カテゴリ絞込（`None`=すべて / `Some(0)`=未分類 / `Some(id)`=指定カテゴリ）。
#[cfg(test)]
pub fn filter_channels_by_category(
    channels: &[Channel],
    chan_cat_filter: Option<i64>,
) -> Vec<&Channel> {
    match chan_cat_filter {
        None => channels.iter().collect(),
        Some(0) => channels
            .iter()
            .filter(|c| c.category_id.is_none())
            .collect(),
        Some(id) => channels
            .iter()
            .filter(|c| c.category_id == Some(id))
            .collect(),
    }
}

/// フィード仮想リストの 1 表示行（通常モード・チャンネル別グループモード共用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedDisplayRow {
    ChannelHeader {
        channel_id: String,
        title: String,
        count: usize,
    },
    Item {
        item_index: usize,
    },
    LoadMore,
}

/// 現在の表示モード（フラット / チャンネル別グループ）と `has_more` から仮想リスト用の表示行配列を構築する。
pub fn build_feed_display_rows(
    items: &[FeedItem],
    group_by_channel: bool,
    has_more: bool,
) -> Vec<FeedDisplayRow> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut rows = if !group_by_channel {
        (0..items.len())
            .map(|item_index| FeedDisplayRow::Item { item_index })
            .collect::<Vec<_>>()
    } else {
        let mut index_by_channel: HashMap<&str, usize> = HashMap::new();
        let mut groups: Vec<(String, String, Vec<usize>)> = Vec::new();
        for (idx, item) in items.iter().enumerate() {
            if let Some(&g_idx) = index_by_channel.get(item.channel_id.as_str()) {
                groups[g_idx].2.push(idx);
            } else {
                let g_idx = groups.len();
                index_by_channel.insert(item.channel_id.as_str(), g_idx);
                groups.push((
                    item.channel_id.clone(),
                    item.channel_title
                        .clone()
                        .unwrap_or_else(|| item.channel_id.clone()),
                    vec![idx],
                ));
            }
        }
        let mut out = Vec::with_capacity(items.len() + groups.len() + usize::from(has_more));
        for (channel_id, title, indices) in groups {
            out.push(FeedDisplayRow::ChannelHeader {
                channel_id,
                title,
                count: indices.len(),
            });
            for item_index in indices {
                out.push(FeedDisplayRow::Item { item_index });
            }
        }
        out
    };
    if has_more {
        rows.push(FeedDisplayRow::LoadMore);
    }
    rows
}

/// 次ページ追記（「さらに読み込む」）を発火してよいか判定する。
/// 再取得進行中や、現在フィルタと表示済み一覧のフィルタキー不一致時は旧カーソル混入を防ぐため `false`。
pub fn can_load_more_feed(
    has_cursor: bool,
    loading_more: bool,
    reloading: bool,
    current_filter_key: &str,
    items_filter_key: &str,
) -> bool {
    has_cursor && !loading_more && !reloading && current_filter_key == items_filter_key
}

/// 大量フィード（500 件以上）で `ImageCache`（LRU 上限 256 件）を溢れさせないための
/// 可視ウィンドウ周辺のサムネイル先読み範囲（最大 `max_count` 件）を計算する。
#[cfg(test)]
pub fn feed_prefetch_window(
    total: usize,
    anchor_index: usize,
    max_count: usize,
) -> std::ops::Range<usize> {
    if total == 0 || max_count == 0 {
        return 0..0;
    }
    let anchor = anchor_index.min(total - 1);
    let back = (max_count / 4).min(anchor);
    let start = anchor - back;
    let end = (start + max_count).min(total);
    let start = end.saturating_sub(max_count);
    start..end
}

/// 可視行数が未計測の初期先読み・タブ復帰時に用いる既定の可視行数。
pub const DEFAULT_PREFETCH_VISIBLE_COUNT: usize = 8;

/// 実可視行数 `visible_count` を考慮したサムネイル先読みウィンドウ `[start, end)` を計算する。
///
/// `total > 0 && max_count > 0` のとき、`start <= anchor < vis_end <= end` を必ず満たし、
/// 実可視範囲 `[anchor, (anchor + visible_count.max(1)).min(total))` の全行が
/// ウィンドウから脱落しないことを保証する。
pub fn prefetch_window_for_visible(
    total: usize,
    anchor_index: usize,
    visible_count: usize,
    max_count: usize,
) -> std::ops::Range<usize> {
    if total == 0 || max_count == 0 {
        return 0..0;
    }
    let anchor = anchor_index.min(total - 1);
    let vis_end = anchor.saturating_add(visible_count.max(1)).min(total);
    let vis_len = vis_end - anchor;
    let effective_max = max_count.max(vis_len).min(total);
    let spare = effective_max - vis_len;
    let back = (effective_max / 4).min(spare).min(anchor);
    let start = anchor - back;
    let end = start.saturating_add(effective_max).min(total);
    let start = end.saturating_sub(effective_max);
    start..end
}

/// 実可視帯を最優先し、残りを前方・後方へ交互に広げる先読み順序を返す。
///
/// 対象ウィンドウ `[start, end)` は [`prefetch_window_for_visible`] と完全一致させ、
/// 先頭に実可視帯 `anchor .. (anchor.saturating_add(visible_count.max(1))).min(end)`
/// （`anchor = anchor_index.min(total - 1)`）、続いて `vis_end, anchor - 1, vis_end + 1, anchor - 2, ...`
/// の交互順で `[start, end)` の全インデックスを重複なく列挙する。
pub fn ordered_prefetch_indices(
    total: usize,
    anchor_index: usize,
    visible_count: usize,
    max_count: usize,
) -> Vec<usize> {
    let window = prefetch_window_for_visible(total, anchor_index, visible_count, max_count);
    if window.is_empty() {
        return Vec::new();
    }
    let anchor = anchor_index.min(total - 1);
    let visible_end = anchor.saturating_add(visible_count.max(1)).min(window.end);
    let mut out = Vec::with_capacity(window.len());
    out.extend(anchor..visible_end);
    let mut fwd = visible_end;
    let mut bwd = anchor;
    while fwd < window.end || bwd > window.start {
        if fwd < window.end {
            out.push(fwd);
            fwd += 1;
        }
        if bwd > window.start {
            bwd -= 1;
            out.push(bwd);
        }
    }
    out
}

/// 仮想リスト先読みの発火判定・記録を担う純粋ガード。
///
/// 先頭バケットの変化、または前回先読みウィンドウが現在の実可視範囲を包含しなくなったときに
/// 再発火を許可する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrefetchGuard {
    last_bucket: Option<usize>,
    covered_start: usize,
    covered_end: usize,
}

impl PrefetchGuard {
    /// 現在の可視範囲に対して先読みを発火すべきか判定する。
    pub fn should_prefetch(
        &self,
        visible_range: std::ops::Range<usize>,
        bucket_size: usize,
    ) -> bool {
        if visible_range.is_empty() {
            return false;
        }
        let bucket = visible_range.start / bucket_size.max(1);
        self.last_bucket != Some(bucket)
            || visible_range.start < self.covered_start
            || visible_range.end > self.covered_end
    }

    /// 予約した先読みの可視範囲とカバー済みウィンドウを記録する。
    pub fn record(
        &mut self,
        visible_range: std::ops::Range<usize>,
        bucket_size: usize,
        covered: std::ops::Range<usize>,
    ) {
        self.last_bucket = Some(visible_range.start / bucket_size.max(1));
        self.covered_start = covered.start;
        self.covered_end = covered.end;
    }

    /// ガード状態を初期化する。
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// 最後に記録した先頭バケット番号を返す。
    #[cfg(test)]
    pub fn last_bucket(&self) -> Option<usize> {
        self.last_bucket
    }

    /// 最後に記録した先読みカバー範囲を返す。
    #[cfg(test)]
    pub fn covered_range(&self) -> std::ops::Range<usize> {
        self.covered_start..self.covered_end
    }
}

/// チャンネル別のカテゴリ変更要求を直列化し、飛行中の後続要求を最新値 1 件へ集約して追い送りする。
#[derive(Debug, Default)]
pub struct ChannelCategoryQueue {
    in_flight: HashSet<String>,
    pending: HashMap<String, Option<i64>>,
}

impl ChannelCategoryQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 変更要求を登録する。即時開始すべき場合は `true`、飛行中の追い送り予約として保留した場合は `false` を返す。
    pub fn enqueue(&mut self, channel_id: &str, category_id: Option<i64>) -> bool {
        if self.in_flight.contains(channel_id) {
            self.pending.insert(channel_id.to_string(), category_id);
            false
        } else {
            self.in_flight.insert(channel_id.to_string());
            true
        }
    }

    /// 飛行中リクエスト完了時に呼び出し、保留中の最新値があれば `Some(next_category_id)` を返す（飛行中継続）。
    /// 保留がない場合は飛行中状態を解除して `None` を返す。
    pub fn finish_and_take_next(&mut self, channel_id: &str) -> Option<Option<i64>> {
        if let Some(next_category_id) = self.pending.remove(channel_id) {
            Some(next_category_id)
        } else {
            self.in_flight.remove(channel_id);
            None
        }
    }

    /// 対象チャンネルのカテゴリ変更が飛行中または追い送り待ちか返す。
    #[cfg(test)]
    pub fn is_busy(&self, channel_id: &str) -> bool {
        self.in_flight.contains(channel_id) || self.pending.contains_key(channel_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        video_id: &str,
        published_at: Option<&str>,
        broadcast_state: Option<&str>,
        broadcast_start_ms: Option<i64>,
    ) -> FeedItem {
        FeedItem {
            video_id: video_id.to_string(),
            channel_id: "UCch001".to_string(),
            channel_title: Some("Ch 1".to_string()),
            title: format!("Title {video_id}"),
            thumbnail_url: None,
            published_at: published_at.map(str::to_string),
            kind: "video".to_string(),
            is_read: false,
            broadcast_state: broadcast_state.map(str::to_string),
            broadcast_start_ms,
            description: None,
        }
    }

    fn item_with_channel(
        video_id: &str,
        channel_id: &str,
        channel_title: Option<&str>,
        is_read: bool,
    ) -> FeedItem {
        FeedItem {
            video_id: video_id.to_string(),
            channel_id: channel_id.to_string(),
            channel_title: channel_title.map(str::to_string),
            title: format!("Title {video_id}"),
            thumbnail_url: None,
            published_at: Some("2026-12-01T10:00:00+00:00".to_string()),
            kind: "video".to_string(),
            is_read,
            broadcast_state: None,
            broadcast_start_ms: None,
            description: None,
        }
    }

    /// FD-01: `feed_item_compare` はライブ中最優先 → `published_at` 降順 NULL 末尾 → `video_id` 昇順の全順序。
    #[test]
    fn fd_01_feed_item_compare_and_sorts_after() {
        let mut items = [
            item("vidNullB001", None, None, None),
            item("vidOld00001", Some("2026-11-01T00:00:00+00:00"), None, None),
            item("vidNullA001", None, None, None),
            item("vidSameB001", Some("2026-12-01T00:00:00+00:00"), None, None),
            item("vidSameA001", Some("2026-12-01T00:00:00+00:00"), None, None),
            item(
                "vidLiveOld1",
                Some("2026-10-01T00:00:00+00:00"),
                Some("live"),
                None,
            ),
            item(
                "vidLiveNew1",
                Some("2026-12-05T00:00:00+00:00"),
                Some("live"),
                None,
            ),
            item("vidLiveNull", None, Some("live"), None),
        ];
        items.sort_by(feed_item_compare);
        let ids: Vec<&str> = items.iter().map(|i| i.video_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "vidLiveNew1",
                "vidLiveOld1",
                "vidLiveNull",
                "vidSameA001",
                "vidSameB001",
                "vidOld00001",
                "vidNullA001",
                "vidNullB001",
            ]
        );

        let cur = feed_cursor_of(&items[3]); // vidSameA001 (non-live, 2026-12-01)
        assert!(!feed_item_sorts_after(&items[0], &cur));
        assert!(!feed_item_sorts_after(&items[3], &cur));
        assert!(feed_item_sorts_after(&items[4], &cur)); // vidSameB001 > vidSameA001
        assert!(feed_item_sorts_after(&items[5], &cur)); // older published_at
        assert!(feed_item_sorts_after(&items[6], &cur)); // NULL published_at
    }

    /// FD-02: `broadcast_display_of` はライブ開始時刻・フォールバック公開日時・予定時刻・予定未定・通常公開日時を出し分ける。
    #[test]
    fn fd_02_broadcast_display_variants() {
        // now: 2026-12-06T00:00:00Z (JST 2026/12/06 09:00)
        let now_ms = iso8601_ms("2026-12-06T00:00:00Z").unwrap();
        let same_year_ms = iso8601_ms("2026-12-05T15:30:00Z").unwrap(); // JST 2026/12/06 00:30
        let next_year_ms = iso8601_ms("2027-01-01T00:00:00Z").unwrap(); // JST 2027/01/01 09:00

        // live + valid start_ms (当年)
        let d_live = broadcast_display_of(
            &item(
                "v1",
                Some("2026-12-05T00:00:00Z"),
                Some("live"),
                Some(same_year_ms),
            ),
            now_ms,
            540,
        );
        assert_eq!(d_live.badge, Some(BroadcastBadge::Live));
        assert_eq!(d_live.time_kind, BroadcastTimeKind::Started);
        assert_eq!(d_live.formatted_time, "12/6 00:30");

        // live + missing/invalid start_ms -> published_at へフォールバック
        let d_live_pub = broadcast_display_of(
            &item("v2", Some("2026-12-05 15:30:00"), Some("live"), Some(0)),
            now_ms,
            540,
        );
        assert_eq!(d_live_pub.badge, Some(BroadcastBadge::Live));
        assert_eq!(d_live_pub.time_kind, BroadcastTimeKind::Published);
        assert_eq!(d_live_pub.formatted_time, "2026/12/06 00:30");

        // live + no start_ms & no published_at
        let d_live_none = broadcast_display_of(&item("v3", None, Some("live"), None), now_ms, 540);
        assert_eq!(d_live_none.badge, Some(BroadcastBadge::Live));
        assert_eq!(d_live_none.time_kind, BroadcastTimeKind::None);
        assert!(d_live_none.formatted_time.is_empty());

        // upcoming + 異年
        let d_up = broadcast_display_of(
            &item("v4", None, Some("upcoming"), Some(next_year_ms)),
            now_ms,
            540,
        );
        assert_eq!(d_up.badge, Some(BroadcastBadge::Upcoming));
        assert_eq!(d_up.time_kind, BroadcastTimeKind::Scheduled);
        assert_eq!(d_up.formatted_time, "2027/1/1 09:00");

        // upcoming + 時刻未定
        let d_up_unk = broadcast_display_of(&item("v5", None, Some("upcoming"), None), now_ms, 540);
        assert_eq!(d_up_unk.badge, Some(BroadcastBadge::Upcoming));
        assert_eq!(d_up_unk.time_kind, BroadcastTimeKind::ScheduledUnknown);
        assert!(d_up_unk.formatted_time.is_empty());

        // 通常動画 + 解釈不能文字列は生返し
        let d_raw = broadcast_display_of(&item("v6", Some("not-a-date"), None, None), now_ms, 540);
        assert_eq!(d_raw.badge, None);
        assert_eq!(d_raw.time_kind, BroadcastTimeKind::Published);
        assert_eq!(d_raw.formatted_time, "not-a-date");
    }

    /// FD-03: `merge_feed_reload` は同一フィルタ再取得時に過去ページを保持し `gap_boundary` / `deep_cursor` を設定する。
    /// フィルタ変更時（`same_filter = false`）は過去ページを破棄する。
    #[test]
    fn fd_03_merge_feed_reload_preserves_tail_and_resets_on_filter_change() {
        let p1 = item("v01", Some("2026-12-05T00:00:00Z"), None, None);
        let p2 = item("v02", Some("2026-12-04T00:00:00Z"), None, None);
        let p3 = item("v03", Some("2026-12-03T00:00:00Z"), None, None);
        let p4 = item("v04", Some("2026-12-02T00:00:00Z"), None, None);
        let new0 = item("v00", Some("2026-12-06T00:00:00Z"), None, None);

        // 先頭ページ再取得（page_size=2）で new0, p1 が返り、prev=[p1,p2,p3,p4] のうち p2,p3,p4 が tail として残る
        let prev_cursor = Some(feed_cursor_of(&p4));
        let merged = merge_feed_reload(FeedReloadParams {
            res: vec![new0.clone(), p1.clone()],
            prev_items: &[p1.clone(), p2.clone(), p3.clone(), p4.clone()],
            same_filter: true,
            prev_feed_cursor: prev_cursor.clone(),
            prev_feed_has_more: true,
            prev_gap_boundary: None,
            prev_deep_cursor: None,
            prev_deep_has_more: false,
            page_size: Some(2),
        });
        assert_eq!(
            merged
                .items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["v00", "v01", "v02", "v03", "v04"]
        );
        assert!(merged.feed_has_more);
        assert_eq!(
            merged.feed_cursor.as_ref().map(|c| c.video_id.as_str()),
            Some("v01")
        );
        assert_eq!(
            merged.gap_boundary.as_ref().map(|c| c.video_id.as_str()),
            Some("v02")
        );
        assert_eq!(
            merged.deep_cursor.as_ref().map(|c| c.video_id.as_str()),
            Some("v04")
        );
        assert!(merged.deep_has_more);

        // フィルタ切替時は tail を破棄し gap もクリア
        let changed = merge_feed_reload(FeedReloadParams {
            res: vec![new0, p1.clone()],
            prev_items: &[p1, p2, p3, p4],
            same_filter: false,
            prev_feed_cursor: prev_cursor,
            prev_feed_has_more: true,
            prev_gap_boundary: merged.gap_boundary,
            prev_deep_cursor: merged.deep_cursor,
            prev_deep_has_more: true,
            page_size: Some(2),
        });
        assert_eq!(changed.items.len(), 2);
        assert!(changed.gap_boundary.is_none());
        assert!(changed.deep_cursor.is_none());
        assert!(!changed.deep_has_more);
    }

    /// FD-04: `merge_feed_load_more` は重複除去・再ソートと `gap_boundary` 到達時の `deep_cursor` 復帰を行う。
    #[test]
    fn fd_04_merge_feed_load_more_dedup_and_gap_recovery() {
        let v00 = item("v00", Some("2026-12-06T00:00:00Z"), None, None);
        let v01 = item("v01", Some("2026-12-05T00:00:00Z"), None, None);
        let v02_old = item("v02", Some("2026-12-04T00:00:00Z"), None, None);
        let v02_live = item("v02", Some("2026-12-04T00:00:00Z"), Some("live"), None);
        let v03 = item("v03", Some("2026-12-03T00:00:00Z"), None, None);
        let v04 = item("v04", Some("2026-12-02T00:00:00Z"), None, None);

        // gap_boundary = v03, deep_cursor = v04, deep_has_more = true の状態で
        // 追記応答に v02（live 化）と v03 が返った場合、重複を置換し gap 到達で deep_cursor へ復帰
        let merged = merge_feed_load_more(FeedLoadMoreParams {
            res: vec![v02_live, v03.clone()],
            prev_items: &[v00, v01.clone(), v02_old, v03.clone(), v04.clone()],
            prev_feed_cursor: Some(feed_cursor_of(&v01)),
            gap_boundary: Some(feed_cursor_of(&v03)),
            deep_cursor: Some(feed_cursor_of(&v04)),
            deep_has_more: true,
            page_size: Some(2),
        });
        // v02 は live になったので最先頭へ移動し重複はない
        assert_eq!(
            merged
                .items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["v02", "v00", "v01", "v03", "v04"]
        );
        assert_eq!(
            merged.feed_cursor.as_ref().map(|c| c.video_id.as_str()),
            Some("v04")
        );
        assert!(merged.feed_has_more);
        assert!(merged.gap_boundary.is_none());
        assert!(merged.deep_cursor.is_none());
        assert!(!merged.deep_has_more);
    }

    /// FD-05: `mark_feed_item_read` は未読のみ表示時に除去、それ以外は既読フラグを更新する。
    #[test]
    fn fd_05_mark_feed_item_read_modes() {
        let items = vec![
            item_with_channel("v1", "UC1", Some("CH1"), false),
            item_with_channel("v2", "UC1", Some("CH1"), false),
        ];

        let unread_res = mark_feed_item_read(&items, "v1", true);
        assert_eq!(unread_res.len(), 1);
        assert_eq!(unread_res[0].video_id, "v2");

        let all_res = mark_feed_item_read(&items, "v1", false);
        assert_eq!(all_res.len(), 2);
        assert!(all_res[0].is_read);
        assert!(!all_res[1].is_read);
    }

    /// FD-06: `group_feed_items_by_channel` は初出順を保持し、`channel_title` 欠落時に `channel_id` へフォールバックする。
    #[test]
    fn fd_06_group_feed_items_by_channel_order_and_fallback() {
        let items = vec![
            item_with_channel("v1", "UC_B", Some("Beta"), false),
            item_with_channel("v2", "UC_A", None, false),
            item_with_channel("v3", "UC_B", Some("Beta"), true),
            item_with_channel("v4", "UC_A", Some("AlphaLater"), false),
        ];
        let groups = group_feed_items_by_channel(&items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].channel_id, "UC_B");
        assert_eq!(groups[0].title, "Beta");
        assert_eq!(
            groups[0]
                .entries
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["v1", "v3"]
        );
        assert_eq!(groups[1].channel_id, "UC_A");
        assert_eq!(groups[1].title, "UC_A");
        assert_eq!(
            groups[1]
                .entries
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["v2", "v4"]
        );
    }

    /// FD-07: `on_off_enabled`・`off_disabled_enabled`・`player_navigate_on_play` の解釈。
    #[test]
    fn fd_07_setting_interpreters() {
        for v in ["on", "ON", " true ", "1", "Yes"] {
            assert!(on_off_enabled(Some(v)));
        }
        assert!(!on_off_enabled(None));
        for v in ["", "off", "false", "0", "no", "unknown"] {
            assert!(!on_off_enabled(Some(v)));
        }

        assert!(off_disabled_enabled(None));
        assert!(player_navigate_on_play(None));
        for v in ["on", "true", "1", "yes", "", "anything"] {
            assert!(off_disabled_enabled(Some(v)));
            assert!(player_navigate_on_play(Some(v)));
        }
        for v in ["off", "OFF", " false ", "0", "No"] {
            assert!(!off_disabled_enabled(Some(v)));
            assert!(!player_navigate_on_play(Some(v)));
        }
    }

    /// FD-08: チャンネル一覧の表示用カテゴリ絞込（すべて / 未分類 / 指定カテゴリ）と先読みウィンドウ有界性。
    #[test]
    fn fd_08_channel_filter_and_prefetch_window() {
        let ch = |id: &str, cat: Option<i64>| Channel {
            channel_id: id.to_string(),
            title: id.to_string(),
            thumbnail_url: None,
            category_id: cat,
            subscribed_at: String::new(),
            last_polled_at: None,
            service: "youtube".to_string(),
            handle: None,
        };
        let channels = vec![ch("c1", None), ch("c2", Some(10)), ch("c3", Some(20))];
        assert_eq!(filter_channels_by_category(&channels, None).len(), 3);
        assert_eq!(
            filter_channels_by_category(&channels, Some(0))
                .iter()
                .map(|c| c.channel_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1"]
        );
        assert_eq!(
            filter_channels_by_category(&channels, Some(10))
                .iter()
                .map(|c| c.channel_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c2"]
        );

        // 500 件一覧でも先読みは有界ウィンドウ内に収まる
        assert_eq!(feed_prefetch_window(500, 0, 40), 0..40);
        assert_eq!(feed_prefetch_window(500, 100, 40), 90..130);
        assert_eq!(feed_prefetch_window(500, 495, 40), 460..500);
        assert_eq!(feed_prefetch_window(10, 5, 40), 0..10);
        assert_eq!(feed_prefetch_window(0, 0, 40), 0..0);
    }

    /// FD-09: `build_feed_display_rows` が通常・グループ両モードで仮想リスト行と末尾 LoadMore を正しく構築する。
    #[test]
    fn fd_09_build_feed_display_rows_flat_and_grouped() {
        let items = vec![
            item_with_channel("v1", "UC_B", Some("Beta"), false),
            item_with_channel("v2", "UC_A", None, false),
            item_with_channel("v3", "UC_B", Some("Beta"), true),
        ];

        assert!(build_feed_display_rows(&[], false, true).is_empty());

        let flat = build_feed_display_rows(&items, false, true);
        assert_eq!(
            flat,
            vec![
                FeedDisplayRow::Item { item_index: 0 },
                FeedDisplayRow::Item { item_index: 1 },
                FeedDisplayRow::Item { item_index: 2 },
                FeedDisplayRow::LoadMore,
            ]
        );

        let grouped = build_feed_display_rows(&items, true, false);
        assert_eq!(
            grouped,
            vec![
                FeedDisplayRow::ChannelHeader {
                    channel_id: "UC_B".into(),
                    title: "Beta".into(),
                    count: 2,
                },
                FeedDisplayRow::Item { item_index: 0 },
                FeedDisplayRow::Item { item_index: 2 },
                FeedDisplayRow::ChannelHeader {
                    channel_id: "UC_A".into(),
                    title: "UC_A".into(),
                    count: 1,
                },
                FeedDisplayRow::Item { item_index: 1 },
            ]
        );
    }

    /// FD-10: `can_load_more_feed` は再取得中・追記中・カーソル不在・フィルタ切替直後の不一致時に false を返す。
    #[test]
    fn fd_10_can_load_more_feed_guards_reload_and_filter_mismatch() {
        let key_a = feed_filter_key(
            true,
            None,
            FeedKindFilter::All,
            None,
            FeedServiceFilter::All,
        );
        let key_b = feed_filter_key(
            false,
            None,
            FeedKindFilter::All,
            None,
            FeedServiceFilter::All,
        );
        let key_tw = feed_filter_key(
            true,
            None,
            FeedKindFilter::All,
            None,
            FeedServiceFilter::Twitch,
        );
        assert_ne!(key_a, key_tw);
        assert!(can_load_more_feed(true, false, false, &key_a, &key_a));
        assert!(!can_load_more_feed(false, false, false, &key_a, &key_a));
        assert!(!can_load_more_feed(true, true, false, &key_a, &key_a));
        assert!(!can_load_more_feed(true, false, true, &key_a, &key_a));
        assert!(!can_load_more_feed(true, false, false, &key_b, &key_a));
    }

    /// FD-11: カテゴリ絞込一致判定と、購読解除・カテゴリ変更に伴う対象チャンネル除外後の 500 件超再取得で旧ページ項目が残留しないこと。
    #[test]
    fn fd_11_category_match_and_channel_removal_prevents_tail_leak() {
        assert!(channel_matches_category_filter(None, None));
        assert!(channel_matches_category_filter(Some(10), None));
        assert!(channel_matches_category_filter(None, Some(0)));
        assert!(!channel_matches_category_filter(Some(10), Some(0)));
        assert!(channel_matches_category_filter(Some(10), Some(10)));
        assert!(!channel_matches_category_filter(Some(20), Some(10)));
        assert!(!channel_matches_category_filter(None, Some(10)));

        // 2 ページ目保持中に ch_removed を除外してから page_size 満杯の再取得を行っても残留しない
        let keep1 = item_with_channel("v01", "UC_KEEP", Some("Keep"), false);
        let keep2 = item_with_channel("v02", "UC_KEEP", Some("Keep"), false);
        let mut keep_tail = item_with_channel("v03", "UC_KEEP", Some("Keep"), false);
        keep_tail.published_at = Some("2026-11-01T00:00:00+00:00".to_string());
        let mut removed_tail = item_with_channel("v04", "UC_REMOVED", Some("Removed"), false);
        removed_tail.published_at = Some("2026-10-01T00:00:00+00:00".to_string());

        let mut prev_items = vec![
            keep1.clone(),
            keep2.clone(),
            keep_tail.clone(),
            removed_tail,
        ];
        prev_items.retain(|x| x.channel_id != "UC_REMOVED");

        let merged = merge_feed_reload(FeedReloadParams {
            res: vec![keep1, keep2],
            prev_items: &prev_items,
            same_filter: true,
            prev_feed_cursor: Some(feed_cursor_of(&keep_tail)),
            prev_feed_has_more: true,
            prev_gap_boundary: None,
            prev_deep_cursor: None,
            prev_deep_has_more: false,
            page_size: Some(2),
        });
        assert!(merged.items.iter().all(|i| i.channel_id != "UC_REMOVED"));
        assert_eq!(
            merged
                .items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["v01", "v02", "v03"]
        );
    }

    /// FD-12: 表示項目 0 件かつ `feed_has_more == true` のとき空状態下での「さらに読み込む」表示が有効になる。
    #[test]
    fn fd_12_should_show_empty_load_more() {
        assert!(should_show_empty_load_more(0, true));
        assert!(!should_show_empty_load_more(0, false));
        assert!(!should_show_empty_load_more(1, true));
        assert!(!should_show_empty_load_more(1, false));
    }

    /// FD-13: `ordered_prefetch_indices` と `prefetch_window_for_visible` は実可視帯全行を
    /// ウィンドウ内先頭へ漏れなく包含し、残りを前方・後方交互順で重複なく列挙する。
    #[test]
    fn fd_13_ordered_prefetch_indices_visible_first_and_alternating() {
        use std::collections::HashSet;

        // 空・max_count == 0
        assert!(ordered_prefetch_indices(0, 0, DEFAULT_PREFETCH_VISIBLE_COUNT, 40).is_empty());
        assert!(ordered_prefetch_indices(500, 100, DEFAULT_PREFETCH_VISIBLE_COUNT, 0).is_empty());
        assert!(ordered_prefetch_indices(0, 10, DEFAULT_PREFETCH_VISIBLE_COUNT, 0).is_empty());
        assert_eq!(
            prefetch_window_for_visible(0, 0, DEFAULT_PREFETCH_VISIBLE_COUNT, 40),
            0..0
        );
        assert_eq!(
            prefetch_window_for_visible(500, 100, DEFAULT_PREFETCH_VISIBLE_COUNT, 0),
            0..0
        );

        // 先頭（anchor = 0, visible = 8）: 可視帯 0..8 に続いて 8..40
        let head = ordered_prefetch_indices(500, 0, DEFAULT_PREFETCH_VISIBLE_COUNT, 40);
        assert_eq!(head, (0..40).collect::<Vec<_>>());

        // 中央（anchor = 100, visible = 8, window = 90..130）: 可視帯 100..108 → 108, 99, 109, 98, ...
        let mid = ordered_prefetch_indices(500, 100, DEFAULT_PREFETCH_VISIBLE_COUNT, 40);
        assert_eq!(&mid[0..8], &[100, 101, 102, 103, 104, 105, 106, 107]);
        assert_eq!(
            &mid[8..28],
            &[
                108, 99, 109, 98, 110, 97, 111, 96, 112, 95, 113, 94, 114, 93, 115, 92, 116, 91,
                117, 90,
            ]
        );
        assert_eq!(&mid[28..40], &(118..130).collect::<Vec<_>>()[..]);

        // 末尾付近（anchor = 495, visible = 8, window = 460..500）: 可視帯 495..500 → 494..=460
        let tail = ordered_prefetch_indices(500, 495, DEFAULT_PREFETCH_VISIBLE_COUNT, 40);
        assert_eq!(&tail[0..5], &[495, 496, 497, 498, 499]);
        assert_eq!(&tail[5..], &(460..495).rev().collect::<Vec<_>>()[..]);

        // 大画面回帰: total=100, anchor=20, visible=22, max_count=24 で可視 22 行 20..42 が
        // 先頭へ漏れなく入り、後方余剰 19, 18 のみが後に続く（38..42 が脱落しない）
        let large_window = prefetch_window_for_visible(100, 20, 22, 24);
        assert_eq!(large_window, 18..42);
        let large_ordered = ordered_prefetch_indices(100, 20, 22, 24);
        assert_eq!(&large_ordered[0..22], &(20..42).collect::<Vec<_>>()[..]);
        assert_eq!(&large_ordered[22..], &[19, 18]);

        // visible_count > max_count でも可視範囲全行が包含される
        let oversized_window = prefetch_window_for_visible(100, 20, 30, 24);
        assert_eq!(oversized_window, 20..50);
        assert_eq!(
            ordered_prefetch_indices(100, 20, 30, 24),
            (20..50).collect::<Vec<_>>()
        );

        // 複数パターンで prefetch_window_for_visible との集合一致・可視包含・重複なしを検証
        for &(total, anchor, visible, max_count) in &[
            (500, 0, 8, 40),
            (500, 100, 8, 40),
            (500, 495, 8, 40),
            (500, 999, 8, 40),
            (100, 20, 22, 24),
            (100, 20, 0, 24),
            (10, 5, 8, 40),
            (10, 5, 3, 3),
            (1, 0, 1, 1),
            (8, 2, 8, 8),
        ] {
            let window = prefetch_window_for_visible(total, anchor, visible, max_count);
            let ordered = ordered_prefetch_indices(total, anchor, visible, max_count);
            let clamped_anchor = anchor.min(total - 1);
            let vis_end = clamped_anchor.saturating_add(visible.max(1)).min(total);
            assert!(window.start <= clamped_anchor);
            assert!(vis_end <= window.end);
            assert_eq!(
                &ordered[0..(vis_end - clamped_anchor)],
                &(clamped_anchor..vis_end).collect::<Vec<_>>()[..]
            );
            let unique: HashSet<usize> = ordered.iter().copied().collect();
            let expected: HashSet<usize> = window.clone().collect();
            assert_eq!(ordered.len(), window.len());
            assert_eq!(unique.len(), ordered.len());
            assert_eq!(unique, expected);
        }
    }

    /// FD-14: `PrefetchGuard` が同一バケット内でも未カバー可視末尾で再発火し、
    /// カバー済み記録後は抑止・`clear()` 後に再発火する。
    #[test]
    fn fd_14_prefetch_guard_retriggers_on_uncovered_visible_tail_and_clear() {
        let mut guard = PrefetchGuard::default();
        assert!(!guard.should_prefetch(0..0, 8));

        // (a) total=29, visible=14, max_count=24, bucket_size=8:
        // 8..22 記録後に同一バケット内の 15..29 へ進んでも再発火し、22..29 を包含する
        assert!(guard.should_prefetch(8..22, 8));
        let cov_a1 = prefetch_window_for_visible(29, 8, 14, 24);
        assert_eq!(cov_a1, 2..26);
        guard.record(8..22, 8, cov_a1);
        assert!(!guard.should_prefetch(8..22, 8));
        assert!(guard.should_prefetch(15..29, 8));
        let cov_a2 = prefetch_window_for_visible(29, 15, 14, 24);
        assert_eq!(cov_a2, 5..29);
        assert!(cov_a2.start <= 22 && 29 <= cov_a2.end);
        guard.record(15..29, 8, cov_a2);
        assert!(!guard.should_prefetch(15..29, 8));

        // (b) total=32, visible=16, max_count=24, bucket_size=8:
        // 9..25（covered 3..27）後に同一バケットの 15..31 が 31 > 27 で再発火し、
        // 8..32 記録後は再発火しない
        guard.clear();
        assert!(guard.should_prefetch(9..25, 8));
        let cov_b1 = prefetch_window_for_visible(32, 9, 16, 24);
        assert_eq!(cov_b1, 3..27);
        guard.record(9..25, 8, cov_b1);
        assert!(!guard.should_prefetch(9..25, 8));
        assert!(guard.should_prefetch(15..31, 8));
        let cov_b2 = prefetch_window_for_visible(32, 15, 16, 24);
        assert_eq!(cov_b2, 8..32);
        guard.record(15..31, 8, cov_b2);
        assert!(!guard.should_prefetch(15..31, 8));
        assert_eq!(guard.last_bucket(), Some(1));
        assert_eq!(guard.covered_range(), 8..32);

        // (c) clear() 後は同一範囲でも再発火する
        guard.clear();
        assert_eq!(guard.last_bucket(), None);
        assert_eq!(guard.covered_range(), 0..0);
        assert!(guard.should_prefetch(15..31, 8));
    }

    /// GU-07: チャンネル別のカテゴリ変更が直列化され、飛行中の後続要求が最新値 1 件へ集約されることを確認する。
    #[test]
    fn channel_category_queue_serializes_and_coalesces_latest() {
        let mut q = ChannelCategoryQueue::new();
        assert!(!q.is_busy("UC1"));

        // 初回は即時実行、同一チャンネルの飛行中後続は最新値へ上書き集約される
        assert!(q.enqueue("UC1", Some(1)));
        assert!(q.is_busy("UC1"));
        assert!(!q.enqueue("UC1", Some(2)));
        assert!(!q.enqueue("UC1", None));

        // 別チャンネルは独立して即時実行可能
        assert!(q.enqueue("UC2", Some(10)));
        assert!(q.is_busy("UC2"));
        assert_eq!(q.finish_and_take_next("UC2"), None);
        assert!(!q.is_busy("UC2"));

        // UC1 の 1 件目完了で最新値 None だけが追い送り対象として取り出される
        assert_eq!(q.finish_and_take_next("UC1"), Some(None));
        assert!(q.is_busy("UC1"));

        // 追い送り完了で待機なしとなりアイドル復帰する
        assert_eq!(q.finish_and_take_next("UC1"), None);
        assert!(!q.is_busy("UC1"));

        // アイドル後の新規要求は再び即時実行可能
        assert!(q.enqueue("UC1", Some(3)));
        assert_eq!(q.finish_and_take_next("UC1"), None);
    }
}
