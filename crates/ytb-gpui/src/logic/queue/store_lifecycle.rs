//! `QueueStore` の SMTC ナビ・ループ切替・武装応答・終了回収・インポートガード。

use std::collections::HashSet;

use ytb_core::model::PlayerEnded;
use ytb_core::ports::MediaTransportAction;

use super::pure::{
    arm_plan_for, flush_deferred_playlist_persists, queue_end_outcome, reconcile_index,
    smtc_nav_availability_for, smtc_step_target_index,
};
use super::types::{
    ArmPlan, ArmTarget, LoopMode, PersistJob, QueueEffects, QueueEndOutcome, QueueEntry, QueueKey,
    QueueStepTarget,
};
use super::QueueStore;

impl QueueStore {
    /// 指定インスタンスにおける SMTC の `(can_next, can_previous)` を返す（Issue #514）。
    /// 単発再生（キュー非所属）は `(false, false)`、`LoopMode::All` かつ 2 件以上なら `(true, true)`。
    pub fn smtc_nav_availability(&self, instance_id: u32) -> (bool, bool) {
        let Some(key) = self.queue_key_of_instance(instance_id) else {
            return (false, false);
        };
        let Some(q) = self.queues.get(&key) else {
            return (false, false);
        };
        smtc_nav_availability_for(
            q.items.len(),
            q.index,
            self.loop_mode(instance_id),
            q.playing_current,
        )
    }

    /// 指定インスタンスに対する SMTC 次曲・前曲アクションの遷移先項目を返す（Issue #514）。
    pub fn smtc_step_target(
        &self,
        instance_id: u32,
        action: MediaTransportAction,
    ) -> Option<QueueStepTarget> {
        let key = self.queue_key_of_instance(instance_id)?;
        let q = self.queues.get(&key)?;
        let target_index = smtc_step_target_index(
            q.items.len(),
            q.index,
            self.loop_mode(instance_id),
            q.playing_current,
            action,
        )?;
        let entry = q.items.get(target_index)?;
        Some(QueueStepTarget {
            key,
            target_index,
            target_uid: entry.uid,
            target_video_id: entry.video_id.clone(),
        })
    }

    /// SMTC 操作による `player_switch` 成功後にキュー位置を更新し、永続化と再武装を積む。
    pub fn apply_smtc_step_switched(
        &mut self,
        key: QueueKey,
        instance_id: u32,
        target_uid: i64,
        target_video_id: &str,
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let Some(q) = self.queues.get_mut(&key) else {
            return fx;
        };
        if q.instance_id != Some(instance_id) || q.items.is_empty() {
            return fx;
        }
        if let Some(pos) = q.items.iter().position(|item| item.uid == target_uid) {
            q.index = pos;
            q.playing_current = true;
        } else {
            q.index = q.index.min(q.items.len() - 1);
            q.playing_current = false;
        }
        self.persist_for_key(key, &mut fx);
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: false,
            override_video_id: Some(target_video_id.to_string()),
        });
        fx
    }

    /// キュー外単独ループ用の `QueueEntry` を取得（同一動画なら同じ `uid` を維持、FR-95）。
    pub fn standalone_loop_entry(&mut self, instance_id: u32, video_id: &str) -> QueueEntry {
        if let Some(existing) = self.standalone_loop_entries.get(&instance_id) {
            if existing.video_id == video_id {
                return existing.clone();
            }
        }
        let entry = self.new_entry(video_id);
        self.standalone_loop_entries
            .insert(instance_id, entry.clone());
        entry
    }

    fn set_loop_mode(&mut self, instance_id: u32, mode: LoopMode) {
        if mode == LoopMode::None {
            self.loop_modes.remove(&instance_id);
            self.standalone_loop_entries.remove(&instance_id);
        } else {
            self.loop_modes.insert(instance_id, mode);
        }
    }

    /// インスタンス終了・クローズ時にループ状態を外す。
    pub fn clear_loop(&mut self, instance_id: u32) {
        self.standalone_loop_entries.remove(&instance_id);
        self.loop_modes.remove(&instance_id);
    }

    /// 実行時点の最新意図から武装計画を作る。
    /// `playing_video_id` には現在そのインスタンスで再生中の動画 ID（`cards.get(id)` 等）を渡す。
    pub fn latest_plan(&mut self, instance_id: u32, playing_video_id: Option<&str>) -> ArmPlan {
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            if let Some(q) = self.queues.get(&key) {
                return arm_plan_for(
                    self.loop_mode(instance_id),
                    &q.items,
                    q.index,
                    q.playing_current,
                );
            }
        }
        if self.loop_mode(instance_id) == LoopMode::None {
            return ArmPlan::empty();
        }
        match playing_video_id {
            Some(vid) if !vid.is_empty() => ArmPlan {
                items: vec![self.standalone_loop_entry(instance_id, vid)],
                loop_all: true,
            },
            _ => ArmPlan {
                items: Vec::new(),
                loop_all: true,
            },
        }
    }

    /// `player_set_queue` の戻り値（`applied`）を処理する。
    /// 世代ずれ拒否かつ観測世代が既に進んでいる場合は即時再武装が必要（戻り値 `true`）。
    pub fn on_arm_applied(&mut self, instance_id: u32, sent_seq: u64, applied: bool) -> bool {
        if applied {
            self.rearm_pending.remove(&instance_id);
            return false;
        }
        self.rearm_pending.insert(instance_id);
        self.armed_seq(instance_id) > sent_seq
    }

    /// `player_set_queue` がエラーで失敗した場合のクリーンアップ。
    pub fn on_arm_error(&mut self, instance_id: u32, is_cycle_loop: bool) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            if self
                .queues
                .get(&key)
                .is_some_and(|q| q.instance_id == Some(instance_id))
            {
                let discard_fx = self.discard_queue(key);
                // 既に存在しないインスタンスへの detach 武装は不要
                fx.merge_discard(discard_fx, false);
            }
        }
        if is_cycle_loop {
            self.clear_loop(instance_id);
        }
        fx
    }

    /// ループ状態を なし → 全体 → 1 項目 へ切り替える（仕様決定 AA）。
    pub fn cycle_loop(&mut self, instance_id: u32) -> QueueEffects {
        let next = self.loop_mode(instance_id).next();
        self.set_loop_mode(instance_id, next);
        let mut fx = QueueEffects::default();
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: true,
            override_video_id: None,
        });
        fx
    }

    /// `player://ended` イベントのハンドリング。
    pub fn on_player_ended(&mut self, ev: &PlayerEnded) -> QueueEffects {
        let mut fx = QueueEffects::default();
        self.armed_seqs.insert(ev.instance_id, ev.armed_seq);
        let key = self.queue_key_of_instance(ev.instance_id);

        if !ev.continued {
            if let Some(k) = key {
                let outcome = self.queues.get(&k).map(|q| {
                    queue_end_outcome(q.playlist_id, &ev.reason, &q.items, q.index, &ev.video_id)
                });
                if outcome == Some(QueueEndOutcome::Reset) {
                    if let Some(q) = self.queues.get_mut(&k) {
                        q.instance_id = None;
                        q.index = 0;
                        q.playing_current = true;
                    }
                    self.persist_for_key(k, &mut fx);
                } else {
                    let discard_fx = self.discard_queue(k);
                    // インスタンスがすでに閉じている場合は detach 武装をスキップ
                    fx.merge_discard(discard_fx, !ev.closed);
                }
            }
            if ev.closed {
                self.clear_loop(ev.instance_id);
                self.armed_seqs.remove(&ev.instance_id);
                self.rearm_pending.remove(&ev.instance_id);
            }
            return fx;
        }

        if let Some(k) = key {
            if let Some(q) = self.queues.get_mut(&k) {
                q.index = reconcile_index(&q.items, q.index, ev.continued_uid);
                if let Some(cuid) = ev.continued_uid {
                    if q.items.get(q.index).is_some_and(|item| item.uid == cuid) {
                        q.playing_current = true;
                    }
                }
            }
            self.persist_for_key(k, &mut fx);
            if self.rearm_pending.contains(&ev.instance_id) {
                fx.push_arm(ArmTarget::Latest {
                    instance_id: ev.instance_id,
                    is_cycle_loop: false,
                    override_video_id: None,
                });
            }
            return fx;
        }

        // キュー外インスタンスで未反映意図があるときだけ再適用（実際に読まれた continued_video_id を優先）
        if self.rearm_pending.contains(&ev.instance_id) {
            let vid = ev
                .continued_video_id
                .clone()
                .unwrap_or_else(|| ev.video_id.clone());
            fx.push_arm(ArmTarget::Latest {
                instance_id: ev.instance_id,
                is_cycle_loop: false,
                override_video_id: Some(vid),
            });
        }
        fx
    }

    /// `player://closed` 時の後始末。
    pub fn on_player_closed(&mut self, instance_id: u32) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            let discard_fx = self.discard_queue(key);
            fx.merge_discard(discard_fx, false);
        }
        self.clear_loop(instance_id);
        self.armed_seqs.remove(&instance_id);
        self.rearm_pending.remove(&instance_id);
        fx
    }

    /// `Lagged` 復帰時に生存していないインスタンス紐付けを掃除する。
    pub fn retain_live_instances(&mut self, live_ids: &HashSet<u32>) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let dead_keys: Vec<QueueKey> = self
            .queues
            .iter()
            .filter_map(|(&k, q)| q.instance_id.filter(|id| !live_ids.contains(id)).map(|_| k))
            .collect();
        for key in dead_keys {
            let discard_fx = self.discard_queue(key);
            fx.merge_discard(discard_fx, false);
        }
        self.loop_modes.retain(|id, _| live_ids.contains(id));
        self.standalone_loop_entries
            .retain(|id, _| live_ids.contains(id));
        self.armed_seqs.retain(|id, _| live_ids.contains(id));
        self.rearm_pending.retain(|id| live_ids.contains(id));
        fx
    }

    // =========================================================================
    // 将来の data_import 連携用ガード（FR-94、仕様決定 DX）
    // =========================================================================

    /// データインポート開始前のガードを有効化する（呼び出し側で進行中永続化チェーンを drain する）。
    pub fn begin_import_queue_guard(&mut self) {
        self.playlist_import_suspended = true;
        self.playlist_persist_gen += 1;
        self.deferred_playlist_persists.clear();
    }

    /// データインポート終了時のガード解除。
    /// `committed == false` のときは保留分を再送出ジョブとして返す。
    pub fn end_import_queue_guard(&mut self, committed: bool) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if !self.playlist_import_suspended {
            return fx;
        }
        self.playlist_import_suspended = false;
        let to_replay =
            flush_deferred_playlist_persists(&mut self.deferred_playlist_persists, committed);
        if !committed {
            let gen = self.playlist_persist_gen;
            for (playlist_id, op) in to_replay {
                fx.push_persist(PersistJob::Playlist {
                    playlist_id,
                    op,
                    gen,
                });
            }
        }
        fx
    }

    /// データインポート後のプレイリストキュー破棄・デタッチを行う（一時キューは保持）。
    /// 呼び出し側で永続化チェーンの drain 完了後に `restore_playlist_queues` を呼ぶ。
    pub fn prepare_refresh_queues(&mut self) -> QueueEffects {
        let mut fx = QueueEffects::default();
        self.playlist_persist_gen += 1;
        flush_deferred_playlist_persists(&mut self.deferred_playlist_persists, true);
        let playlist_keys: Vec<QueueKey> = self
            .queues
            .keys()
            .copied()
            .filter(Option::is_some)
            .collect();
        for key in playlist_keys {
            if let Some(q) = self.queues.remove(&key) {
                fx.push_invalidated_add_target(key);
                if let Some(id) = q.instance_id {
                    fx.push_arm(ArmTarget::Detached { instance_id: id });
                }
            }
        }
        if self.reconcile_selected_panel() {
            fx.selected_queue_invalidated = true;
        }
        self.prune_meta();
        self.playlist_import_suspended = false;
        fx
    }
}
