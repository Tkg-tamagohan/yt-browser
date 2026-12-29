//! `/library` プレイリストタブ向けの純粋ロジック・状態遷移・不変条件
//! （`src/lib/library-page.svelte.ts` および `AGENTS.md` 恒久ルール準拠）。
//!
//! 兄弟サブモジュールへの循環依存を持たず、`ytb_core::model` と `logic::feed::PrefetchGuard` のみへ依存する。

use std::collections::{HashMap, HashSet};

use ytb_core::model::{Playlist, PlaylistEntry, VideoRef};

use crate::logic::async_guard::{GenerationToken, InFlightTracker, RequestGeneration};
use crate::logic::feed::PrefetchGuard;

/// プレイリスト項目 1 ページの取得件数（Svelte 版 `PL_PAGE` 準拠）。
pub const PLAYLIST_ITEMS_PAGE_LIMIT: u32 = 100;

/// 一括並べ替え操作の種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkPlaylistOp {
    SortByPublished,
    Reverse,
}

/// 配列要素を `from` から `to` へ非破壊で移動する（`moveArrayItem` 準拠）。
/// 範囲外や同位置の場合は元の複製を返す。
pub fn move_array_item<T: Clone>(list: &[T], from: usize, to: usize) -> Vec<T> {
    if from == to || from >= list.len() || to >= list.len() {
        return list.to_vec();
    }
    let mut next = list.to_vec();
    let moved = next.remove(from);
    next.insert(to, moved);
    next
}

/// 既存プレイリスト項目へ `video_id` の重複を除いて末尾追記した新ベクタを返す
/// （`mergeUniquePlaylistItems` 準拠）。追記配列内の重複も先勝ちで除く。
pub fn merge_unique_playlist_items(
    existing: &[PlaylistEntry],
    incoming: &[PlaylistEntry],
) -> Vec<PlaylistEntry> {
    let mut seen: HashSet<String> = existing.iter().map(|i| i.video_id.clone()).collect();
    let mut out = existing.to_vec();
    for item in incoming {
        if seen.insert(item.video_id.clone()) {
            out.push(item.clone());
        }
    }
    out
}

/// `PlaylistEntry` から共有 `VideoRef` を生成する（タイトル空時は `video_id` フォールバック）。
pub fn video_ref_from_playlist_entry(entry: &PlaylistEntry) -> VideoRef {
    VideoRef {
        video_id: entry.video_id.clone(),
        title: if entry.title.is_empty() {
            entry.video_id.clone()
        } else {
            entry.title.clone()
        },
        channel_id: entry.channel_id.clone(),
        channel_title: entry.channel_title.clone(),
        thumbnail_url: entry.thumbnail_url.clone(),
    }
}

/// `refresh_playlists` 要求時の直列化判断結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListRefreshDecision {
    /// 新規ループを開始する。
    Start,
    /// 実行中の再取得ループへ合流（もう一周予約）する。
    Coalesced,
    /// 飛行中の一覧並べ替え保存完了まで保留する。
    DeferredUntilListReorderDone,
}

/// `refresh_playlists` 1 周完了時の判定結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListRefreshStep {
    /// 最新世代を反映して終了する。
    AppliedAndDone,
    /// 最新世代を反映したが追加要求があるためもう一周する。
    AppliedAndRepeat,
    /// 飛行中に他更新で世代が進んだため結果を破棄してもう一周する。
    StaleRepeat,
    /// 失敗によりループを終了する。
    ErrorDone,
}

/// プレイリスト項目削除のローカル適用結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoveItemOutcome {
    /// `pl_has_more == true` の状態で末尾要素を削除し `pl_tail_pos` を引き下げたか。
    pub lowered_tail_on_remove: bool,
    /// 先頭ページ取得進行中（`items_loading`）に削除が完了したため再取得が必要か。
    pub needs_initial_refetch: bool,
}

/// プレイリスト項目 Undo 復元のローカル適用結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestoreItemOutcome {
    /// 復元中にプレイリスト一覧スナップショット世代が進んだため `refresh_playlists` が必要か。
    pub needs_refresh_lists: bool,
    /// 先頭ページ取得進行中（`items_loading`）に復元が完了したため再取得が必要か。
    pub needs_initial_refetch: bool,
}

/// `/library` プレイリストタブの純粋状態コンテナ。
///
/// 相互排他（同期・一括ソート/反転・項目並べ替え・一覧並べ替え・Undo 復元・追加読み込み・削除）、
/// エンティティ更新世代（`playlist_mut_seq`）、スナップショット世代（`lists_snapshot_seq`）、
/// 直列化再取得（`refresh_playlists`）、およびページングカーソル（`pl_tail_pos`・`pl_has_more`・
/// `pl_tail_dirty`）と WAL 競合除外集合（`items_removed_during_load`）を一元管理する。
#[derive(Debug, Default)]
pub struct PlaylistTabState {
    pub selected_id: Option<i64>,
    pub items: Vec<PlaylistEntry>,
    pub items_req: RequestGeneration,
    pub items_loading: bool,
    pub lists_req: RequestGeneration,
    pub playlist_mut_seq: HashMap<i64, u64>,
    pub lists_snapshot_seq: u64,
    pub list_refresh_running: bool,
    pub list_refresh_again: bool,
    pub list_refresh_pending_after_reorder: bool,
    pub pl_tail_pos: Option<i64>,
    pub pl_has_more: bool,
    pub pl_loading_more: bool,
    /// 現在進行中の `load_more` 要求 `(items_req, playlist_id)`。失効時に `pl_loading_more` を確実に解除する。
    pub pl_loading_more_target: Option<(GenerationToken, i64)>,
    pub pl_tail_dirty: bool,
    pub items_removed_during_load: HashSet<String>,
    /// サービス絞り込み適用中（`items` が部分集合のため並替・一括操作を抑止する、#703）。
    pub items_service_filtered: bool,
    pub creating: bool,
    pub importing: bool,
    pub renaming_id: Option<i64>,
    pub renaming_submitting: bool,
    /// インラインリネームの編集セッション世代（別プレイリストへ切り替えた直後の先行完了保護）。
    pub renaming_edit_gen: RequestGeneration,
    pub deleting_playlist_ids: InFlightTracker<i64>,
    pub syncing_id: Option<i64>,
    pub sync_reloading: bool,
    pub sort_busy: bool,
    pub sort_pending_after_reorder: Option<(i64, BulkPlaylistOp)>,
    pub reorder_busy: bool,
    pub reorder_again: bool,
    pub list_reorder_busy: bool,
    pub list_reorder_again: bool,
    /// 同一項目 `(playlist_id, video_id)` の非同期削除・Undo 復元を単一集合で相互排他する。
    pub item_mut_in_flight: InFlightTracker<(i64, String)>,
    pub play_queue_busy: InFlightTracker<()>,
    pub prefetch_guard: PrefetchGuard,
}

impl PlaylistTabState {
    pub fn bump_playlist_mut(&mut self, playlist_id: i64) {
        let entry = self.playlist_mut_seq.entry(playlist_id).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    pub fn playlist_mut_seq(&self, playlist_id: i64) -> u64 {
        self.playlist_mut_seq
            .get(&playlist_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn clear_selected_items(&mut self) {
        self.items.clear();
        self.pl_tail_pos = None;
        self.pl_has_more = false;
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        self.pl_tail_dirty = false;
        self.items_loading = false;
        self.items_removed_during_load.clear();
        self.prefetch_guard.clear();
    }

    pub fn is_item_mut_in_flight(&self, playlist_id: i64, video_id: &str) -> bool {
        self.item_mut_in_flight
            .any(|(pid, vid)| *pid == playlist_id && vid == video_id)
    }

    pub fn has_item_mut_in_flight_for(&self, playlist_id: i64) -> bool {
        self.item_mut_in_flight.any(|(pid, _)| *pid == playlist_id)
    }

    pub fn is_renaming_target_existing(&self, playlists: &[Playlist]) -> bool {
        self.renaming_id
            .is_some_and(|id| playlists.iter().any(|p| p.id == id))
    }

    /// インラインリネームを開始し、編集世代を進める。
    pub fn begin_rename(&mut self, playlist_id: i64) -> GenerationToken {
        self.renaming_id = Some(playlist_id);
        self.renaming_submitting = false;
        self.renaming_edit_gen.issue()
    }

    /// インラインリネームを解除し、編集世代を進める。
    pub fn clear_rename(&mut self) {
        self.renaming_id = None;
        self.renaming_submitting = false;
        self.renaming_edit_gen.invalidate();
    }

    /// `data_import` 後の全再同期向けにリネーム状態・選択中プレイリスト・項目キャッシュと世代を初期化する。
    pub fn reset_for_import(&mut self) {
        self.clear_rename();
        self.selected_id = None;
        self.items_req.invalidate();
        self.clear_selected_items();
    }

    /// 一覧更新後にリネーム対象プレイリストが消滅していた場合、`renaming_id` をリセットする。
    pub fn clear_stale_renaming_id(&mut self, playlists: &[Playlist]) -> bool {
        if let Some(id) = self.renaming_id {
            if !playlists.iter().any(|p| p.id == id) {
                self.clear_rename();
                return true;
            }
        }
        false
    }

    // ---- UI disabled と 100% 一致させる相互排他述語 ----

    pub fn can_create(&self, name: &str) -> bool {
        !name.trim().is_empty() && !self.creating
    }

    pub fn can_import(&self, url: &str) -> bool {
        !url.trim().is_empty() && !self.importing
    }

    pub fn can_move_list(&self, index: usize, dir: isize, total: usize) -> bool {
        if self.list_reorder_busy || index >= total {
            return false;
        }
        let target = index as isize + dir;
        target >= 0 && (target as usize) < total
    }

    pub fn can_sync(&self, playlist_id: i64) -> bool {
        self.selected_id == Some(playlist_id)
            && self.syncing_id.is_none()
            && !self.sort_busy
            && !self.reorder_busy
            && !self.play_queue_busy.is_active()
            && !self.pl_loading_more
            && !self.has_item_mut_in_flight_for(playlist_id)
    }

    pub fn can_bulk_op(&self, playlist_id: i64) -> bool {
        !self.items_service_filtered
            && self.selected_id == Some(playlist_id)
            && !self.sort_busy
            && !self.play_queue_busy.is_active()
            && self.syncing_id != Some(playlist_id)
    }

    pub fn can_move_item(&self, index: usize, dir: isize) -> bool {
        if self.items_service_filtered
            || self.reorder_busy
            || self.sort_busy
            || self.play_queue_busy.is_active()
            || (self.syncing_id.is_some() && self.syncing_id == self.selected_id)
            || index >= self.items.len()
        {
            return false;
        }
        let target = index as isize + dir;
        target >= 0 && (target as usize) < self.items.len()
    }

    pub fn can_remove_item(&self, playlist_id: i64, video_id: &str) -> bool {
        self.selected_id == Some(playlist_id)
            && self.syncing_id != Some(playlist_id)
            && !self.is_item_mut_in_flight(playlist_id, video_id)
    }

    pub fn can_load_more(&self, playlist_id: i64) -> bool {
        self.selected_id == Some(playlist_id)
            && self.pl_has_more
            && !self.pl_loading_more
            && !self.reorder_busy
            && !self.play_queue_busy.is_active()
            && self.syncing_id != Some(playlist_id)
    }

    // ---- 選択・作成・リネーム・削除・取込 ----

    pub fn on_playlist_created(&mut self, playlist_id: i64) {
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
        self.items_req.invalidate();
        self.selected_id = Some(playlist_id);
        if self.renaming_id.is_some() {
            self.clear_rename();
        }
        self.clear_selected_items();
    }

    /// リネーム確定成功を反映する。`captured_gen` が現行編集セッションと一致する場合のみ
    /// 編集状態を解除し、`true` を返す（別プレイリスト編集へ切り替わっていた場合は入力を保護）。
    pub fn on_playlist_renamed(&mut self, playlist_id: i64, captured_gen: GenerationToken) -> bool {
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
        if self.renaming_id == Some(playlist_id) && self.renaming_edit_gen.is_current(captured_gen)
        {
            self.clear_rename();
            true
        } else {
            false
        }
    }

    pub fn on_playlist_deleted(&mut self, playlist_id: i64) -> bool {
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
        if self.renaming_id == Some(playlist_id) {
            self.clear_rename();
        }
        if self.selected_id == Some(playlist_id) {
            self.items_req.invalidate();
            self.selected_id = None;
            self.clear_selected_items();
            true
        } else {
            false
        }
    }

    pub fn on_playlist_imported(&mut self, playlist_id: i64) {
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
    }

    pub fn select_playlist(&mut self, playlist_id: i64) -> GenerationToken {
        self.selected_id = Some(playlist_id);
        if self.renaming_id.is_some() {
            self.clear_rename();
        }
        self.clear_selected_items();
        self.items_loading = true;
        self.items_req.issue()
    }

    pub fn apply_initial_items(
        &mut self,
        req: GenerationToken,
        playlist_id: i64,
        items: Vec<PlaylistEntry>,
    ) -> bool {
        if !self.items_req.is_current(req) || self.selected_id != Some(playlist_id) {
            return false;
        }
        self.items_loading = false;
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        self.pl_tail_pos = items.last().map(|i| i.position);
        self.pl_has_more = items.len() >= PLAYLIST_ITEMS_PAGE_LIMIT as usize;
        self.pl_tail_dirty = false;
        self.items_removed_during_load.clear();
        self.items = items;
        self.prefetch_guard.clear();
        true
    }

    pub fn finish_items_err(&mut self, req: GenerationToken) -> bool {
        if !self.items_req.is_current(req) {
            return false;
        }
        self.items_loading = false;
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        true
    }

    pub fn apply_full_items(
        &mut self,
        req: GenerationToken,
        playlist_id: i64,
        items: Vec<PlaylistEntry>,
    ) -> bool {
        if !self.items_req.is_current(req) || self.selected_id != Some(playlist_id) {
            return false;
        }
        self.items_loading = false;
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        self.pl_tail_pos = items.last().map(|i| i.position);
        self.pl_has_more = false;
        self.pl_tail_dirty = false;
        self.items_removed_during_load.clear();
        self.items = items;
        self.prefetch_guard.clear();
        true
    }

    // ---- ページング追加読み込み・全件読込 ----

    /// 次ページ読み込みを開始する（`items_req` は進めない。切替や再読込が来たら自動失効する）。
    pub fn begin_load_more(&mut self, playlist_id: i64) -> Option<(GenerationToken, Option<i64>)> {
        if !self.can_load_more(playlist_id) {
            return None;
        }
        let token = self.items_req.current();
        self.pl_loading_more = true;
        self.pl_loading_more_target = Some((token, playlist_id));
        Some((token, self.pl_tail_pos))
    }

    pub fn apply_load_more(
        &mut self,
        req: GenerationToken,
        playlist_id: i64,
        incoming: Vec<PlaylistEntry>,
    ) -> bool {
        if self.pl_loading_more_target == Some((req, playlist_id)) {
            self.pl_loading_more = false;
            self.pl_loading_more_target = None;
        }
        if !self.items_req.is_current(req) || self.selected_id != Some(playlist_id) {
            return false;
        }
        let has_more = incoming.len() >= PLAYLIST_ITEMS_PAGE_LIMIT as usize;
        let last_pos = incoming.last().map(|i| i.position);
        let filtered: Vec<PlaylistEntry> = incoming
            .into_iter()
            .filter(|i| !self.items_removed_during_load.contains(&i.video_id))
            .collect();
        self.items = merge_unique_playlist_items(&self.items, &filtered);
        if let Some(pos) = last_pos {
            self.pl_tail_pos = Some(pos);
        }
        self.pl_has_more = has_more;
        self.pl_tail_dirty = false;
        self.items_removed_during_load.clear();
        true
    }

    pub fn finish_load_more_err(&mut self, req: GenerationToken) -> bool {
        if self
            .pl_loading_more_target
            .is_some_and(|(active_req, _)| active_req == req)
        {
            self.pl_loading_more = false;
            self.pl_loading_more_target = None;
        }
        self.items_req.is_current(req)
    }

    /// `ensure_all_items_loaded` 用の未取得末尾読み込みを予約する。
    /// すでに全件取得済み（`!pl_has_more`）なら `None` を返す。
    pub fn begin_ensure_all_items(
        &mut self,
        playlist_id: i64,
    ) -> Option<(GenerationToken, Option<i64>)> {
        if self.selected_id != Some(playlist_id) || !self.pl_has_more {
            return None;
        }
        let token = self.items_req.issue();
        Some((token, self.pl_tail_pos))
    }

    pub fn apply_ensure_all_items(
        &mut self,
        req: GenerationToken,
        playlist_id: i64,
        incoming: Vec<PlaylistEntry>,
    ) -> bool {
        if !self.items_req.is_current(req) || self.selected_id != Some(playlist_id) {
            return false;
        }
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        let last_pos = incoming.last().map(|i| i.position);
        let filtered: Vec<PlaylistEntry> = incoming
            .into_iter()
            .filter(|i| !self.items_removed_during_load.contains(&i.video_id))
            .collect();
        self.items = merge_unique_playlist_items(&self.items, &filtered);
        if let Some(pos) = last_pos {
            self.pl_tail_pos = Some(pos);
        }
        self.pl_has_more = false;
        self.pl_tail_dirty = false;
        self.items_removed_during_load.clear();
        true
    }

    // ---- 直列化再取得（refresh_playlists） ----

    pub fn request_list_refresh(&mut self) -> ListRefreshDecision {
        if self.list_reorder_busy {
            self.list_refresh_pending_after_reorder = true;
            return ListRefreshDecision::DeferredUntilListReorderDone;
        }
        if self.list_refresh_running {
            self.list_refresh_again = true;
            return ListRefreshDecision::Coalesced;
        }
        self.list_refresh_running = true;
        self.list_refresh_again = false;
        ListRefreshDecision::Start
    }

    pub fn begin_list_refresh_iteration(&mut self) -> GenerationToken {
        self.list_refresh_again = false;
        self.lists_req.issue()
    }

    pub fn finish_list_refresh_iteration(
        &mut self,
        req: GenerationToken,
        succeeded: bool,
    ) -> ListRefreshStep {
        if !succeeded {
            self.list_refresh_running = false;
            self.list_refresh_again = false;
            return ListRefreshStep::ErrorDone;
        }
        if self.lists_req.is_current(req) {
            self.lists_snapshot_seq = self.lists_snapshot_seq.wrapping_add(1);
            if self.list_refresh_again {
                ListRefreshStep::AppliedAndRepeat
            } else {
                self.list_refresh_running = false;
                ListRefreshStep::AppliedAndDone
            }
        } else {
            ListRefreshStep::StaleRepeat
        }
    }

    // ---- 一覧並べ替え・項目並べ替え ----

    pub fn apply_local_list_move(
        &mut self,
        playlists: &mut Vec<Playlist>,
        from: usize,
        to: usize,
    ) -> bool {
        if from == to || from >= playlists.len() || to >= playlists.len() {
            return false;
        }
        *playlists = move_array_item(playlists, from, to);
        self.lists_req.invalidate();
        true
    }

    /// 一覧並べ替え保存完了時に呼び出し、保留中の `refresh_playlists` があれば `true` を返す。
    pub fn on_list_reorder_finished(&mut self) -> bool {
        self.list_reorder_busy = false;
        self.list_reorder_again = false;
        std::mem::take(&mut self.list_refresh_pending_after_reorder)
    }

    pub fn apply_local_item_move(&mut self, from: usize, to: usize) -> bool {
        if self.items_service_filtered
            || self.reorder_busy
            || self.sort_busy
            || (self.syncing_id.is_some() && self.syncing_id == self.selected_id)
            || from == to
            || from >= self.items.len()
            || to >= self.items.len()
        {
            return false;
        }
        self.items = move_array_item(&self.items, from, to);
        true
    }

    // ---- リモート同期（sync_playlist） ----

    pub fn begin_sync(&mut self, playlist_id: i64) -> Option<(u64, u64)> {
        if !self.can_sync(playlist_id) {
            return None;
        }
        self.syncing_id = Some(playlist_id);
        Some((self.playlist_mut_seq(playlist_id), self.lists_snapshot_seq))
    }

    pub fn should_refresh_lists_after_sync(
        &self,
        playlist_id: i64,
        mut_before: u64,
        snap_before: u64,
    ) -> bool {
        self.playlist_mut_seq(playlist_id) != mut_before || self.lists_snapshot_seq != snap_before
    }

    pub fn commit_direct_sync_snapshot(&mut self) {
        self.lists_req.invalidate();
        self.lists_snapshot_seq = self.lists_snapshot_seq.wrapping_add(1);
    }

    pub fn commit_fallback_sync_timestamp(&mut self) {
        self.lists_req.invalidate();
    }

    pub fn should_reload_items_after_sync(&self, playlist_id: i64, added_count: usize) -> bool {
        self.selected_id == Some(playlist_id)
            && added_count > 0
            && (!self.pl_has_more || self.pl_tail_dirty)
    }

    pub fn sync_reload_page_limit(&self, added_count: usize) -> Option<u32> {
        let prev_len = self.items.len();
        if !self.pl_has_more && added_count <= PLAYLIST_ITEMS_PAGE_LIMIT as usize {
            None
        } else if prev_len == 0 {
            Some(PLAYLIST_ITEMS_PAGE_LIMIT)
        } else {
            Some((prev_len as u32).saturating_add(PLAYLIST_ITEMS_PAGE_LIMIT))
        }
    }

    pub fn apply_sync_reloaded_items(
        &mut self,
        req: GenerationToken,
        playlist_id: i64,
        page_limit: Option<u32>,
        items: Vec<PlaylistEntry>,
    ) -> bool {
        if !self.items_req.is_current(req) || self.selected_id != Some(playlist_id) {
            return false;
        }
        self.items_loading = false;
        self.pl_loading_more = false;
        self.pl_loading_more_target = None;
        self.pl_tail_pos = items.last().map(|i| i.position);
        self.pl_has_more = page_limit.is_some_and(|lim| items.len() >= lim as usize);
        self.pl_tail_dirty = false;
        self.items_removed_during_load.clear();
        self.items = items;
        self.prefetch_guard.clear();
        true
    }

    // ---- 項目削除・Undo 復元 ----

    pub fn apply_remove_item_local(
        &mut self,
        playlist_id: i64,
        video_id: &str,
        removed_pos: i64,
    ) -> RemoveItemOutcome {
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
        let mut lowered_tail_on_remove = false;
        let mut needs_initial_refetch = false;
        if self.selected_id == Some(playlist_id) {
            needs_initial_refetch = self.items_loading;
            self.items_req.invalidate();
            self.items_loading = false;
            if self.pl_loading_more {
                self.items_removed_during_load.insert(video_id.to_string());
            }
            self.items.retain(|i| i.video_id != video_id);
            if let Some(tail) = self.pl_tail_pos {
                if removed_pos >= tail {
                    if self.pl_has_more {
                        self.pl_tail_dirty = true;
                        lowered_tail_on_remove = true;
                    }
                    self.pl_tail_pos = self.items.iter().map(|i| i.position).max();
                }
            }
        }
        RemoveItemOutcome {
            lowered_tail_on_remove,
            needs_initial_refetch,
        }
    }

    pub fn apply_restored_item_local(
        &mut self,
        playlist_id: i64,
        restored: PlaylistEntry,
        removed_pos: i64,
        lowered_tail_on_remove: bool,
        snapshot_before: u64,
        matches_filter: bool,
    ) -> RestoreItemOutcome {
        let refreshed_during_restore = self.lists_snapshot_seq != snapshot_before;
        self.lists_req.invalidate();
        self.bump_playlist_mut(playlist_id);
        self.items_removed_during_load.remove(&restored.video_id);
        let mut needs_initial_refetch = false;
        if matches_filter && self.selected_id == Some(playlist_id) {
            if self.items_loading {
                // 先頭ページ取得進行中の Undo 復元で空一覧へ 1 件のみ差し込むと
                // 先行取得が世代失効して 1 件表示へ固着するため、再取得へ切り替える
                self.items_req.invalidate();
                self.items_loading = false;
                needs_initial_refetch = true;
            } else {
                let already_present = self.items.iter().any(|i| i.video_id == restored.video_id);
                // ページング中に pl_tail_pos より大きい位置へ戻った項目を既読末尾へ差し込むと
                // 未読項目を飛び越えるため、この削除で pl_tail_pos を下げて再取得が起きていない
                // 直後の復元だけを元の位置以下に限定して反映する
                let in_visible_range = !self.pl_has_more
                    || self
                        .pl_tail_pos
                        .is_some_and(|tail| restored.position <= tail)
                    || (lowered_tail_on_remove
                        && self.pl_tail_dirty
                        && restored.position <= removed_pos);
                if !already_present && in_visible_range {
                    self.items_req.invalidate();
                    let pos = restored.position;
                    let at = self
                        .items
                        .iter()
                        .position(|i| i.position > pos)
                        .unwrap_or(self.items.len());
                    self.items.insert(at, restored);
                    if self.pl_tail_pos.is_none_or(|tail| pos > tail) {
                        self.pl_tail_pos = Some(pos);
                    }
                }
            }
        }
        RestoreItemOutcome {
            needs_refresh_lists: refreshed_during_restore,
            needs_initial_refetch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(vid: &str, pos: i64) -> PlaylistEntry {
        PlaylistEntry {
            video_id: vid.to_string(),
            title: format!("Title {vid}"),
            channel_id: Some("UC1".to_string()),
            channel_title: Some("Channel".to_string()),
            thumbnail_url: None,
            position: pos,
            published_at: None,
            import_epoch: Some(1),
        }
    }

    fn sample_playlist(id: i64, name: &str, count: i64) -> Playlist {
        Playlist {
            id,
            name: name.to_string(),
            sort_order: 0,
            item_count: count,
            source_list_id: Some("PL123".to_string()),
            synced_at: None,
        }
    }

    /// PLP-01: `move_array_item` と `merge_unique_playlist_items` の非破壊移動・先勝ち重複除去。
    #[test]
    fn plp_01_move_array_item_and_merge_unique() {
        assert_eq!(move_array_item(&[1, 2, 3, 4], 1, 3), vec![1, 3, 4, 2]);
        assert_eq!(move_array_item(&[1, 2, 3, 4], 3, 0), vec![4, 1, 2, 3]);
        assert_eq!(move_array_item(&[1, 2, 3], 1, 1), vec![1, 2, 3]);
        assert_eq!(move_array_item(&[1, 2, 3], 0, 5), vec![1, 2, 3]);

        let existing = vec![sample_entry("a", 0), sample_entry("b", 1)];
        let incoming = vec![
            sample_entry("b", 10),
            sample_entry("c", 2),
            sample_entry("c", 3),
            sample_entry("d", 4),
        ];
        let merged = merge_unique_playlist_items(&existing, &incoming);
        let ids: Vec<&str> = merged.iter().map(|e| e.video_id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "c", "d"]);
        assert_eq!(merged[1].position, 1);
    }

    /// PLP-02: 相互排他述語（同期・一括ソート/反転・項目並べ替え・一覧並べ替え・追加読込・削除/復元 in-flight）。
    #[test]
    fn plp_02_mutual_exclusion_guards() {
        let mut st = PlaylistTabState::default();
        let req = st.select_playlist(10);
        st.apply_initial_items(req, 10, vec![sample_entry("v1", 0), sample_entry("v2", 1)]);
        st.pl_has_more = true;

        assert!(st.can_sync(10));
        assert!(st.can_bulk_op(10));
        assert!(st.can_move_item(0, 1));
        assert!(!st.can_move_item(0, -1));
        assert!(st.can_remove_item(10, "v1"));
        assert!(st.can_load_more(10));

        // 同期中はソート・反転・項目移動・削除・追加読込をすべて抑止する
        let (m0, s0) = st.begin_sync(10).unwrap();
        assert!(!st.can_sync(10));
        assert!(!st.can_bulk_op(10));
        assert!(!st.can_move_item(0, 1));
        assert!(!st.can_remove_item(10, "v1"));
        assert!(!st.can_load_more(10));
        assert!(!st.should_refresh_lists_after_sync(10, m0, s0));
        st.syncing_id = None;

        // 削除/復元 in-flight 中は同一項目の二重操作と当該プレイリストの同期を抑止し、他プレイリストは阻害しない
        let p_other = st
            .item_mut_in_flight
            .try_acquire((20, "v9".to_string()))
            .expect("acquire other");
        assert!(st.can_sync(10));
        let p_target = st
            .item_mut_in_flight
            .try_acquire((10, "v1".to_string()))
            .expect("acquire target");
        assert!(!st.can_remove_item(10, "v1"));
        assert!(st.can_remove_item(10, "v2"));
        assert!(!st.can_sync(10));
        drop(p_target);
        drop(p_other);

        // reorder_busy 中は同期・追加読込・項目移動を抑止する
        st.reorder_busy = true;
        assert!(!st.can_sync(10));
        assert!(!st.can_load_more(10));
        assert!(!st.can_move_item(0, 1));
        st.reorder_busy = false;

        // play_queue_busy 中は同期・一括操作・追加読込・項目移動を抑止する
        let pq_permit = st.play_queue_busy.try_acquire(()).expect("play_queue_busy");
        assert!(!st.can_sync(10));
        assert!(!st.can_bulk_op(10));
        assert!(!st.can_load_more(10));
        assert!(!st.can_move_item(0, 1));
        pq_permit.release();
        assert!(st.can_bulk_op(10));

        // sort_busy 中は同期・一括操作・項目移動を抑止する
        st.sort_busy = true;
        assert!(!st.can_sync(10));
        assert!(!st.can_bulk_op(10));
        assert!(!st.can_move_item(0, 1));
        st.sort_busy = false;

        // list_reorder_busy 中は一覧移動を抑止し refresh_playlists も保留する
        st.list_reorder_busy = true;
        assert!(!st.can_move_list(0, 1, 2));
        assert_eq!(
            st.request_list_refresh(),
            ListRefreshDecision::DeferredUntilListReorderDone
        );
        assert!(st.on_list_reorder_finished());
        assert!(st.can_move_list(0, 1, 2));
    }

    /// PLP-03: 更新世代（`playlist_mut_seq`）・スナップショット世代（`lists_snapshot_seq`）・直列化再取得。
    #[test]
    fn plp_03_generations_and_serialized_refresh() {
        let mut st = PlaylistTabState::default();
        assert_eq!(st.request_list_refresh(), ListRefreshDecision::Start);
        let req1 = st.begin_list_refresh_iteration();
        // 実行中の追加要求は Coalesced になり、完了後に AppliedAndRepeat を返す
        assert_eq!(st.request_list_refresh(), ListRefreshDecision::Coalesced);
        assert_eq!(
            st.finish_list_refresh_iteration(req1, true),
            ListRefreshStep::AppliedAndRepeat
        );
        assert_eq!(st.lists_snapshot_seq, 1);

        // 2 周目の実行中に他操作が lists_req を進めたら StaleRepeat になる
        let req2 = st.begin_list_refresh_iteration();
        let gen5 = st.begin_rename(5);
        assert!(st.on_playlist_renamed(5, gen5));
        assert_eq!(
            st.finish_list_refresh_iteration(req2, true),
            ListRefreshStep::StaleRepeat
        );
        assert_eq!(st.lists_snapshot_seq, 1);

        let req3 = st.begin_list_refresh_iteration();
        assert_eq!(
            st.finish_list_refresh_iteration(req3, true),
            ListRefreshStep::AppliedAndDone
        );
        assert_eq!(st.lists_snapshot_seq, 2);
        assert!(!st.list_refresh_running);
    }

    /// PLP-04: ページングカーソル（`pl_tail_pos`・`pl_has_more`・`pl_tail_dirty`）・Undo 範囲判定・`ensure_all_items_loaded`。
    #[test]
    fn plp_04_cursor_dirty_tracking_and_undo_restore() {
        let mut st = PlaylistTabState::default();
        let req = st.select_playlist(7);
        let page1: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("v{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req, 7, page1));
        assert!(st.pl_has_more);
        assert_eq!(st.pl_tail_pos, Some(99));
        assert!(!st.pl_tail_dirty);

        // pl_has_more == true で末尾（pos=99）を削除すると pl_tail_dirty = true、pl_tail_pos = 98 になる
        let snap_before = st.lists_snapshot_seq;
        let out = st.apply_remove_item_local(7, "v099", 99);
        assert!(out.lowered_tail_on_remove);
        assert!(!out.needs_initial_refetch);
        assert!(st.pl_tail_dirty);
        assert_eq!(st.pl_tail_pos, Some(98));
        assert!(st.should_reload_items_after_sync(7, 1));

        // 直後の Undo 復元で pos=99 に戻ると表示一覧へ復帰し pl_tail_pos も 99 へ戻る
        let rest_out =
            st.apply_restored_item_local(7, sample_entry("v099", 99), 99, true, snap_before, true);
        assert!(!rest_out.needs_refresh_lists);
        assert_eq!(st.items.len(), 100);
        assert_eq!(st.pl_tail_pos, Some(99));

        // 末尾の埋まった別位置（pos=150）へ復元された場合は未読を飛び越えないためローカル挿入しない
        let out2 = st.apply_remove_item_local(7, "v099", 99);
        assert!(out2.lowered_tail_on_remove);
        let _ =
            st.apply_restored_item_local(7, sample_entry("v099", 150), 99, true, snap_before, true);
        assert_eq!(st.items.len(), 99);

        // ensure_all_items_loaded は pl_has_more == true なら req と tail_pos を返し、反映後に pl_has_more = false
        let (all_req, after) = st.begin_ensure_all_items(7).unwrap();
        assert_eq!(after, Some(98));
        assert!(st.apply_ensure_all_items(
            all_req,
            7,
            vec![sample_entry("v100", 100), sample_entry("v101", 101)]
        ));
        assert!(!st.pl_has_more);
        assert!(!st.pl_tail_dirty);
        assert_eq!(st.pl_tail_pos, Some(101));
        assert!(st.begin_ensure_all_items(7).is_none());
    }

    /// PLP-05: WAL 読取と削除・Undo 復元の競合防御（追加読み込み中除外集合・先頭読込中再取得・対象消滅時リネーム解除）。
    #[test]
    fn plp_05_wal_load_more_exclusion_and_stale_rename_reset() {
        let mut st = PlaylistTabState::default();
        let req = st.select_playlist(3);
        // 先頭読込進行中に削除が発生した場合は needs_initial_refetch == true かつ先行 req は失効
        let rm = st.apply_remove_item_local(3, "v1", 0);
        assert!(rm.needs_initial_refetch);
        assert!(!st.apply_initial_items(req, 3, vec![sample_entry("v1", 0)]));

        let req2 = st.select_playlist(3);
        let page: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("p{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req2, 3, page));

        // 追加読み込み進行中に削除された動画は遅延次ページ応答で復活しない
        let (lm_req, _) = st.begin_load_more(3).unwrap();
        assert!(st.pl_loading_more);
        st.items_removed_during_load.insert("p100".to_string());
        assert!(st.apply_load_more(
            lm_req,
            3,
            vec![sample_entry("p100", 100), sample_entry("p101", 101)]
        ));
        assert!(!st.items.iter().any(|e| e.video_id == "p100"));
        assert!(st.items.iter().any(|e| e.video_id == "p101"));

        // リネーム対象が一覧から消滅したら clear_stale_renaming_id で解除される
        let lists = vec![sample_playlist(1, "A", 0), sample_playlist(2, "B", 0)];
        st.renaming_id = Some(2);
        assert!(st.is_renaming_target_existing(&lists));
        assert!(!st.clear_stale_renaming_id(&lists));
        let shrunk = vec![sample_playlist(1, "A", 0)];
        assert!(!st.is_renaming_target_existing(&shrunk));
        assert!(st.clear_stale_renaming_id(&shrunk));
        assert_eq!(st.renaming_id, None);
    }

    /// PLP-06: 先頭ページ取得進行中（`items_loading == true`）の Undo 復元は 1 件固着せず先頭再取得を要求する。
    #[test]
    fn plp_06_undo_restore_during_items_loading_requests_initial_refetch() {
        let mut st = PlaylistTabState::default();
        let req1 = st.select_playlist(12);
        assert!(st.items_loading);
        assert!(st.items.is_empty());

        let snap_before = st.lists_snapshot_seq;
        let out =
            st.apply_restored_item_local(12, sample_entry("v001", 0), 0, false, snap_before, true);
        assert!(out.needs_initial_refetch);
        assert!(!st.items_loading);
        assert!(st.items.is_empty());
        // 先行取得 req1 は世代失効しているため古い応答は破棄される
        assert!(!st.apply_initial_items(req1, 12, vec![sample_entry("stale", 0)]));

        // 再発行された先頭ページ取得が全件・次ページフラグを正しく反映する
        let req2 = st.select_playlist(12);
        let page: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("v{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req2, 12, page));
        assert_eq!(st.items.len(), PLAYLIST_ITEMS_PAGE_LIMIT as usize);
        assert!(st.pl_has_more);
    }

    /// PLP-07: インラインリネームの編集世代が別プレイリスト編集への切替後に先行完了から新編集状態を保護する。
    #[test]
    fn plp_07_rename_edit_gen_protects_switched_rename_session() {
        let mut st = PlaylistTabState::default();
        let gen_p1 = st.begin_rename(1);
        st.renaming_submitting = true;

        // P1 送信中に P2 の編集へ切り替わる
        let gen_p2 = st.begin_rename(2);
        assert_ne!(gen_p1, gen_p2);
        assert_eq!(st.renaming_id, Some(2));
        assert!(!st.renaming_submitting);

        // P1 の完了が届いても P2 の編集状態は解除されず false を返す
        assert!(!st.on_playlist_renamed(1, gen_p1));
        assert_eq!(st.renaming_id, Some(2));
        assert!(st.renaming_edit_gen.is_current(gen_p2));

        // P2 自身の世代で完了すれば解除され true を返す
        assert!(st.on_playlist_renamed(2, gen_p2));
        assert_eq!(st.renaming_id, None);
    }

    /// PLP-08: `reset_for_import` がリネーム編集世代・項目取得世代を進め、選択中プレイリストと項目をクリアする。
    #[test]
    fn plp_08_reset_for_import_clears_selection_items_and_bumps_generations() {
        let mut st = PlaylistTabState::default();
        let req = st.select_playlist(1);
        assert!(st.apply_initial_items(req, 1, vec![sample_entry("old1", 0)]));
        let gen_before = st.begin_rename(1);
        st.renaming_submitting = true;

        st.reset_for_import();

        assert_eq!(st.selected_id, None);
        assert_eq!(st.renaming_id, None);
        assert!(!st.renaming_submitting);
        assert!(!st.renaming_edit_gen.is_current(gen_before));
        assert!(st.items.is_empty());
        // インポート前の進行中リネーム完了や項目取得応答は世代不一致で拒否される
        assert!(!st.on_playlist_renamed(1, gen_before));
        assert!(!st.apply_initial_items(req, 1, vec![sample_entry("stale", 0)]));
    }

    /// PLP-09: 旧世代または別プレイリストの `apply_load_more` / `finish_load_more_err` が進行中の `pl_loading_more` を誤解除しない。
    #[test]
    fn plp_09_stale_load_more_completion_preserves_pl_loading_more() {
        let mut st = PlaylistTabState::default();
        let req1 = st.select_playlist(1);
        let page1: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("a{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req1, 1, page1));
        let (stale_req, _) = st.begin_load_more(1).unwrap();
        assert!(st.pl_loading_more);

        // プレイリスト 2 へ切り替えて先頭取得後に次ページ読込を開始
        let req2 = st.select_playlist(2);
        let page2: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("b{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req2, 2, page2));
        let (active_req, _) = st.begin_load_more(2).unwrap();
        assert!(st.pl_loading_more);

        // 旧プレイリスト 1 の遅延応答・エラー応答・別プレイリスト ID 指定はいずれも拒否され pl_loading_more を維持する
        assert!(!st.apply_load_more(stale_req, 1, vec![sample_entry("old", 99)]));
        assert!(st.pl_loading_more);
        assert!(!st.apply_load_more(active_req, 1, vec![sample_entry("wrong_pl", 99)]));
        assert!(st.pl_loading_more);
        assert!(!st.finish_load_more_err(stale_req));
        assert!(st.pl_loading_more);

        // 最新世代かつ選択中プレイリストの完了時のみ pl_loading_more が解除される
        assert!(st.finish_load_more_err(active_req));
        assert!(!st.pl_loading_more);
    }

    /// PLP-10: 同一プレイリスト選択中の `items_req` 加算操作で進行中 `load_more` が失効しても `pl_loading_more` が固着しない。
    #[test]
    fn plp_10_same_playlist_stale_load_more_releases_loading_flag() {
        let mut st = PlaylistTabState::default();
        let req1 = st.select_playlist(1);
        let page1: Vec<PlaylistEntry> = (0..PLAYLIST_ITEMS_PAGE_LIMIT as i64)
            .map(|i| sample_entry(&format!("v{i:03}"), i))
            .collect();
        assert!(st.apply_initial_items(req1, 1, page1.clone()));

        // 1. 項目削除で items_req が進んだ後に旧 load_more が完了すると、false を返しつつ pl_loading_more を解除する
        let (lm_req1, _) = st.begin_load_more(1).unwrap();
        assert!(st.pl_loading_more);
        let _ = st.apply_remove_item_local(1, "v000", 0);
        assert!(!st.apply_load_more(lm_req1, 1, vec![sample_entry("p2", 100)]));
        assert!(!st.pl_loading_more);
        assert!(st.can_load_more(1));

        // 2. begin_ensure_all_items で items_req が進んだ後に旧 load_more がエラー終了しても pl_loading_more を解除する
        let (lm_req2, _) = st.begin_load_more(1).unwrap();
        assert!(st.pl_loading_more);
        let _ = st.begin_ensure_all_items(1).unwrap();
        assert!(!st.finish_load_more_err(lm_req2));
        assert!(!st.pl_loading_more);
        assert!(st.can_load_more(1));

        // 3. 外部の直接 items_req 加算（一括ソート・同期リロード等）で失効し、再同期後に新 load_more が始まった場合は
        //    旧応答が新しい pl_loading_more を誤解除しない
        let (lm_req3, _) = st.begin_load_more(1).unwrap();
        let sync_req = st.items_req.issue();
        assert!(st.apply_sync_reloaded_items(sync_req, 1, Some(100), page1));
        assert!(!st.pl_loading_more);
        let (lm_req4, _) = st.begin_load_more(1).unwrap();
        assert!(st.pl_loading_more);
        assert!(!st.apply_load_more(lm_req3, 1, vec![sample_entry("stale", 100)]));
        assert!(st.pl_loading_more);
        assert!(st.apply_load_more(lm_req4, 1, vec![sample_entry("fresh", 100)]));
        assert!(!st.pl_loading_more);
    }

    /// PLP-11: サービス絞り込みと一致しない Undo 復元（`matches_filter = false`）は
    /// 表示中 `items` / `pl_tail_pos` / 進行中の `items_loading` を汚染・失効させない（#703）。
    #[test]
    fn plp_11_undo_restore_skips_local_insert_when_filtered_out() {
        let mut st = PlaylistTabState::default();
        let req = st.select_playlist(9);
        assert!(st.apply_initial_items(req, 9, vec![sample_entry("yt000000001", 0)]));
        st.items_service_filtered = true;
        st.items_removed_during_load
            .insert("tw:vod:1001".to_string());
        let snap_before = st.lists_snapshot_seq;
        let mut_before = st.playlist_mut_seq(9);

        let out = st.apply_restored_item_local(
            9,
            sample_entry("tw:vod:1001", 1),
            1,
            false,
            snap_before,
            false,
        );
        assert!(!out.needs_initial_refetch);
        assert_eq!(st.items.len(), 1);
        assert_eq!(st.items[0].video_id, "yt000000001");
        assert_eq!(st.pl_tail_pos, Some(0));
        assert!(st.items_removed_during_load.is_empty());
        assert_eq!(st.playlist_mut_seq(9), mut_before.wrapping_add(1));

        // 先頭ページ取得進行中にフィルタ外項目を復元しても進行中リクエストを失効させない
        let req_load = st.select_playlist(9);
        assert!(st.items_loading);
        let out_loading = st.apply_restored_item_local(
            9,
            sample_entry("tw:vod:2002", 2),
            2,
            false,
            snap_before,
            false,
        );
        assert!(!out_loading.needs_initial_refetch);
        assert!(st.items_loading);
        assert!(st.items_req.is_current(req_load));
        assert!(st.items.is_empty());
    }
}
