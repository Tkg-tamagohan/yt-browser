//! 連続再生キュー・ループ・永続化ガードの純粋ロジックおよびインメモリ状態機械
//! （FR-10・FR-16・FR-20・FR-26・FR-29・FR-30・FR-45〜FR-48・FR-94・FR-95）。
//!
//! 非同期 I/O（`player_set_queue` / `queue_save` / `queue_playlist_*`）は戻り値の意図型
//! （`QueueMutationEffects` 等）として分離し、すべての競合防御・寿命ルール・ガード遷移を
//! 単体テストで決定論的に検証できるようにする。

mod pure;
mod store_lifecycle;
mod store_ops;
#[cfg(test)]
mod tests;
mod types;

use std::collections::{BTreeMap, HashMap, HashSet};

pub use ytb_core::workflow::queue::MAX_QUEUE_ITEMS;

pub use pure::{
    apply_invalidated_add_targets, apply_player_media_title_to_queue, is_fallback_title,
    is_pending_queue_add_current, next_rand_unit, persist_items_of, pop_valid_pending_queue_add,
    queue_clear_gen_for, record_deferred_playlist_persist, should_emit_player_ended_toast,
    should_persist_playlist_queue,
};
#[cfg(test)]
pub use pure::{
    arm_plan_for, head_playing_after_remove, index_after_move, index_after_remove,
    index_after_stop, invalidate_pending_queue_adds, queue_end_outcome, reconcile_index,
    resolve_add_target, restored_index, restored_playlist_index, shuffle_tail,
    smtc_nav_availability_for, smtc_step_target_index,
};
#[cfg(test)]
pub use types::{ArmPlan, QueueEndOutcome, QueueLimitError};
pub use types::{
    ArmTarget, LoopMode, PendingQueueAdd, PersistJob, PlaylistPersistOp, QueueEffects, QueueEntry,
    QueueItemMeta, QueueKey, QueuePanelSideTab, QueueState, SavePlaylistInputState,
};

// =============================================================================
// QueueStore（全キュー・ループ・世代・インポートガードの統合インメモリ状態）
// =============================================================================

/// キュー・ループ・メタ・武装世代・インポートガードを束ねる状態機械。
#[derive(Debug)]
pub struct QueueStore {
    uid_counter: i64,
    queues: BTreeMap<QueueKey, QueueState>,
    meta: HashMap<String, QueueItemMeta>,
    loop_modes: HashMap<u32, LoopMode>,
    standalone_loop_entries: HashMap<u32, QueueEntry>,
    armed_seqs: HashMap<u32, u64>,
    rearm_pending: HashSet<u32>,
    playlist_persist_gen: u64,
    playlist_import_suspended: bool,
    deferred_playlist_persists: BTreeMap<i64, PlaylistPersistOp>,
    pub panel_open: bool,
    panel_selected: QueueKey,
    pub panel_side_tab: Option<QueuePanelSideTab>,
}

impl Default for QueueStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QueueStore {
    pub fn new() -> Self {
        let mut queues = BTreeMap::new();
        queues.insert(None, QueueState::new(None, ""));
        Self {
            uid_counter: 0,
            queues,
            meta: HashMap::new(),
            loop_modes: HashMap::new(),
            standalone_loop_entries: HashMap::new(),
            armed_seqs: HashMap::new(),
            rearm_pending: HashSet::new(),
            playlist_persist_gen: 0,
            playlist_import_suspended: false,
            deferred_playlist_persists: BTreeMap::new(),
            panel_open: false,
            panel_selected: None,
            panel_side_tab: None,
        }
    }

    pub fn next_uid(&mut self) -> i64 {
        self.uid_counter += 1;
        self.uid_counter
    }

    pub fn new_entry(&mut self, video_id: impl Into<String>) -> QueueEntry {
        let uid = self.next_uid();
        QueueEntry {
            uid,
            video_id: video_id.into(),
        }
    }

    pub fn queues(&self) -> &BTreeMap<QueueKey, QueueState> {
        &self.queues
    }

    pub fn queue_at(&self, key: QueueKey) -> Option<&QueueState> {
        self.queues.get(&key)
    }

    /// 指定プレイリストのキューが現在再生中で、かつ `video_id` を再生位置として保持中か。
    /// 先頭再生中項目の削除直後（`playing_current == false`）は次項目を再生中扱いしない。
    pub fn is_playlist_playing_at(&self, playlist_id: i64, video_id: &str) -> bool {
        self.queues
            .get(&Some(playlist_id))
            .filter(|q| q.instance_id.is_some() && q.playing_current)
            .and_then(|q| q.items.get(q.index))
            .is_some_and(|e| e.video_id == video_id)
    }

    pub fn temp_queue(&self) -> &QueueState {
        self.queues.get(&None).unwrap_or_else(|| {
            tracing::warn!("一時キューエントリが欠落しているため空の一時キューを返します");
            static EMPTY: std::sync::OnceLock<QueueState> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| QueueState::new(None, ""))
        })
    }

    /// 選択中タブの実効キー（実在キー検証込み。消滅済みなら一時キュー `None` を返す）。
    pub fn selected_panel(&self) -> QueueKey {
        if self.queues.contains_key(&self.panel_selected) {
            self.panel_selected
        } else {
            None
        }
    }

    /// 選択中タブの実効キー（`selected_panel` の別名）。
    pub fn selected_queue_key(&self) -> QueueKey {
        self.selected_panel()
    }

    /// パネルの選択中タブを更新する。存在しないキーが渡された場合は一時キュー `None` へ正規化する。
    pub fn set_selected_panel(&mut self, key: QueueKey) -> QueueKey {
        self.panel_selected = if self.queues.contains_key(&key) {
            key
        } else {
            None
        };
        self.panel_selected
    }

    /// 選択中タブが消滅済みキューを指していれば一時キュー `None` へ戻し、変更が発生したら `true` を返す。
    pub fn reconcile_selected_panel(&mut self) -> bool {
        if self.panel_selected.is_some() && !self.queues.contains_key(&self.panel_selected) {
            self.panel_selected = None;
            true
        } else {
            false
        }
    }

    /// 指定インスタンスを背負っているキューのキーを返す。
    pub fn queue_key_of_instance(&self, instance_id: u32) -> Option<QueueKey> {
        self.queues
            .iter()
            .find_map(|(&key, q)| (q.instance_id == Some(instance_id)).then_some(key))
    }

    pub fn loop_mode(&self, instance_id: u32) -> LoopMode {
        self.loop_modes
            .get(&instance_id)
            .copied()
            .unwrap_or(LoopMode::None)
    }

    pub fn armed_seq(&self, instance_id: u32) -> u64 {
        self.armed_seqs.get(&instance_id).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub fn is_rearm_pending(&self, instance_id: u32) -> bool {
        self.rearm_pending.contains(&instance_id)
    }

    #[cfg(test)]
    pub fn playlist_persist_gen(&self) -> u64 {
        self.playlist_persist_gen
    }

    #[cfg(test)]
    pub fn is_playlist_import_suspended(&self) -> bool {
        self.playlist_import_suspended
    }

    pub fn should_persist_playlist(&self, captured_gen: u64) -> bool {
        should_persist_playlist_queue(
            captured_gen,
            self.playlist_persist_gen,
            self.playlist_import_suspended,
        )
    }

    /// キュー項目の表示メタへの参照を引く（未登録時は `None`、ゼロクローン）。
    pub fn meta_ref(&self, video_id: &str) -> Option<&QueueItemMeta> {
        self.meta.get(video_id)
    }

    /// キュー項目の表示タイトルへの参照を引く（未登録時は `video_id` を返す、ゼロクローン）。
    pub fn title_of<'a>(&'a self, video_id: &'a str) -> &'a str {
        self.meta
            .get(video_id)
            .map_or(video_id, |m| m.title.as_str())
    }

    /// キュー項目の表示メタを引く。未登録は `video_id` をタイトル代わりにする。
    pub fn meta_of(&self, video_id: &str) -> QueueItemMeta {
        self.meta
            .get(video_id)
            .cloned()
            .unwrap_or_else(|| QueueItemMeta {
                title: video_id.to_string(),
                channel_title: None,
                thumbnail_url: None,
            })
    }

    fn prune_meta(&mut self) {
        let mut used: HashSet<&str> = HashSet::new();
        for q in self.queues.values() {
            for e in &q.items {
                used.insert(e.video_id.as_str());
            }
        }
        let unused: Vec<String> = self
            .meta
            .keys()
            .filter(|id| !used.contains(id.as_str()))
            .cloned()
            .collect();
        for id in unused {
            self.meta.remove(&id);
        }
    }

    fn build_temp_persist_job(&self) -> PersistJob {
        let q = self.temp_queue();
        let items = persist_items_of(&q.items, |vid| self.meta_of(vid));
        PersistJob::SaveTemp {
            items,
            current_index: q.index as i64,
        }
    }

    fn build_playlist_persist_job(
        &mut self,
        playlist_id: i64,
        op: PlaylistPersistOp,
    ) -> Option<PersistJob> {
        if self.playlist_import_suspended {
            record_deferred_playlist_persist(&mut self.deferred_playlist_persists, playlist_id, op);
            return None;
        }
        Some(PersistJob::Playlist {
            playlist_id,
            op,
            gen: self.playlist_persist_gen,
        })
    }

    fn persist_for_key(&mut self, key: QueueKey, fx: &mut QueueEffects) {
        match key {
            None => fx.push_persist(self.build_temp_persist_job()),
            Some(pid) => {
                if let Some(q) = self.queues.get(&Some(pid)) {
                    let op = PlaylistPersistOp::Save {
                        current_index: q.index as i64,
                    };
                    if let Some(job) = self.build_playlist_persist_job(pid, op) {
                        fx.push_persist(job);
                    }
                }
            }
        }
    }
}
