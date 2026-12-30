//! `ytb-player` オーバーレイメタ情報の差分同期キャッシュ（Issue #741 Phase 2）。
//!
//! `time-pos` などの高頻度 `PlayerState` 更新（10Hz）では IPC を発行せず、
//! オーバーレイ表示メタ情報（Phase 2 は表示言語 `lang` のみ）が実際に変化したエッジのみ
//! `set-overlay-meta` 更新差分を生成する（`M5 == 0.0` 維持）。
//!
//! C-07 境界維持のため、兄弟 `logic/` モジュールへ依存せず `ytb_core::mpv::OverlayMetaUpdate`
//! のみを参照する。

use std::collections::HashMap;

use ytb_core::mpv::OverlayMetaUpdate;

/// `instance_id` ごとのオーバーレイ送信済みスナップショット。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayMetaSnapshot {
    pub lang: String,
}

impl OverlayMetaSnapshot {
    fn into_update(self) -> OverlayMetaUpdate {
        OverlayMetaUpdate {
            lang: Some(self.lang),
        }
    }

    fn diff_from(&self, prev: &Self) -> Option<OverlayMetaUpdate> {
        let mut update = OverlayMetaUpdate::default();
        if self.lang != prev.lang {
            update.lang = Some(self.lang.clone());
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

    /// OVM-01: 初回送信・重複抑止・変化エッジ差分送信・remove/clear 再送を検証する。
    #[test]
    fn overlay_meta_cache_emits_initial_suppresses_duplicates_and_resends_after_clear() {
        let mut cache = OverlayMetaSyncCache::new();
        assert_eq!(
            cache.prepare_update(
                1,
                OverlayMetaSnapshot {
                    lang: "ja".to_string()
                }
            ),
            Some(OverlayMetaUpdate {
                lang: Some("ja".to_string())
            })
        );
        // 同値更新は IPC 送信不要（M5 維持）
        assert_eq!(
            cache.prepare_update(
                1,
                OverlayMetaSnapshot {
                    lang: "ja".to_string()
                }
            ),
            None
        );
        // 言語切替エッジで差分送信
        assert_eq!(
            cache.prepare_update(
                1,
                OverlayMetaSnapshot {
                    lang: "en".to_string()
                }
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string())
            })
        );
        // 別インスタンスは独立管理
        assert_eq!(
            cache.prepare_update(
                2,
                OverlayMetaSnapshot {
                    lang: "en".to_string()
                }
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string())
            })
        );
        // remove したインスタンスのみ再送対象へ戻る
        assert!(cache.remove(1));
        assert!(!cache.remove(999));
        assert_eq!(
            cache.prepare_update(
                1,
                OverlayMetaSnapshot {
                    lang: "en".to_string()
                }
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string())
            })
        );
        assert_eq!(
            cache.prepare_update(
                2,
                OverlayMetaSnapshot {
                    lang: "en".to_string()
                }
            ),
            None
        );
        // clear 後は全生存インスタンスが再送される
        cache.clear();
        assert_eq!(
            cache.prepare_update(
                2,
                OverlayMetaSnapshot {
                    lang: "en".to_string()
                }
            ),
            Some(OverlayMetaUpdate {
                lang: Some("en".to_string())
            })
        );
    }
}
