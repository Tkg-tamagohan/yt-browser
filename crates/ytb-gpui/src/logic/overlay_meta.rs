//! `ytb-player` オーバーレイメタ情報の差分同期キャッシュ（Issue #741 Phase 2 / 3）。
//!
//! `time-pos` などの高頻度 `PlayerState` 更新（10Hz）では IPC を発行せず、
//! オーバーレイ表示メタ情報（表示言語 `lang`・画質候補 `quality_options`・
//! ループ状態 `loop_mode`・ブックマーク可否 `can_bookmark`）が実際に変化したエッジのみ
//! `set-overlay-meta` 更新差分を生成する（`M5 == 0.0` 維持）。
//!
//! C-07 境界維持のため、兄弟 `logic/` モジュールへ依存せず `ytb_core::mpv` の型のみを参照する。

use std::collections::HashMap;

use ytb_core::mpv::{OverlayMetaUpdate, OverlayQualityOption, OverlaySponsorSegment};

/// `instance_id` ごとのオーバーレイ送信済みスナップショット。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayMetaSnapshot {
    pub lang: String,
    pub quality_options: Vec<OverlayQualityOption>,
    pub loop_mode: String,
    pub can_bookmark: bool,
    pub sponsor_segments: Vec<OverlaySponsorSegment>,
    pub can_chat_popout: bool,
}

impl OverlayMetaSnapshot {
    fn into_update(self) -> OverlayMetaUpdate {
        OverlayMetaUpdate {
            lang: Some(self.lang),
            quality_options: Some(self.quality_options),
            loop_mode: Some(self.loop_mode),
            can_bookmark: Some(self.can_bookmark),
            sponsor_segments: Some(self.sponsor_segments),
            can_chat_popout: Some(self.can_chat_popout),
        }
    }

    fn diff_from(&self, prev: &Self) -> Option<OverlayMetaUpdate> {
        let mut update = OverlayMetaUpdate::default();
        if self.lang != prev.lang {
            update.lang = Some(self.lang.clone());
        }
        if self.quality_options != prev.quality_options {
            update.quality_options = Some(self.quality_options.clone());
        }
        if self.loop_mode != prev.loop_mode {
            update.loop_mode = Some(self.loop_mode.clone());
        }
        if self.can_bookmark != prev.can_bookmark {
            update.can_bookmark = Some(self.can_bookmark);
        }
        if self.sponsor_segments != prev.sponsor_segments {
            update.sponsor_segments = Some(self.sponsor_segments.clone());
        }
        if self.can_chat_popout != prev.can_chat_popout {
            update.can_chat_popout = Some(self.can_chat_popout);
        }
        (!update.is_empty()).then_some(update)
    }
}

/// `instance_id` ごとの直前送信値を保持し、実変化エッジでのみ `OverlayMetaUpdate` を返すキャッシュ。
#[derive(Debug, Default)]
pub struct OverlayMetaSyncCache {
    sent: HashMap<u32, OverlayMetaSnapshot>,
}

impl OverlayMetaSyncCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 次スナップショットを直前送信値と比較し、変化がある場合のみキャッシュを更新して
    /// `set-overlay-meta` 用の差分ペイロードを返す。
    pub fn prepare_update(
        &mut self,
        instance_id: u32,
        next: OverlayMetaSnapshot,
    ) -> Option<OverlayMetaUpdate> {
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

    fn sample_snap(
        lang: &str,
        quality_options: Vec<OverlayQualityOption>,
        loop_mode: &str,
        can_bookmark: bool,
        sponsor_segments: Vec<OverlaySponsorSegment>,
        can_chat_popout: bool,
    ) -> OverlayMetaSnapshot {
        OverlayMetaSnapshot {
            lang: lang.to_string(),
            quality_options,
            loop_mode: loop_mode.to_string(),
            can_bookmark,
            sponsor_segments,
            can_chat_popout,
        }
    }

    /// OVM-01 / P4-OVM-01: 初回送信・重複抑止・変化エッジ差分送信・空配列クリア・remove/clear 再送を検証する。
    #[test]
    fn overlay_meta_cache_emits_initial_suppresses_duplicates_and_resends_after_clear() {
        let mut cache = OverlayMetaSyncCache::new();
        let q1 = vec![OverlayQualityOption {
            format: "bv*[height<=1080]+ba/b[height<=1080]".to_string(),
            label: "1080p".to_string(),
            selected: true,
        }];
        let q2 = vec![OverlayQualityOption {
            format: "bv*+ba/b".to_string(),
            label: "Best".to_string(),
            selected: true,
        }];
        let seg1 = vec![OverlaySponsorSegment {
            start: 10.0,
            end: 25.0,
            color_rgb: 0x00D400,
            label: "スポンサー (スキップ)".to_string(),
        }];
        let s1 = sample_snap("ja", q1.clone(), "none", true, seg1.clone(), true);
        assert_eq!(
            cache.prepare_update(1, s1.clone()),
            Some(OverlayMetaUpdate {
                lang: Some("ja".to_string()),
                quality_options: Some(q1.clone()),
                loop_mode: Some("none".to_string()),
                can_bookmark: Some(true),
                sponsor_segments: Some(seg1.clone()),
                can_chat_popout: Some(true),
            })
        );
        // 同値更新は IPC 送信不要（M5 維持）
        assert_eq!(cache.prepare_update(1, s1), None);
        // 言語切替エッジで差分送信（未変化フィールドは None で省略）
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q1.clone(), "none", true, seg1.clone(), true)
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string()),
                ..OverlayMetaUpdate::default()
            })
        );
        // ループモード変更エッジのみ差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q1.clone(), "all", true, seg1.clone(), true)
            ),
            Some(OverlayMetaUpdate {
                loop_mode: Some("all".to_string()),
                ..OverlayMetaUpdate::default()
            })
        );
        // 画質候補変更エッジのみ差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q2.clone(), "all", true, seg1.clone(), true)
            ),
            Some(OverlayMetaUpdate {
                quality_options: Some(q2.clone()),
                ..OverlayMetaUpdate::default()
            })
        );
        // ブックマーク可否変更エッジのみ差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q2.clone(), "all", false, seg1.clone(), true)
            ),
            Some(OverlayMetaUpdate {
                can_bookmark: Some(false),
                ..OverlayMetaUpdate::default()
            })
        );
        // SponsorBlock 区間クリアエッジのみ差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q2.clone(), "all", false, Vec::new(), true)
            ),
            Some(OverlayMetaUpdate {
                sponsor_segments: Some(Vec::new()),
                ..OverlayMetaUpdate::default()
            })
        );
        // can_chat_popout 変更エッジのみ差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q2.clone(), "all", false, Vec::new(), false)
            ),
            Some(OverlayMetaUpdate {
                can_chat_popout: Some(false),
                ..OverlayMetaUpdate::default()
            })
        );
        // 別インスタンスは独立管理
        let s2 = sample_snap("en", q2.clone(), "none", true, seg1.clone(), false);
        assert_eq!(
            cache.prepare_update(2, s2.clone()),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string()),
                quality_options: Some(q2.clone()),
                loop_mode: Some("none".to_string()),
                can_bookmark: Some(true),
                sponsor_segments: Some(seg1.clone()),
                can_chat_popout: Some(false),
            })
        );
        // remove したインスタンスのみ再送対象へ戻る
        assert!(cache.remove(1));
        assert!(!cache.remove(999));
        assert_eq!(
            cache.prepare_update(
                1,
                sample_snap("en", q2.clone(), "all", false, Vec::new(), false)
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string()),
                quality_options: Some(q2.clone()),
                loop_mode: Some("all".to_string()),
                can_bookmark: Some(false),
                sponsor_segments: Some(Vec::new()),
                can_chat_popout: Some(false),
            })
        );
        assert_eq!(cache.prepare_update(2, s2.clone()), None);
        // clear 後は全生存インスタンスが再送される
        cache.clear();
        assert_eq!(
            cache.prepare_update(2, s2),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string()),
                quality_options: Some(q2),
                loop_mode: Some("none".to_string()),
                can_bookmark: Some(true),
                sponsor_segments: Some(seg1),
                can_chat_popout: Some(false),
            })
        );
    }
}
