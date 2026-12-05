//! A-B リピートの状態機械（FR-37、仕様決定 BM）。
//!
//! AB ボタンの押下で「なし → A 点設定 → ループ中 → 解除」の 3 状態を巡回し、
//! 各遷移に mpv 側へ送る `PlayerAction` を対応付ける。
//! 状態はインスタンス ID と再生中動画 ID に束ね、動画切替・終了・再起動時は自動解除する。

use std::collections::{HashMap, HashSet};

use ytb_core::model::PlayerAction;

/// A-B リピートの表示状態。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AbState {
    #[default]
    Off,
    PointA,
    Loop,
}

impl AbState {
    /// ボタン表示用の i18n キーを返す。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Off => "player.ab.off",
            Self::PointA => "player.ab.a",
            Self::Loop => "player.ab.loop",
        }
    }
}

/// 押下 1 回分の遷移結果。
#[derive(Debug)]
pub struct AbStep {
    pub next: AbState,
    pub action: PlayerAction,
}

/// AB ボタン押下の遷移。A 点設定 → B 点設定（ループ開始）→ 解除。
pub fn ab_advance(cur: AbState) -> AbStep {
    match cur {
        AbState::Off => AbStep {
            next: AbState::PointA,
            action: PlayerAction::AbLoopSetA,
        },
        AbState::PointA => AbStep {
            next: AbState::Loop,
            action: PlayerAction::AbLoopSetB,
        },
        AbState::Loop => AbStep {
            next: AbState::Off,
            action: PlayerAction::AbLoopClear,
        },
    }
}

/// 動画 ID に束ねた A-B リピート状態エントリ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbEntry {
    pub video_id: String,
    pub state: AbState,
}

/// インスタンスの表示状態を解決する。
/// エントリの動画 ID が現在の再生動画と一致しないときは `Off` とみなす。
pub fn ab_state_for(entry: Option<&AbEntry>, video_id: &str) -> AbState {
    match entry {
        Some(e) if e.video_id == video_id => e.state,
        _ => AbState::Off,
    }
}

/// インスタンス別の A-B リピート状態マップ（セッション内のみ有効）。
/// `generations` は `drop_instance` ごとに単調増加させ、非同期 `player_control`
/// 完了時の動画切替・再起動・ループ再読み込みとの競合上書きを防ぐ。
#[derive(Clone, Debug, Default)]
pub struct AbStore {
    entries: HashMap<u32, AbEntry>,
    generations: HashMap<u32, u64>,
}

impl AbStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state_for(&self, instance_id: u32, video_id: &str) -> AbState {
        ab_state_for(self.entries.get(&instance_id), video_id)
    }

    pub fn generation(&self, instance_id: u32) -> u64 {
        self.generations.get(&instance_id).copied().unwrap_or(0)
    }

    /// コマンド送信が成功したときだけ状態を反映する。
    pub fn apply_success(&mut self, instance_id: u32, video_id: &str, next: AbState) {
        if next == AbState::Off {
            self.entries.remove(&instance_id);
        } else {
            self.entries.insert(
                instance_id,
                AbEntry {
                    video_id: video_id.to_string(),
                    state: next,
                },
            );
        }
    }

    /// コマンド送信開始時点の世代と一致する場合のみ状態を反映する。
    /// 待機中に `drop_instance`（終了・再起動・動画切替・ループ）が発生していれば無視する。
    pub fn apply_success_if_gen(
        &mut self,
        instance_id: u32,
        video_id: &str,
        expected_gen: u64,
        next: AbState,
    ) -> bool {
        if self.generation(instance_id) != expected_gen {
            return false;
        }
        self.apply_success(instance_id, video_id, next);
        true
    }

    /// 動画切替・終了・クローズ・再起動時にインスタンスの A-B 状態を破棄し世代を進める。
    pub fn drop_instance(&mut self, instance_id: u32) {
        self.entries.remove(&instance_id);
        let next_gen = self.generation(instance_id).wrapping_add(1);
        self.generations.insert(instance_id, next_gen);
    }

    /// `Lagged` 復帰時に生存インスタンスだけを残す。
    pub fn retain_instances(&mut self, live_ids: &HashSet<u32>) {
        self.entries.retain(|id, _| live_ids.contains(id));
        self.generations.retain(|id, _| live_ids.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AB-01: 3 状態の遷移順と対応する `PlayerAction`。
    #[test]
    fn ab_01_advance_cycle_and_actions() {
        let s1 = ab_advance(AbState::Off);
        assert_eq!(s1.next, AbState::PointA);
        assert!(matches!(s1.action, PlayerAction::AbLoopSetA));

        let s2 = ab_advance(s1.next);
        assert_eq!(s2.next, AbState::Loop);
        assert!(matches!(s2.action, PlayerAction::AbLoopSetB));

        let s3 = ab_advance(s2.next);
        assert_eq!(s3.next, AbState::Off);
        assert!(matches!(s3.action, PlayerAction::AbLoopClear));
    }

    /// AB-02: インスタンス＋`video_id` 束縛と動画切替時の自動リセット。
    #[test]
    fn ab_02_video_id_binding_and_drop() {
        let mut store = AbStore::new();
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::Off);

        store.apply_success(1, "vidA0000001", AbState::PointA);
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::PointA);
        // 別動画へ切り替わったら Off とみなす
        assert_eq!(store.state_for(1, "vidB0000002"), AbState::Off);

        store.apply_success(1, "vidA0000001", AbState::Loop);
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::Loop);

        // Off 適用・drop_instance でエントリが消える
        store.drop_instance(1);
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::Off);
    }

    /// AB-03: `retain_instances` が閉じたインスタンスだけを除去する。
    #[test]
    fn ab_03_retain_instances_prunes_closed() {
        let mut store = AbStore::new();
        store.apply_success(1, "vidA0000001", AbState::PointA);
        store.apply_success(2, "vidB0000002", AbState::Loop);
        let live: HashSet<u32> = [2].into_iter().collect();
        store.retain_instances(&live);
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::Off);
        assert_eq!(store.state_for(2, "vidB0000002"), AbState::Loop);
    }

    /// AB-04: 非同期コマンド完了前に `drop_instance`（再起動・同一動画ループ等）が走ったら世代不一致で拒否する。
    #[test]
    fn ab_04_generation_guard_rejects_stale_apply_after_drop() {
        let mut store = AbStore::new();
        let gen0 = store.generation(1);
        store.drop_instance(1);
        assert!(!store.apply_success_if_gen(1, "vidA0000001", gen0, AbState::PointA));
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::Off);

        let gen1 = store.generation(1);
        assert!(store.apply_success_if_gen(1, "vidA0000001", gen1, AbState::PointA));
        assert_eq!(store.state_for(1, "vidA0000001"), AbState::PointA);
    }
}
