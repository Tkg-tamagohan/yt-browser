//! Windows SMTC メタデータ・前後移動可否の差分同期キャッシュ（Issue #514）。
//!
//! `time-pos` などの高頻度 `PlayerState` 更新（10Hz）では IPC を発行せず、
//! `(title, artist, can_next, can_previous)` が実際に変化したエッジのみ
//! `set-smtc-meta` 更新差分を生成する（`M5 == 0.0` / `m5_paused == 0.0` 維持）。

use std::collections::HashMap;

use ytb_core::mpv::SmtcMetaUpdate;

/// `instance_id` ごとの SMTC 送信済みスナップショット。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmtcMetaSnapshot {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub can_next: bool,
    pub can_previous: bool,
}

impl SmtcMetaSnapshot {
    /// タイトル・投稿者名を正規化（前後空白除去・空文字は `None`）して構築する。
    pub fn normalized(
        title: Option<&str>,
        artist: Option<&str>,
        can_next: bool,
        can_previous: bool,
    ) -> Self {
        Self {
            title: title.and_then(normalize_smtc_text),
            artist: artist.and_then(normalize_smtc_text),
            can_next,
            can_previous,
        }
    }

    fn into_update(self) -> SmtcMetaUpdate {
        SmtcMetaUpdate {
            title: Some(self.title),
            artist: Some(self.artist),
            can_next: Some(self.can_next),
            can_previous: Some(self.can_previous),
            enabled: None,
        }
    }

    fn diff_from(&self, prev: &Self) -> Option<SmtcMetaUpdate> {
        let mut update = SmtcMetaUpdate::default();
        if self.title != prev.title {
            update.title = Some(self.title.clone());
        }
        if self.artist != prev.artist {
            update.artist = Some(self.artist.clone());
        }
        if self.can_next != prev.can_next {
            update.can_next = Some(self.can_next);
        }
        if self.can_previous != prev.can_previous {
            update.can_previous = Some(self.can_previous);
        }
        (!update.is_empty()).then_some(update)
    }
}

/// 空または空白のみの文字列を `None` へ正規化する。
pub fn normalize_smtc_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `instance_id` ごとの直前送信値を保持し、実変化エッジでのみ `SmtcMetaUpdate` を返すキャッシュ。
#[derive(Debug, Default)]
pub struct SmtcMetaSyncCache {
    sent: HashMap<u32, SmtcMetaSnapshot>,
}

impl SmtcMetaSyncCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 次スナップショットを直前送信値と比較し、変化がある場合のみキャッシュを更新して
    /// `set-smtc-meta` 用の差分ペイロードを返す（`enabled` は常に未指定）。
    pub fn prepare_update(
        &mut self,
        instance_id: u32,
        next: SmtcMetaSnapshot,
    ) -> Option<SmtcMetaUpdate> {
        match self.sent.get(&instance_id) {
            Some(prev) => {
                let diff = next.diff_from(prev)?;
                self.sent.insert(instance_id, next);
                Some(diff)
            }
            None => {
                let update = next.clone().into_update();
                self.sent.insert(instance_id, next);
                Some(update)
            }
        }
    }

    /// 終了・クローズ・再起動時にキャッシュエントリを解放する。
    pub fn remove(&mut self, instance_id: u32) -> bool {
        self.sent.remove(&instance_id).is_some()
    }

    /// イベントバス遅延復帰時に全インスタンスの送信済みキャッシュを破棄し、
    /// 次回同期で初回フル更新を再生成できるようにする。
    pub fn clear(&mut self) {
        self.sent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smtc_cache_emits_initial_suppresses_duplicates_and_emits_only_diffs() {
        let mut cache = SmtcMetaSyncCache::new();
        let initial = SmtcMetaSnapshot::normalized(Some("  Title A "), Some("  "), true, false);
        assert_eq!(
            cache.prepare_update(1, initial.clone()),
            Some(SmtcMetaUpdate {
                title: Some(Some("Title A".to_string())),
                artist: Some(None),
                can_next: Some(true),
                can_previous: Some(false),
                enabled: None,
            })
        );

        // 同一内容（空白差異や 10Hz の time-pos 変化相当）は完全抑止する
        let same = SmtcMetaSnapshot::normalized(Some("Title A"), Some(""), true, false);
        assert_eq!(cache.prepare_update(1, same), None);

        // artist のみ到着したエッジでは artist 差分だけを送る
        let artist_arrived =
            SmtcMetaSnapshot::normalized(Some("Title A"), Some("Channel A"), true, false);
        assert_eq!(
            cache.prepare_update(1, artist_arrived),
            Some(SmtcMetaUpdate {
                artist: Some(Some("Channel A".to_string())),
                ..SmtcMetaUpdate::default()
            })
        );

        // can_next / can_previous 変化エッジ
        let nav_changed =
            SmtcMetaSnapshot::normalized(Some("Title A"), Some("Channel A"), false, true);
        assert_eq!(
            cache.prepare_update(1, nav_changed),
            Some(SmtcMetaUpdate {
                can_next: Some(false),
                can_previous: Some(true),
                ..SmtcMetaUpdate::default()
            })
        );

        // 動画切替によるタイトル/投稿者クリア（Some(None)）
        let cleared = SmtcMetaSnapshot::normalized(None, None, false, true);
        assert_eq!(
            cache.prepare_update(1, cleared),
            Some(SmtcMetaUpdate {
                title: Some(None),
                artist: Some(None),
                ..SmtcMetaUpdate::default()
            })
        );
    }

    #[test]
    fn smtc_cache_isolates_instances_and_releases_on_remove() {
        let mut cache = SmtcMetaSyncCache::new();
        let snap = SmtcMetaSnapshot::normalized(Some("Video"), Some("Author"), false, false);
        assert!(cache.prepare_update(1, snap.clone()).is_some());
        assert!(cache.prepare_update(2, snap.clone()).is_some());
        assert_eq!(cache.prepare_update(1, snap.clone()), None);
        assert_eq!(cache.prepare_update(2, snap.clone()), None);

        assert!(cache.remove(1));
        assert!(!cache.remove(1));
        // 解放済みインスタンスは再送対象に戻るが、別インスタンスの抑止は維持される
        assert!(cache.prepare_update(1, snap.clone()).is_some());
        assert_eq!(cache.prepare_update(2, snap), None);
    }

    #[test]
    fn smtc_cache_clear_regenerates_full_update_for_all_instances() {
        let mut cache = SmtcMetaSyncCache::new();
        let snap1 = SmtcMetaSnapshot::normalized(Some("Video 1"), Some("Author 1"), true, false);
        let snap2 = SmtcMetaSnapshot::normalized(Some("Video 2"), Some("Author 2"), false, true);

        assert!(cache.prepare_update(1, snap1.clone()).is_some());
        assert!(cache.prepare_update(2, snap2.clone()).is_some());
        assert_eq!(cache.prepare_update(1, snap1.clone()), None);
        assert_eq!(cache.prepare_update(2, snap2.clone()), None);

        cache.clear();

        // clear 後は全インスタンスで初回フル更新（全フィールド Some、enabled は None）が再生成される
        assert_eq!(
            cache.prepare_update(1, snap1.clone()),
            Some(SmtcMetaUpdate {
                title: Some(Some("Video 1".to_string())),
                artist: Some(Some("Author 1".to_string())),
                can_next: Some(true),
                can_previous: Some(false),
                enabled: None,
            })
        );
        assert_eq!(
            cache.prepare_update(2, snap2.clone()),
            Some(SmtcMetaUpdate {
                title: Some(Some("Video 2".to_string())),
                artist: Some(Some("Author 2".to_string())),
                can_next: Some(false),
                can_previous: Some(true),
                enabled: None,
            })
        );
        assert_eq!(cache.prepare_update(1, snap1), None);
        assert_eq!(cache.prepare_update(2, snap2), None);
    }
}
