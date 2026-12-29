//! ライブチャットの純粋ロジック（`src/lib/chat-logic.ts` 準拠）。
//!
//! - tombstone `deleted_ids` による O(1) 削除記録と 100ms バッチ compaction
//! - `CHAT_CAP = 500` 上限超過時の先頭切り落とし＋`known_ids`/`deleted_ids` 同時回収
//! - `deleted_ids.len() > cap * 2` の不要 tombstone 掃除
//! - ポップアップ窓の位置/サイズ復元判定と表示設定（イベント優先）管理

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use gpui::SharedString;

use ytb_core::chat::popup::{
    popup_font_size, popup_geometry_visible, popup_opacity, popup_show_author_enabled,
    PopupGeometry, DEFAULT_POPUP_FONT_SIZE, DEFAULT_POPUP_OPACITY,
};
use ytb_core::chat::{
    SETTING_CHAT_POPUP_FONT_SIZE, SETTING_CHAT_POPUP_OPACITY, SETTING_CHAT_POPUP_SHOW_AUTHOR,
};
use ytb_core::model::{ChatEvent, ChatKind};

use crate::logic::format::fmt_chat_time;

/// 表示件数の上限（直近 500 件）。
pub const CHAT_CAP: usize = 500;

/// 受信イベントを集約する単発バッチウィンドウ（ミリ秒）。
pub const CHAT_BATCH_WINDOW_MS: u64 = 100;

/// ポップアップ窓の既定サイズ（論理ピクセル）。
pub const CHAT_POPUP_DEFAULT_WIDTH: f32 = 360.0;
pub const CHAT_POPUP_DEFAULT_HEIGHT: f32 = 560.0;

/// 表示済みチャット行の最小メタ情報（`ChatEvent` との文字列二重保持を排除）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatItemEventMeta {
    pub item_id: String,
    pub kind: ChatKind,
    pub posted_at_usec: i64,
    pub hl: bool,
}

/// 表示済みチャットメッセージの 1 行（毎フレーム描画時の再確保と `ChatEvent` との文字列二重保持を排除）。
#[derive(Clone, Debug)]
pub struct ChatItem {
    pub event: ChatItemEventMeta,
    pub deleted: bool,
    pub author: Option<SharedString>,
    pub amount: Option<SharedString>,
    pub message: SharedString,
    time_cache: RefCell<Option<(i32, SharedString)>>,
}

impl PartialEq for ChatItem {
    fn eq(&self, other: &Self) -> bool {
        self.event == other.event
            && self.deleted == other.deleted
            && self.author == other.author
            && self.amount == other.amount
            && self.message == other.message
    }
}

impl Eq for ChatItem {}

impl ChatItem {
    pub fn from_event(event: ChatEvent, deleted: bool) -> Self {
        let author = event
            .author_name
            .filter(|s| !s.is_empty())
            .map(SharedString::from);
        let amount = event
            .amount_display
            .filter(|s| !s.is_empty())
            .map(SharedString::from);
        let message = SharedString::from(event.message);
        let meta = ChatItemEventMeta {
            item_id: event.item_id,
            kind: event.kind,
            posted_at_usec: event.posted_at_usec,
            hl: event.hl,
        };
        Self {
            event: meta,
            deleted,
            author,
            amount,
            message,
            time_cache: RefCell::new(None),
        }
    }

    /// 指定タイムゾーンオフセットに対応する整形済み時刻（`HH:MM:SS`）をキャッシュ付きで返す。
    pub fn formatted_time(&self, tz_offset_minutes: i32) -> SharedString {
        if let Some((cached_tz, ref cached)) = *self.time_cache.borrow() {
            if cached_tz == tz_offset_minutes {
                return cached.clone();
            }
        }
        let formatted =
            SharedString::from(fmt_chat_time(self.event.posted_at_usec, tz_offset_minutes));
        *self.time_cache.borrow_mut() = Some((tz_offset_minutes, formatted.clone()));
        formatted
    }
}

/// 既表示チャット項目のリングバッファ（`VecDeque<ChatItem>` による O(1) 先頭剪定と `&[ChatItem]` 互換を両立）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatItemDeque {
    inner: VecDeque<ChatItem>,
}

impl ChatItemDeque {
    pub fn new() -> Self {
        Self {
            inner: VecDeque::new(),
        }
    }

    pub fn from_vec(items: Vec<ChatItem>) -> Self {
        let mut inner = VecDeque::from(items);
        inner.make_contiguous();
        Self { inner }
    }

    pub fn as_deque(&self) -> &VecDeque<ChatItem> {
        &self.inner
    }

    pub fn as_slice(&self) -> &[ChatItem] {
        let (front, back) = self.inner.as_slices();
        debug_assert!(back.is_empty());
        front
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn iter_mut(&mut self) -> std::collections::vec_deque::IterMut<'_, ChatItem> {
        self.inner.iter_mut()
    }
}

impl Deref for ChatItemDeque {
    type Target = [ChatItem];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[ChatItem]> for ChatItemDeque {
    fn as_ref(&self) -> &[ChatItem] {
        self.as_slice()
    }
}

impl<'a> IntoIterator for &'a ChatItemDeque {
    type Item = &'a ChatItem;
    type IntoIter = std::slice::Iter<'a, ChatItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<'a> IntoIterator for &'a mut ChatItemDeque {
    type Item = &'a mut ChatItem;
    type IntoIter = std::collections::vec_deque::IterMut<'a, ChatItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter_mut()
    }
}

/// パネル／ポップアップごとのチャット結合バッファ。
#[derive(Clone, Debug, Default)]
pub struct ChatBufferState {
    pub items: ChatItemDeque,
    pub known_ids: HashSet<String>,
    pub deleted_ids: HashSet<String>,
    pub pending_events: Vec<ChatEvent>,
    pub has_pending_deletes: bool,
}

impl ChatBufferState {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn from_items(initial_items: Vec<ChatItem>) -> Self {
        let mut known_ids = HashSet::new();
        let mut deleted_ids = HashSet::new();
        for item in &initial_items {
            if !item.event.item_id.is_empty() {
                known_ids.insert(item.event.item_id.clone());
                if item.deleted {
                    deleted_ids.insert(item.event.item_id.clone());
                }
            }
        }
        Self {
            items: ChatItemDeque::from_vec(initial_items),
            known_ids,
            deleted_ids,
            pending_events: Vec::new(),
            has_pending_deletes: false,
        }
    }

    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        !self.pending_events.is_empty() || self.has_pending_deletes
    }
}

/// 受信イベントをバッファへ積む。
///
/// - `kind == ChatKind::Deleted` は `deleted_ids` へ O(1) 登録のみを行う。
/// - `ng` / `ChatKind::Other` は除外する（`ng && hl` は `ng` 優先で除外）。
/// - 既知 `item_id` は O(1) で重複排除する。
/// - 画面反映が必要な変化があれば `true` を返す。
pub fn enqueue_chat_events(buf: &mut ChatBufferState, evs: &[ChatEvent]) -> bool {
    let mut dirty = false;
    for e in evs {
        if e.kind == ChatKind::Deleted {
            if !e.message.is_empty() {
                buf.deleted_ids.insert(e.message.clone());
                buf.has_pending_deletes = true;
                dirty = true;
            }
            continue;
        }
        if e.ng || e.kind == ChatKind::Other {
            continue;
        }
        if !e.item_id.is_empty() && buf.known_ids.contains(&e.item_id) {
            continue;
        }
        if !e.item_id.is_empty() {
            buf.known_ids.insert(e.item_id.clone());
        }
        buf.pending_events.push(e.clone());
        dirty = true;
    }
    dirty
}

/// `compact_chat_buffer_with_delta` が返す差分情報（`ListState` 増分同期用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatBufferDelta {
    /// 反映前の行数。
    pub prev_len: usize,
    /// 既存行で `deleted = false -> true` へ変化したインデックス（剪定前基準）。
    pub deleted_indices: Vec<usize>,
    /// 末尾に追加された行数。
    pub appended: usize,
    /// `cap` 超過で先頭から切り落とした行数。
    pub evicted_front: usize,
    /// 反映後の行数。
    pub new_len: usize,
}

/// 保留中イベントと tombstone を既表示配列へ一括反映し、差分を返す。
///
/// - 同一ウィンドウ内の追加と削除は到着順を問わず `deleted: true` を反映する。
/// - `cap` 超過時は先頭を切り落とし、`known_ids` と `deleted_ids` を同時に回収する。
/// - `deleted_ids.len() > cap * 2` の場合は既表示外の不要 tombstone を掃除する。
pub fn compact_chat_buffer_with_delta(buf: &mut ChatBufferState, cap: usize) -> ChatBufferDelta {
    let prev_len = buf.items.inner.len();
    if buf.pending_events.is_empty() && !buf.has_pending_deletes {
        return ChatBufferDelta {
            prev_len,
            new_len: prev_len,
            ..ChatBufferDelta::default()
        };
    }

    let mut deleted_indices = Vec::new();
    if buf.has_pending_deletes && !buf.items.is_empty() {
        for (idx, item) in buf.items.iter_mut().enumerate() {
            if !item.deleted
                && !item.event.item_id.is_empty()
                && buf.deleted_ids.contains(&item.event.item_id)
            {
                item.deleted = true;
                deleted_indices.push(idx);
            }
        }
    }

    // 2 倍容量の余白を確保しておき、先頭剪定（O(1) pop_front）後の連続スライス維持を償却 O(1) とする
    let target_cap = cap.saturating_mul(2);
    if buf.items.inner.capacity() < target_cap
        && buf
            .items
            .inner
            .len()
            .saturating_add(buf.pending_events.len())
            > cap
    {
        let additional = target_cap.saturating_sub(buf.items.inner.len());
        buf.items.inner.reserve(additional);
    }

    let mut appended = 0usize;
    for e in buf.pending_events.drain(..) {
        let deleted = !e.item_id.is_empty() && buf.deleted_ids.contains(&e.item_id);
        buf.items.inner.push_back(ChatItem::from_event(e, deleted));
        appended += 1;
    }
    buf.has_pending_deletes = false;

    let mut evicted_front = 0usize;
    while buf.items.inner.len() > cap {
        if let Some(evicted) = buf.items.inner.pop_front() {
            evicted_front += 1;
            if !evicted.event.item_id.is_empty() {
                buf.known_ids.remove(&evicted.event.item_id);
                buf.deleted_ids.remove(&evicted.event.item_id);
            }
        }
    }

    if buf.deleted_ids.len() > cap.saturating_mul(2) {
        buf.deleted_ids.retain(|id| buf.known_ids.contains(id));
    }

    buf.items.inner.make_contiguous();
    ChatBufferDelta {
        prev_len,
        deleted_indices,
        appended,
        evicted_front,
        new_len: buf.items.inner.len(),
    }
}

/// 保留中イベントと tombstone を既表示配列へ一括反映する。
///
/// - 同一ウィンドウ内の追加と削除は到着順を問わず `deleted: true` を反映する。
/// - `cap` 超過時は先頭を切り落とし、`known_ids` と `deleted_ids` を同時に回収する。
/// - `deleted_ids.len() > cap * 2` の場合は既表示外の不要 tombstone を掃除する。
pub fn compact_chat_buffer(buf: &mut ChatBufferState, cap: usize) -> &[ChatItem] {
    let _ = compact_chat_buffer_with_delta(buf, cap);
    buf.items.as_slice()
}

/// タイマーを起動せず受信イベント・削除をメモリ内へ蓄積する（一時閉鎖中のパネル向け）。
/// 保留数が上限を超過したときだけメモリ上で compaction する。
pub fn push_buffered_chat_events(buf: &mut ChatBufferState, evs: &[ChatEvent], cap: usize) -> bool {
    let dirty = enqueue_chat_events(buf, evs);
    if !dirty {
        return false;
    }
    if buf.pending_events.len() >= cap || buf.deleted_ids.len() > cap.saturating_mul(2) {
        compact_chat_buffer(buf, cap);
    }
    true
}

/// 未フラッシュの保留イベントを破棄し、`known_ids` / `deleted_ids` を確定済み `items` へ戻す。
#[cfg(test)]
pub fn discard_pending_chat_events(buf: &mut ChatBufferState) {
    buf.pending_events.clear();
    buf.has_pending_deletes = false;
    buf.known_ids.clear();
    buf.deleted_ids.clear();
    for item in &buf.items {
        if !item.event.item_id.is_empty() {
            buf.known_ids.insert(item.event.item_id.clone());
            if item.deleted {
                buf.deleted_ids.insert(item.event.item_id.clone());
            }
        }
    }
}

/// バッファの全状態（既表示・`known_ids`・`deleted_ids`・保留）を初期化する。
pub fn reset_chat_buffer(buf: &mut ChatBufferState) {
    buf.items.clear();
    buf.known_ids.clear();
    buf.deleted_ids.clear();
    buf.pending_events.clear();
    buf.has_pending_deletes = false;
}

/// ポップアップ窓の初期配置結果（論理ピクセル）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupWindowPlacement {
    /// 画面内に収まる保存座標がある場合のみ `Some`。`None` の場合は OS / 中央配置へ委ねる。
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: f32,
    pub height: f32,
    /// `logical_monitors` 内で重なりが最も大きい（または中心を含む）モニターの添字。
    pub display_index: Option<usize>,
}

/// 保存済み `chat.popup_geometry` と論理モニター矩形列からポップアップ窓の配置を決める。
///
/// - 保存なし: `360 x 560`・位置はお任せ。
/// - 保存あり＆`popup_geometry_visible == true`: 位置とサイズを復元し対応モニターを選択。
/// - 保存あり＆`popup_geometry_visible == false`: サイズのみ復元し位置はお任せ。
pub fn resolve_popup_window_placement(
    geom: Option<PopupGeometry>,
    logical_monitors: &[(i32, i32, u32, u32)],
) -> PopupWindowPlacement {
    let Some(g) = geom else {
        return PopupWindowPlacement {
            x: None,
            y: None,
            width: CHAT_POPUP_DEFAULT_WIDTH,
            height: CHAT_POPUP_DEFAULT_HEIGHT,
            display_index: None,
        };
    };
    let width = (g.w as f32).max(200.0);
    let height = (g.h as f32).max(200.0);
    if !popup_geometry_visible(&g, logical_monitors) {
        return PopupWindowPlacement {
            x: None,
            y: None,
            width,
            height,
            display_index: None,
        };
    }

    let cx = i64::from(g.x) + i64::from(g.w) / 2;
    let cy = i64::from(g.y) + i64::from(g.h) / 2;
    let center_match = logical_monitors.iter().position(|&(mx, my, mw, mh)| {
        let x1 = i64::from(mx);
        let y1 = i64::from(my);
        let x2 = x1 + i64::from(mw);
        let y2 = y1 + i64::from(mh);
        cx >= x1 && cx < x2 && cy >= y1 && cy < y2
    });

    let display_index = center_match.or_else(|| {
        let gx1 = i64::from(g.x);
        let gy1 = i64::from(g.y);
        let gx2 = gx1 + i64::from(g.w);
        let gy2 = gy1 + i64::from(g.h);
        logical_monitors
            .iter()
            .enumerate()
            .filter_map(|(idx, &(mx, my, mw, mh))| {
                let mx2 = i64::from(mx) + i64::from(mw);
                let my2 = i64::from(my) + i64::from(mh);
                let ow = (gx2.min(mx2) - gx1.max(i64::from(mx))).max(0);
                let oh = (gy2.min(my2) - gy1.max(i64::from(my))).max(0);
                let area = ow * oh;
                (area > 0).then_some((idx, area))
            })
            .max_by_key(|&(_, area)| area)
            .map(|(idx, _)| idx)
    });

    PopupWindowPlacement {
        x: Some(g.x),
        y: Some(g.y),
        width,
        height,
        display_index,
    }
}

/// チャットポップアップ窓の表示カスタマイズ状態（`settings://changed` 優先ガード付き）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupDisplayPrefs {
    pub show_author: bool,
    pub font_size: f32,
    pub opacity: f32,
    show_author_event_seen: bool,
    font_size_event_seen: bool,
    opacity_event_seen: bool,
}

impl Default for PopupDisplayPrefs {
    fn default() -> Self {
        Self {
            show_author: false,
            font_size: DEFAULT_POPUP_FONT_SIZE as f32,
            opacity: DEFAULT_POPUP_OPACITY as f32,
            show_author_event_seen: false,
            font_size_event_seen: false,
            opacity_event_seen: false,
        }
    }
}

impl PopupDisplayPrefs {
    /// 初期 DB 読込結果を適用する。既に `settings://changed` を受信済みの項目は上書きしない。
    pub fn apply_initial_load(
        &mut self,
        show_author_raw: Option<String>,
        font_size_raw: Option<String>,
        opacity_raw: Option<String>,
    ) {
        if !self.show_author_event_seen {
            self.show_author = popup_show_author_enabled(show_author_raw);
        }
        if !self.font_size_event_seen {
            self.font_size = popup_font_size(font_size_raw) as f32;
        }
        if !self.opacity_event_seen {
            self.opacity = popup_opacity(opacity_raw) as f32;
        }
    }

    /// `settings://changed` を反映する。該当キーなら `true` を返す。
    pub fn apply_setting_changed(&mut self, key: &str, value: &str) -> bool {
        match key {
            SETTING_CHAT_POPUP_SHOW_AUTHOR => {
                self.show_author_event_seen = true;
                self.show_author = popup_show_author_enabled(Some(value.to_string()));
                true
            }
            SETTING_CHAT_POPUP_FONT_SIZE => {
                self.font_size_event_seen = true;
                self.font_size = popup_font_size(Some(value.to_string())) as f32;
                true
            }
            SETTING_CHAT_POPUP_OPACITY => {
                self.opacity_event_seen = true;
                self.opacity = popup_opacity(Some(value.to_string())) as f32;
                true
            }
            _ => false,
        }
    }
}

/// 非同期 `spawn_blocking` 書込と最終同期書込の順序逆転を防ぐ世代付き直列書込ゲート。
///
/// - 間引き保存や連続トグル時に古い世代の `spawn_blocking` が後着しても DB を巻き戻さない。
/// - `write_final_sync` は先に世代を進めてから書込ロックを獲得するため、
///   進行中の古い非同期書込の完了後に必ず最終値で確定上書きできる。
#[derive(Default)]
pub struct OrderedSettingWriter {
    gen: AtomicU64,
    write_lock: Mutex<()>,
}

impl OrderedSettingWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 新しい書込世代を発行する（先行世代を即座に失効させる）。
    pub fn next_gen(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    }

    /// `target_gen` が最新世代のままのときのみ直列ロック下で `write_fn` を実行する。
    /// 実行した場合は `Ok(true)`、より新しい世代に追い越されていた場合は `Ok(false)` を返す。
    pub fn write_if_latest<E, F>(&self, target_gen: u64, write_fn: F) -> Result<bool, E>
    where
        F: FnOnce() -> Result<(), E>,
    {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.gen.load(Ordering::SeqCst) != target_gen {
            return Ok(false);
        }
        write_fn()?;
        Ok(true)
    }

    /// 最終確定値を同期書込する。先に世代を進めて待機中の古い非同期書込をすべて無効化してから
    /// ロックを獲得し、最終値が必ず最後に反映されるようにする。
    pub fn write_final_sync<E, F>(&self, write_fn: F) -> Result<(), E>
    where
        F: FnOnce() -> Result<(), E>,
    {
        self.next_gen();
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        write_fn()
    }
}

/// `chat://open_panel` を受理して埋め込みパネルを展開すべきかを判定する純粋述語。
///
/// 連続再生遷移（`continued_video_id`）から初回 `player://state` 到着までの窓では
/// `card_video_id` が旧動画 ID のままでも `PlayerManager` 側は既に新動画へ切り替わっているため、
/// カードが存在し `card_video_id` 一致または `player_matches_video` のいずれかを満たせば受理する。
pub fn should_accept_open_panel(
    card_exists: bool,
    card_video_id: Option<&str>,
    player_matches_video: bool,
    target_video_id: &str,
) -> bool {
    card_exists && (card_video_id == Some(target_video_id) || player_matches_video)
}

/// `upsert_player_state` 受信時のチャットパネル整合計画。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatPanelReconcilePlan {
    /// 既存パネルが現在の再生動画と一致せず、かつ `PlayerManager` 側でも終了・切替済みなら `true`。
    pub remove_panel: bool,
    /// `ChatPoller::release`（`chat_stop`）すべき旧動画 ID 群（重複なし）。
    pub release_video_ids: Vec<String>,
}

/// `upsert_player_state` 到着時のチャットパネル整合判定（純粋関数）。
///
/// - 既存パネルが `current_state_video_id` と異なり、かつ `player_matches_existing_panel == false`
///   （`PlayerManager::switch` 等で既に別動画へ切り替わっている）ならパネルを削除してその動画 ID を解放する。
///   これにより `vid_A -> vid_B (遷移窓) -> vid_C` と `vid_A -> vid_B (遷移窓) -> vid_A` の双方で
///   `vid_B` の `panel:<id>` リークを防ぐ。
/// - 遅延到着した旧 `player://state(vid_A)` の場合は `player_matches_existing_panel == true` のため
///   新動画 `vid_B` のパネルを誤破棄しない。
/// - `prev_card_video_id` が `current_state_video_id` と異なれば旧動画 ID の利用者も漏れなく解放する。
pub fn plan_chat_panel_reconcile(
    existing_panel_video_id: Option<&str>,
    prev_card_video_id: Option<&str>,
    current_state_video_id: &str,
    player_matches_existing_panel: bool,
) -> ChatPanelReconcilePlan {
    let mut remove_panel = false;
    let mut release_video_ids: Vec<String> = Vec::new();
    if let Some(panel_vid) = existing_panel_video_id {
        if panel_vid != current_state_video_id && !player_matches_existing_panel {
            remove_panel = true;
            release_video_ids.push(panel_vid.to_string());
        }
    }
    if let Some(prev_vid) = prev_card_video_id {
        if prev_vid != current_state_video_id
            && !release_video_ids.iter().any(|vid| vid == prev_vid)
        {
            release_video_ids.push(prev_vid.to_string());
        }
    }
    ChatPanelReconcilePlan {
        remove_panel,
        release_video_ids,
    }
}

/// `cleanup_chat_panel` の実行計画。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatPanelCleanupPlan {
    /// マップからパネルを削除（未フラッシュタイマー破棄）し、指定動画 ID の利用者を解放する。
    RemoveAndRelease(String),
    /// 新動画側のパネルは保持したまま、旧動画 ID の利用者のみを解放する。
    KeepPanelAndRelease(String),
    /// 解放対象なし。
    Noop,
}

/// `cleanup_chat_panel` で新動画へ切替済みのパネルを誤破棄しないための純粋判定。
///
/// - `expected_video_id == Some(expected)`: 既存パネルの `video_id` が `expected` と一致する
///   ときのみパネルを削除し、既に別動画へ更新済みならパネルを保持して `expected` のみ解放する。
/// - `expected_video_id == None`（プレイヤー閉鎖）: 既存パネルまたはカードの動画 ID で削除・解放する。
pub fn plan_chat_panel_cleanup(
    existing_panel_video_id: Option<&str>,
    expected_video_id: Option<&str>,
    card_video_id: Option<&str>,
) -> ChatPanelCleanupPlan {
    match expected_video_id {
        Some(expected) => {
            if existing_panel_video_id == Some(expected) {
                ChatPanelCleanupPlan::RemoveAndRelease(expected.to_string())
            } else {
                ChatPanelCleanupPlan::KeepPanelAndRelease(expected.to_string())
            }
        }
        None => match existing_panel_video_id.or(card_video_id) {
            Some(vid) => ChatPanelCleanupPlan::RemoveAndRelease(vid.to_string()),
            None => ChatPanelCleanupPlan::Noop,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_ev(id: &str, msg: &str) -> ChatEvent {
        ChatEvent {
            item_id: id.to_string(),
            video_id: "jNQXAC9IVRw".to_string(),
            posted_at_usec: 1_700_000_000_000_000,
            author_channel_id: Some("UC1".to_string()),
            author_name: Some("Alice".to_string()),
            kind: ChatKind::Text,
            message: msg.to_string(),
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        }
    }

    fn del_ev(target_id: &str) -> ChatEvent {
        ChatEvent {
            item_id: format!("del-{target_id}"),
            video_id: "jNQXAC9IVRw".to_string(),
            posted_at_usec: 1_700_000_001_000_000,
            author_channel_id: None,
            author_name: None,
            kind: ChatKind::Deleted,
            message: target_id.to_string(),
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        }
    }

    /// CH-01: `enqueue_chat_events` の `deleted` 登録・`ng`/`other` 除外・`ng && hl` 優先・重複排除。
    #[test]
    fn ch_01_enqueue_filters_dedups_and_records_tombstones() {
        let mut buf = ChatBufferState::new();
        let mut ng_hl = text_ev("m-ng", "blocked");
        ng_hl.ng = true;
        ng_hl.hl = true;
        let mut other = text_ev("m-other", "banner");
        other.kind = ChatKind::Other;
        let mut hl_only = text_ev("m-hl", "highlighted");
        hl_only.hl = true;
        let empty_del = del_ev("");

        assert!(!enqueue_chat_events(&mut buf, &[ng_hl, other, empty_del]));
        assert!(!buf.has_pending());

        let m1 = text_ev("m1", "hello");
        let m1_dup = text_ev("m1", "hello dup");
        let empty_id_1 = text_ev("", "no-id-1");
        let empty_id_2 = text_ev("", "no-id-2");
        assert!(enqueue_chat_events(
            &mut buf,
            &[m1, m1_dup, hl_only, empty_id_1, empty_id_2, del_ev("m1")]
        ));
        assert!(buf.deleted_ids.contains("m1"));
        assert!(buf.has_pending_deletes);
        assert_eq!(buf.pending_events.len(), 4);
        assert!(buf.known_ids.contains("m1"));
        assert!(buf.known_ids.contains("m-hl"));
    }

    /// CH-02: `compact_chat_buffer` は同一ウィンドウ内の追加/削除を順不同で反映する。
    #[test]
    fn ch_02_compact_applies_same_window_add_and_delete_any_order() {
        let mut buf = ChatBufferState::new();
        // 既存行 + 同一ウィンドウの削除先行・追加先行を混在させる
        enqueue_chat_events(&mut buf, &[text_ev("old1", "existing")]);
        compact_chat_buffer(&mut buf, CHAT_CAP);
        assert_eq!(buf.items.len(), 1);
        assert!(!buf.items[0].deleted);

        enqueue_chat_events(
            &mut buf,
            &[
                del_ev("old1"),
                del_ev("new-del-first"),
                text_ev("new-del-first", "deleted before arrival"),
                text_ev("new-add-first", "deleted after arrival"),
                del_ev("new-add-first"),
                text_ev("alive", "still alive"),
            ],
        );
        let items = compact_chat_buffer(&mut buf, CHAT_CAP);
        assert_eq!(items.len(), 4);
        assert!(items[0].deleted); // old1
        assert!(items[1].deleted); // new-del-first
        assert!(items[2].deleted); // new-add-first
        assert!(!items[3].deleted); // alive
        assert!(!buf.has_pending());
    }

    /// CH-03: `CHAT_CAP` 超過時に先頭を切り落とし、`known_ids` / `deleted_ids` を同時回収する。
    #[test]
    fn ch_03_compact_evicts_head_and_reclaims_known_and_deleted_ids() {
        let mut buf = ChatBufferState::new();
        let cap = 3;
        enqueue_chat_events(
            &mut buf,
            &[
                text_ev("m1", "1"),
                del_ev("m1"),
                text_ev("m2", "2"),
                text_ev("m3", "3"),
                text_ev("m4", "4"),
                text_ev("m5", "5"),
            ],
        );
        let items = compact_chat_buffer(&mut buf, cap);
        assert_eq!(items.len(), 3);
        let ids: Vec<&str> = items.iter().map(|i| i.event.item_id.as_str()).collect();
        assert_eq!(ids, vec!["m3", "m4", "m5"]);
        assert!(!buf.known_ids.contains("m1"));
        assert!(!buf.deleted_ids.contains("m1"));
        assert!(!buf.known_ids.contains("m2"));
        assert!(buf.known_ids.contains("m3"));
        assert!(buf.known_ids.contains("m5"));
    }

    /// CH-04: `deleted_ids.len() > cap * 2` で既表示外の不要 tombstone を掃除し既表示分は維持する。
    #[test]
    fn ch_04_compact_prunes_orphan_tombstones_over_double_cap() {
        let mut buf = ChatBufferState::new();
        let cap = 3;
        enqueue_chat_events(&mut buf, &[text_ev("kept", "hello"), del_ev("kept")]);
        compact_chat_buffer(&mut buf, cap);

        // 既表示外の ID 宛て削除イベントを cap * 2 (= 6) 超まで積む
        let orphans: Vec<ChatEvent> = (0..7).map(|i| del_ev(&format!("ghost-{i}"))).collect();
        enqueue_chat_events(&mut buf, &orphans);
        compact_chat_buffer(&mut buf, cap);

        assert!(buf.deleted_ids.contains("kept"));
        assert_eq!(buf.deleted_ids.len(), 1);
    }

    /// CH-05: `discard_pending_chat_events`・`reset_chat_buffer`・`push_buffered_chat_events` の状態遷移。
    #[test]
    fn ch_05_discard_pending_reset_and_buffered_compaction() {
        let mut buf = ChatBufferState::new();
        enqueue_chat_events(&mut buf, &[text_ev("c1", "committed"), del_ev("c1")]);
        compact_chat_buffer(&mut buf, CHAT_CAP);

        enqueue_chat_events(&mut buf, &[text_ev("p1", "pending"), del_ev("p-ghost")]);
        assert!(buf.known_ids.contains("p1"));
        assert!(buf.deleted_ids.contains("p-ghost"));

        discard_pending_chat_events(&mut buf);
        assert!(!buf.has_pending());
        assert_eq!(buf.items.len(), 1);
        assert!(buf.known_ids.contains("c1"));
        assert!(buf.deleted_ids.contains("c1"));
        assert!(!buf.known_ids.contains("p1"));
        assert!(!buf.deleted_ids.contains("p-ghost"));

        // push_buffered_chat_events は cap 到達時に自動 compaction する
        let cap = 2;
        assert!(push_buffered_chat_events(
            &mut buf,
            &[text_ev("b1", "1"), text_ev("b2", "2")],
            cap
        ));
        assert!(!buf.has_pending());
        assert_eq!(buf.items.len(), 2);

        reset_chat_buffer(&mut buf);
        assert!(buf.items.is_empty());
        assert!(buf.known_ids.is_empty());
        assert!(buf.deleted_ids.is_empty());
        assert!(!buf.has_pending());
    }

    /// CH-06: ポップアップ配置判定（未保存・単一/マルチモニター可視・画面外サイズのみ復元）。
    #[test]
    fn ch_06_resolve_popup_window_placement_handles_visible_and_offscreen() {
        let monitors = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];

        let default_p = resolve_popup_window_placement(None, &monitors);
        assert_eq!(default_p.x, None);
        assert_eq!(default_p.y, None);
        assert_eq!(default_p.width, CHAT_POPUP_DEFAULT_WIDTH);
        assert_eq!(default_p.height, CHAT_POPUP_DEFAULT_HEIGHT);
        assert_eq!(default_p.display_index, None);

        // セカンダリモニター上
        let on_second = resolve_popup_window_placement(
            Some(PopupGeometry {
                x: 2000,
                y: 120,
                w: 420,
                h: 600,
            }),
            &monitors,
        );
        assert_eq!(on_second.x, Some(2000));
        assert_eq!(on_second.y, Some(120));
        assert_eq!(on_second.width, 420.0);
        assert_eq!(on_second.height, 600.0);
        assert_eq!(on_second.display_index, Some(1));

        // 画面外: サイズだけ復元し位置は None
        let offscreen = resolve_popup_window_placement(
            Some(PopupGeometry {
                x: 5000,
                y: 120,
                w: 400,
                h: 520,
            }),
            &monitors,
        );
        assert_eq!(offscreen.x, None);
        assert_eq!(offscreen.y, None);
        assert_eq!(offscreen.width, 400.0);
        assert_eq!(offscreen.height, 520.0);
        assert_eq!(offscreen.display_index, None);
    }

    /// CH-07: `PopupDisplayPrefs` は `settings://changed` 優先で初期読込の巻き戻りを防ぐ。
    #[test]
    fn ch_07_popup_display_prefs_event_priority_prevents_rollback() {
        let mut prefs = PopupDisplayPrefs::default();
        assert!(!prefs.show_author);
        assert_eq!(prefs.font_size, 14.0);
        assert_eq!(prefs.opacity, 1.0);

        // 初期読込より先に font_size 変更イベントが届いたケース
        assert!(prefs.apply_setting_changed(SETTING_CHAT_POPUP_FONT_SIZE, "22"));
        assert!(!prefs.apply_setting_changed("unrelated.key", "1"));

        // 遅延して届いた初期読込では font_size が上書きされず、他キーだけ反映される
        prefs.apply_initial_load(
            Some("on".to_string()),
            Some("12".to_string()),
            Some("0.75".to_string()),
        );
        assert!(prefs.show_author);
        assert_eq!(prefs.font_size, 22.0);
        assert!((prefs.opacity - 0.75).abs() < 1e-6);

        // 範囲外入力は既定値へフォールバック（ytb_core::chat::popup 共用）
        assert!(prefs.apply_setting_changed(SETTING_CHAT_POPUP_FONT_SIZE, "99"));
        assert_eq!(prefs.font_size, 14.0);
        assert!(prefs.apply_setting_changed(SETTING_CHAT_POPUP_OPACITY, "0.05"));
        assert_eq!(prefs.opacity, 1.0);
    }

    /// CH-08: `OrderedSettingWriter` は遅延した旧世代書込を抑止し、最終同期書込と最新トグル値を保護する。
    #[test]
    fn ch_08_ordered_setting_writer_prevents_stale_overwrite_and_reverts() {
        let writer = OrderedSettingWriter::new();
        let mut persisted: Vec<&str> = Vec::new();

        // 連続トグル: gen1 ("off") -> gen2 ("on") の順で発行された後、gen1 が遅れて到着
        let gen1 = writer.next_gen();
        let gen2 = writer.next_gen();

        let wrote_gen1 = writer
            .write_if_latest::<(), _>(gen1, || {
                persisted.push("off");
                Ok(())
            })
            .unwrap();
        assert!(!wrote_gen1);
        assert!(persisted.is_empty());

        let wrote_gen2 = writer
            .write_if_latest::<(), _>(gen2, || {
                persisted.push("on");
                Ok(())
            })
            .unwrap();
        assert!(wrote_gen2);
        assert_eq!(persisted, vec!["on"]);

        // 間引き保存 gen3 発行後に窓閉鎖の write_final_sync が走ると、後着の gen3 は無効化される
        let gen3 = writer.next_gen();
        writer
            .write_final_sync::<(), _>(|| {
                persisted.push("final-geom");
                Ok(())
            })
            .unwrap();
        let wrote_gen3 = writer
            .write_if_latest::<(), _>(gen3, || {
                persisted.push("stale-geom");
                Ok(())
            })
            .unwrap();
        assert!(!wrote_gen3);
        assert_eq!(persisted, vec!["on", "final-geom"]);
    }

    /// CH-09: 連続再生遷移窓における `should_accept_open_panel` と `plan_chat_panel_cleanup` の境界。
    #[test]
    fn ch_09_transition_window_open_panel_and_cleanup_guards() {
        // 遷移窓: カードは旧動画 ID だが PlayerManager は新動画へ切替済み -> 受理する
        assert!(should_accept_open_panel(
            true,
            Some("vidOld00001"),
            true,
            "vidNew00002"
        ));
        // 通常時: カードが一致 -> 受理する
        assert!(should_accept_open_panel(
            true,
            Some("vidNew00002"),
            false,
            "vidNew00002"
        ));
        // カード消滅または双方不一致 -> 拒否する
        assert!(!should_accept_open_panel(false, None, true, "vidNew00002"));
        assert!(!should_accept_open_panel(
            true,
            Some("vidOld00001"),
            false,
            "vidNew00002"
        ));

        // 既に新動画パネルが開いている状態で旧動画の cleanup が来ても新パネルは削除しない
        assert_eq!(
            plan_chat_panel_cleanup(
                Some("vidNew00002"),
                Some("vidOld00001"),
                Some("vidNew00002")
            ),
            ChatPanelCleanupPlan::KeepPanelAndRelease("vidOld00001".to_string())
        );
        // 対象動画が一致していれば削除＋解放する
        assert_eq!(
            plan_chat_panel_cleanup(
                Some("vidOld00001"),
                Some("vidOld00001"),
                Some("vidOld00001")
            ),
            ChatPanelCleanupPlan::RemoveAndRelease("vidOld00001".to_string())
        );
        // プレイヤー閉鎖（expected == None）は既存パネルまたはカード動画 ID で削除＋解放する
        assert_eq!(
            plan_chat_panel_cleanup(Some("vidNew00002"), None, Some("vidOld00001")),
            ChatPanelCleanupPlan::RemoveAndRelease("vidNew00002".to_string())
        );
        assert_eq!(
            plan_chat_panel_cleanup(None, None, Some("vidOld00001")),
            ChatPanelCleanupPlan::RemoveAndRelease("vidOld00001".to_string())
        );
        assert_eq!(
            plan_chat_panel_cleanup(None, None, None),
            ChatPanelCleanupPlan::Noop
        );
    }

    /// CH-10: `plan_chat_panel_reconcile` は遷移窓中の `switch`（第三動画・元動画復帰）と遅延旧 state を正しく区別する。
    #[test]
    fn ch_10_reconcile_handles_transition_window_switch_and_delayed_state() {
        // 1. 通常切替 (A -> B, panel=A): A を削除・解放
        assert_eq!(
            plan_chat_panel_reconcile(
                Some("vidA0000001"),
                Some("vidA0000001"),
                "vidB0000002",
                false
            ),
            ChatPanelReconcilePlan {
                remove_panel: true,
                release_video_ids: vec!["vidA0000001".to_string()],
            }
        );

        // 2. 遷移窓で B パネル先行展開後に初回 state(B) 到着: B は維持し旧 A のみ解放
        assert_eq!(
            plan_chat_panel_reconcile(
                Some("vidB0000002"),
                Some("vidA0000001"),
                "vidB0000002",
                true
            ),
            ChatPanelReconcilePlan {
                remove_panel: false,
                release_video_ids: vec!["vidA0000001".to_string()],
            }
        );

        // 3. 遷移窓 (A -> B) で B パネル展開後、初回 state(B) 前に switch(C) 到着: B を削除し B・A 双方を解放
        assert_eq!(
            plan_chat_panel_reconcile(
                Some("vidB0000002"),
                Some("vidA0000001"),
                "vidC0000003",
                false
            ),
            ChatPanelReconcilePlan {
                remove_panel: true,
                release_video_ids: vec!["vidB0000002".to_string(), "vidA0000001".to_string()],
            }
        );

        // 4. 遷移窓 (A -> B) で B パネル展開後、初回 state(B) 前に元動画 switch(A) へ復帰 (prev=None): B を削除・解放
        assert_eq!(
            plan_chat_panel_reconcile(Some("vidB0000002"), None, "vidA0000001", false),
            ChatPanelReconcilePlan {
                remove_panel: true,
                release_video_ids: vec!["vidB0000002".to_string()],
            }
        );

        // 5. 遷移窓 (A -> B) で B パネル展開中（PlayerManager は B）に遅延した旧 state(A) 到着: B を保護
        assert_eq!(
            plan_chat_panel_reconcile(Some("vidB0000002"), None, "vidA0000001", true),
            ChatPanelReconcilePlan {
                remove_panel: false,
                release_video_ids: Vec::new(),
            }
        );
    }

    /// CH-11: `ChatItem` の `SharedString` キャッシュと `tz_offset_minutes` 別時刻整形キャッシュ。
    #[test]
    fn ch_11_chat_item_caches_shared_strings_and_formatted_time() {
        let mut ev = text_ev("id1", "Hello");
        ev.kind = ChatKind::Superchat;
        ev.amount_display = Some("¥500".to_string());
        ev.posted_at_usec = 0;
        let item_a = ChatItem::from_event(ev.clone(), false);
        let item_b = ChatItem::from_event(ev, false);
        assert_eq!(item_a.author.as_ref().map(|s| s.as_ref()), Some("Alice"));
        assert_eq!(item_a.amount.as_ref().map(|s| s.as_ref()), Some("¥500"));
        assert_eq!(item_a.message.as_ref(), "Hello");

        assert_eq!(item_a.formatted_time(0).as_ref(), "00:00:00");
        assert_eq!(item_a.formatted_time(0).as_ref(), "00:00:00");
        // キャッシュ状態が異なっても論理等価性を保つ
        assert_eq!(item_a, item_b);
        // オフセット変更時は再整形してキャッシュ更新する
        assert_eq!(item_a.formatted_time(540).as_ref(), "09:00:00");
    }

    /// CH-12: `VecDeque` ベースの先頭剪定と連続スライス互換・文字列二重保持解消を検証する。
    #[test]
    fn ch_12_vecdeque_head_pruning_across_wraps_and_compact_chat_item() {
        // ChatItem は ChatEvent を丸ごと保持しないため、元イベント＋表示文字列の二重保持より小さい
        assert!(
            std::mem::size_of::<ChatItemEventMeta>() < std::mem::size_of::<ChatEvent>(),
            "ChatItemEventMeta must drop duplicated string fields from ChatEvent"
        );

        let mut buf = ChatBufferState::new();
        let cap = 16;
        // 複数回のリングバッファ折り返しを跨ぐ連続投入と先頭剪定
        for batch in 0..20 {
            let mut evs = Vec::with_capacity(5);
            for offset in 0..5 {
                let seq = batch * 5 + offset;
                evs.push(text_ev(&format!("m-{seq}"), &format!("msg {seq}")));
            }
            assert!(enqueue_chat_events(&mut buf, &evs));
            let slice = compact_chat_buffer(&mut buf, cap);
            assert!(slice.len() <= cap);
            // Deref<[ChatItem]> と as_deque() が常に整合していること
            assert_eq!(buf.items.len(), buf.items.as_deque().len());
            assert!(buf.items.as_deque().as_slices().1.is_empty());
        }

        // 直近 16 件（m-84 ..= m-99）のみが順序通りに残り、古い ID は known_ids から回収済み
        assert_eq!(buf.items.len(), cap);
        let ids: Vec<&str> = buf.items.iter().map(|i| i.event.item_id.as_str()).collect();
        let expected: Vec<String> = (84..100).map(|n| format!("m-{n}")).collect();
        assert_eq!(ids, expected.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(!buf.known_ids.contains("m-0"));
        assert!(!buf.known_ids.contains("m-83"));
        assert!(buf.known_ids.contains("m-84"));
        assert!(buf.known_ids.contains("m-99"));
    }
}
