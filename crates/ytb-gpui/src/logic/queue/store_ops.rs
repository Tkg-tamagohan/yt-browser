//! `QueueStore` のメタ管理・復元・開始・編集操作。

use std::collections::HashSet;

use ytb_core::model::{PlaylistEntry, PlaylistQueueState, QueueSnapshot, VideoRef};

use super::pure::{
    head_playing_after_remove, index_after_move, index_after_remove, index_after_stop,
    is_fallback_title, restored_index, restored_playlist_index, save_items_of, shuffle_tail,
};
use super::types::{
    ArmTarget, PlaylistPersistOp, QueueEffects, QueueEntry, QueueItemMeta, QueueKey,
    QueueLimitError, QueueState,
};
use super::{QueueStore, MAX_QUEUE_ITEMS};

impl QueueStore {
    /// 表示メタを記憶する。実タイトル先勝ち＋フォールバック項目のみ後着実タイトルで上書き。
    /// フォールバックからの更新が一時キュー項目に及ぶときは永続化ジョブを返す。
    pub fn remember_meta(&mut self, v: &VideoRef) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let had_existing = self.meta.contains_key(&v.video_id);
        if let Some(cur) = self.meta.get(&v.video_id) {
            if !is_fallback_title(&cur.title, &v.video_id) || v.title.is_empty() {
                return fx;
            }
        }
        let prev = self.meta.get(&v.video_id).cloned();
        let resolved_title = if v.title.is_empty() {
            v.video_id.clone()
        } else {
            v.title.clone()
        };
        let channel_title = v
            .channel_title
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.channel_title.clone()));
        let thumbnail_url = v
            .thumbnail_url
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.thumbnail_url.clone()));
        self.meta.insert(
            v.video_id.clone(),
            QueueItemMeta {
                title: resolved_title,
                channel_title,
                thumbnail_url,
            },
        );
        if had_existing
            && self
                .temp_queue()
                .items
                .iter()
                .any(|i| i.video_id == v.video_id)
        {
            fx.push_persist(self.build_temp_persist_job());
        }
        fx
    }

    /// いずれかのキューに当該 `video_id` が現存する場合のみメタを記憶する。
    /// `video_meta_resolve` 待機中に項目削除・全消去が起きた場合の孤立メタ再挿入を防ぐ。
    pub fn remember_meta_if_present(&mut self, v: &VideoRef) -> QueueEffects {
        let present = self
            .queues
            .values()
            .any(|q| q.items.iter().any(|item| item.video_id == v.video_id));
        if !present {
            return QueueEffects::default();
        }
        self.remember_meta(v)
    }

    /// `player://state` で届いた `media_title` により、フォールバック項目を実タイトルで補完する。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn on_player_media_title(&mut self, video_id: &str, media_title: &str) -> QueueEffects {
        self.on_player_media_title_checked(video_id, media_title).0
    }

    /// `player://state` で届いた `media_title` により、フォールバック項目を実タイトルで補完し、
    /// 表示タイトルが実際に変化したかも返す（ゼロクローン判定）。
    pub fn on_player_media_title_checked(
        &mut self,
        video_id: &str,
        media_title: &str,
    ) -> (QueueEffects, bool) {
        let title = ytb_core::model::sanitize_media_title_for_video(video_id, media_title);
        if title.is_empty() {
            return (QueueEffects::default(), false);
        }
        let Some(cur) = self.meta.get(video_id) else {
            return (QueueEffects::default(), false);
        };
        if !is_fallback_title(&cur.title, video_id) {
            return (QueueEffects::default(), false);
        }
        let title_changed = cur.title != title;
        let fx = self.remember_meta(&VideoRef {
            video_id: video_id.to_string(),
            title: title.to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        (fx, title_changed)
    }

    /// 起動時の一時キュー復元を反映し、メタ再補完が必要なフォールバック動画 ID 一覧を返す。
    pub fn apply_restored_temp_queue(&mut self, snap: QueueSnapshot) -> Vec<String> {
        for item in &snap.items {
            self.meta
                .entry(item.video_id.clone())
                .or_insert_with(|| QueueItemMeta {
                    title: if item.title.is_empty() {
                        item.video_id.clone()
                    } else {
                        item.title.clone()
                    },
                    channel_title: item.channel_title.clone(),
                    thumbnail_url: item.thumbnail_url.clone(),
                });
        }
        let max_uid = snap.items.iter().map(|i| i.uid).max().unwrap_or(0);
        self.uid_counter = self.uid_counter.max(max_uid);

        let mut entries = Vec::with_capacity(snap.items.len());
        for item in &snap.items {
            let uid = if item.uid > 0 {
                item.uid
            } else {
                self.next_uid()
            };
            entries.push(QueueEntry {
                uid,
                video_id: item.video_id.clone(),
            });
        }
        let idx = restored_index(entries.len(), snap.current_index);
        if let Some(q) = self.queues.get_mut(&None) {
            q.items = entries;
            q.index = idx;
            q.playing_current = true;
        }

        let mut seen = HashSet::new();
        let mut fallback_ids = Vec::new();
        for e in &self.temp_queue().items {
            if seen.insert(e.video_id.clone())
                && is_fallback_title(self.title_of(&e.video_id), &e.video_id)
            {
                fallback_ids.push(e.video_id.clone());
            }
        }
        fallback_ids
    }

    /// 起動時/再同期時のプレイリストキュー 1 件を復元する。
    /// 対象プレイリストが空なら復元せず、DB 保存行のクリアジョブを返す。
    pub fn apply_restored_playlist_queue(
        &mut self,
        state: &PlaylistQueueState,
        entries: &[PlaylistEntry],
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let key = Some(state.playlist_id);
        if self.queues.contains_key(&key) {
            return fx;
        }
        let Some(index) = restored_playlist_index(state.current_index, entries.len()) else {
            if let Some(job) =
                self.build_playlist_persist_job(state.playlist_id, PlaylistPersistOp::Clear)
            {
                fx.push_persist(job);
            }
            return fx;
        };

        let mut q = QueueState::new(Some(state.playlist_id), &state.playlist_name);
        q.items = entries
            .iter()
            .map(|e| self.new_entry(&e.video_id))
            .collect();
        q.index = index;
        self.queues.insert(key, q);

        for e in entries {
            self.meta
                .entry(e.video_id.clone())
                .or_insert_with(|| QueueItemMeta {
                    title: if e.title.is_empty() {
                        e.video_id.clone()
                    } else {
                        e.title.clone()
                    },
                    channel_title: e.channel_title.clone(),
                    thumbnail_url: e.thumbnail_url.clone(),
                });
        }
        fx
    }

    /// キューを開始（または既存キューを新しいスナップショット/インスタンスへ紐付け）。
    pub fn start_queue(
        &mut self,
        playlist_id: Option<i64>,
        playlist_name: String,
        items: Vec<QueueEntry>,
        index: usize,
        instance_id: u32,
    ) -> QueueEffects {
        let mut fx = self.start_queue_with_playing(
            playlist_id,
            playlist_name,
            items,
            index,
            instance_id,
            true,
        );
        if playlist_id.is_some() {
            fx.push_invalidated_add_target(playlist_id);
        }
        fx
    }

    /// 起動対象 `uid` と現在キューの整合を取ってキューを開始する。
    /// 起動待ち中に先頭項目が移動していればその位置へ追従し、削除されていれば
    /// `playing_current = false` として未再生の次項目を武装対象に含める。
    pub fn start_queue_from_launched(
        &mut self,
        key: QueueKey,
        launched_uid: i64,
        instance_id: u32,
    ) -> QueueEffects {
        let Some(cur) = self.queues.get(&key).cloned() else {
            return QueueEffects::default();
        };
        if cur.instance_id.is_some() || cur.items.is_empty() {
            return QueueEffects::default();
        }
        let (resolved_index, playing_current) =
            match cur.items.iter().position(|e| e.uid == launched_uid) {
                Some(pos) => (pos, true),
                None => (cur.index.min(cur.items.len() - 1), false),
            };
        self.start_queue_with_playing(
            cur.playlist_id,
            cur.playlist_name,
            cur.items,
            resolved_index,
            instance_id,
            playing_current,
        )
    }

    fn start_queue_with_playing(
        &mut self,
        playlist_id: Option<i64>,
        playlist_name: String,
        items: Vec<QueueEntry>,
        index: usize,
        instance_id: u32,
        playing_current: bool,
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let old_detach = self
            .queues
            .get(&playlist_id)
            .and_then(|q| q.instance_id)
            .filter(|&prev_id| prev_id != instance_id);

        if let Some(q) = self.queues.get_mut(&playlist_id) {
            q.playlist_name = playlist_name;
            q.items = items;
            q.index = index;
            q.instance_id = Some(instance_id);
            q.playing_current = playing_current;
        } else {
            let mut q = QueueState::new(playlist_id, playlist_name);
            q.items = items;
            q.index = index;
            q.instance_id = Some(instance_id);
            q.playing_current = playing_current;
            self.queues.insert(playlist_id, q);
        }

        if let Some(old_id) = old_detach {
            fx.push_arm(ArmTarget::Detached {
                instance_id: old_id,
            });
        }
        self.prune_meta();
        self.persist_for_key(playlist_id, &mut fx);
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: false,
            override_video_id: None,
        });
        fx
    }

    /// キューを畳む（消費完了・インスタンス消失・全消去の共通経路）。
    pub fn discard_queue(&mut self, key: QueueKey) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let detached_id = match self.queues.get(&key) {
            Some(q) => q.instance_id,
            None => return fx,
        };
        fx.push_invalidated_add_target(key);
        if key.is_none() {
            if let Some(q) = self.queues.get_mut(&None) {
                q.instance_id = None;
                q.items.clear();
                q.index = 0;
                q.playing_current = true;
            }
            if self.selected_panel().is_none() {
                fx.selected_queue_invalidated = true;
            }
        } else {
            self.queues.remove(&key);
            if self.reconcile_selected_panel() {
                fx.selected_queue_invalidated = true;
            }
        }
        if let Some(id) = detached_id {
            fx.push_arm(ArmTarget::Detached { instance_id: id });
        }
        self.prune_meta();
        match key {
            None => fx.push_persist(self.build_temp_persist_job()),
            Some(pid) => {
                if let Some(job) = self.build_playlist_persist_job(pid, PlaylistPersistOp::Clear) {
                    fx.push_persist(job);
                }
            }
        }
        fx
    }

    /// 「連続再生を止める」（FR-20・FR-26）。一覧は残し、一時キューは先頭・プレイリストキューは位置維持。
    pub fn queue_stop(&mut self, key: QueueKey) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let Some(q) = self.queues.get_mut(&key) else {
            return fx;
        };
        let Some(id) = q.instance_id.take() else {
            return fx;
        };
        q.index = index_after_stop(q.playlist_id, q.index);
        q.playing_current = true;
        fx.push_arm(ArmTarget::Detached { instance_id: id });
        self.persist_for_key(key, &mut fx);
        fx
    }

    /// 「キューに追加」（FR-20・FR-45）。パネル選択中のキュー（消滅済みなら一時キュー）末尾へ積む。
    /// 対象キューが `MAX_QUEUE_ITEMS` に達している場合はメモリを変更せず `Err(QueueLimitError)` を返す。
    pub fn queue_add(&mut self, v: &VideoRef) -> Result<QueueEffects, QueueLimitError> {
        let key = self.selected_panel();
        self.queue_add_for_key(key, v)
    }

    /// 解決済みの対象キュー `target_key` へ追加する。
    /// プレイリストキュー `Some(pid)` がすでに消滅している場合は一時キューへ逆流させず `Ok(None)` を返す。
    pub fn queue_add_to_target(
        &mut self,
        target_key: QueueKey,
        v: &VideoRef,
    ) -> Result<Option<QueueEffects>, QueueLimitError> {
        if target_key.is_some() && !self.queues.contains_key(&target_key) {
            return Ok(None);
        }
        self.queue_add_for_key(target_key, v).map(Some)
    }

    fn queue_add_for_key(
        &mut self,
        key: QueueKey,
        v: &VideoRef,
    ) -> Result<QueueEffects, QueueLimitError> {
        let cur_len = self
            .queues
            .get(&key)
            .unwrap_or_else(|| self.temp_queue())
            .items
            .len();
        if cur_len >= MAX_QUEUE_ITEMS {
            return Err(QueueLimitError);
        }
        let mut fx = self.remember_meta(v);
        let entry = self.new_entry(&v.video_id);
        let target_key = if self.queues.contains_key(&key) {
            key
        } else {
            None
        };
        let running_instance = {
            let q = self.queues.entry(target_key).or_insert_with(|| {
                tracing::warn!(
                    ?target_key,
                    "一時キューエントリが欠落していたため再生成します"
                );
                QueueState::new(target_key, "")
            });
            q.items.push(entry);
            q.instance_id
        };
        // 一時キュー追加時のみ remember_meta の SaveTemp を最終状態の 1 件へまとめる。
        // プレイリストキュー追加時は一時キュー側フォールバック補完の SaveTemp を落とさない。
        if key.is_none() {
            fx.persist_jobs.clear();
        }
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        Ok(fx)
    }

    /// 「次に再生」（FR-20）。一時キュー実行中は現在項目の直後、未実行は先頭へ挿入する。
    /// 一時キューが `MAX_QUEUE_ITEMS` に達している場合はメモリを変更せず `Err(QueueLimitError)` を返す。
    pub fn queue_play_next(&mut self, v: &VideoRef) -> Result<QueueEffects, QueueLimitError> {
        if self.temp_queue().items.len() >= MAX_QUEUE_ITEMS {
            return Err(QueueLimitError);
        }
        let mut fx = self.remember_meta(v);
        let entry = self.new_entry(&v.video_id);
        let running_instance = {
            let q = self.queues.entry(None).or_insert_with(|| {
                tracing::warn!("一時キューエントリが欠落していたため再生成します");
                QueueState::new(None, "")
            });
            let at = if q.instance_id.is_none() {
                0
            } else {
                (q.index + 1).min(q.items.len())
            };
            q.items.insert(at, entry);
            q.instance_id
        };
        fx.persist_jobs.clear();
        self.persist_for_key(None, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        Ok(fx)
    }

    /// 項目の個別削除（FR-20）。
    pub fn queue_remove_at(&mut self, key: QueueKey, i: usize) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            if i >= q.items.len() {
                return fx;
            }
            q.items.remove(i);
            let new_len = q.items.len();
            q.playing_current = head_playing_after_remove(q.playing_current, q.index, i, new_len);
            q.index = index_after_remove(q.index, i, new_len);
            q.instance_id
        };
        self.prune_meta();
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 項目の移動（`from` を `to` へ移動）。
    pub fn queue_move(&mut self, key: QueueKey, from: usize, to: usize) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            if from == to || from >= q.items.len() {
                return fx;
            }
            let to2 = to.min(q.items.len() - 1);
            if from == to2 {
                return fx;
            }
            let item = q.items.remove(from);
            q.items.insert(to2, item);
            q.index = index_after_move(q.index, from, to2);
            q.instance_id
        };
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 「残りをシャッフル」（FR-46）。
    pub fn queue_shuffle_rest<F>(&mut self, key: QueueKey, rand: F) -> QueueEffects
    where
        F: FnMut() -> f64,
    {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            q.items = shuffle_tail(&q.items, q.index, rand);
            q.instance_id
        };
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 「プレイリストとして保存」へ渡す `VideoRef` 列を生成する。
    pub fn save_items_for(&self, key: QueueKey) -> Option<Vec<VideoRef>> {
        let q = self.queues.get(&key)?;
        if q.items.is_empty() {
            return None;
        }
        Some(save_items_of(&q.items, |vid| self.meta_of(vid)))
    }
}
