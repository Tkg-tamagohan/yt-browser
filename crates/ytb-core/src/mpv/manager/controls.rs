//! 稼働中プレイヤーへの操作委譲・状態購読・先読み再評価・SMTC 更新。

use super::super::player::{
    screenshot_file_name, FrameDropSnapshot, MpvPlayer, OverlayMetaUpdate, SmtcMetaUpdate,
};
use super::super::prefetch::PrefetchStatus;
use super::super::MpvError;
use super::PlayerManager;
use crate::model::{PlayerAction, QueueArmItem};
use crate::util::lock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;

impl PlayerManager {
    /// 連続再生の武装キューを登録する（`player_set_queue` 経路、FR-10、仕様決定 S・AD）。
    /// `items` は今後再生する項目の順序列（uid＋video_id の対、仕様決定 BK）。
    /// 終端（自然終了・途中失敗）のたびに同一 mpv が先頭から再生する。
    /// `loop_all` で取り出し分を末尾へ戻して巡回する。
    /// 空列は武装の解除。存在しないインスタンスでは MpvError::NoSuchInstance。
    /// `base_seq` 指定時は取り出し世代が一致するときだけ適用し、
    /// 拒否した場合は Ok(false) を返す（世代ずれはエラーではない）。
    pub async fn set_queue(
        &self,
        instance_id: u32,
        items: Vec<QueueArmItem>,
        loop_all: bool,
        base_seq: Option<u64>,
    ) -> Result<bool, MpvError> {
        let player = {
            let g = lock(&self.players);
            g.get(&instance_id).map(|e| e.player.clone())
        }
        .ok_or(MpvError::NoSuchInstance(instance_id))?;
        Ok(player.set_queue(items, loop_all, base_seq))
    }

    /// `player_control` の実体。各プレイヤー固有の `control` へ委譲する。
    pub async fn control(&self, instance_id: u32, action: &PlayerAction) -> Result<(), MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        };
        let player = player.ok_or(MpvError::NoSuchInstance(instance_id))?;
        player.control(action).await
    }

    /// 一括整列時の現在モニター特定向けに、指定インスタンスのネイティブ窓 ID を返す。
    /// 外部 `mpv` バックエンドや未起動窓は `None` を返す。
    pub async fn tile_window_id(&self, instance_id: u32) -> Option<u64> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        }?;
        player.tile_window_id().await
    }

    /// `/settings` 全体画質保存を個別画質未指定インスタンスへ適用する。
    /// `explicit_format` をラッチせず全体画質をそのまま反映する（仕様決定 X）。
    pub async fn apply_global_quality(
        &self,
        instance_id: u32,
        format: &str,
    ) -> Result<(), MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        };
        let player = player.ok_or(MpvError::NoSuchInstance(instance_id))?;
        player.apply_global_quality(format).await
    }

    /// `isolated_perf` 用: 指定インスタンスの `file-loaded` 到達回数監視チャネルを購読する。
    pub fn subscribe_file_loaded(&self, instance_id: u32) -> Option<watch::Receiver<u64>> {
        lock(&self.players)
            .get(&instance_id)
            .map(|e| e.player.subscribe_file_loaded())
    }

    /// `isolated_perf` 用: 指定インスタンスの先読み進捗監視チャネルを購読する（`mpv` は `None`）。
    pub fn subscribe_prefetch_settled(
        &self,
        instance_id: u32,
    ) -> Option<watch::Receiver<PrefetchStatus>> {
        lock(&self.players)
            .get(&instance_id)
            .and_then(|e| e.player.subscribe_prefetch_settled())
    }

    /// `isolated_perf` 用: 指定インスタンスの `frame-drop-count`・`fps`・`time-pos` を取得する。
    pub async fn frame_drop_snapshot(
        &self,
        instance_id: u32,
    ) -> Result<FrameDropSnapshot, MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        }
        .ok_or(MpvError::NoSuchInstance(instance_id))?;
        player.query_frame_drop_snapshot().await
    }

    /// `player_screenshot` の実体（FR-38、仕様決定 BN）。再生中フレームを
    /// 字幕込み PNG で `<dir>/ytb-<videoId>-<timestamp>.png` へ保存し、
    /// 保存先パスを返す。`dir` は呼び出し側で作成済み前提、`timestamp` は
    /// ローカル時刻の `yyyymmddHHMMSS`。
    /// 存在しないインスタンスでは MpvError::NoSuchInstance。
    pub async fn screenshot(
        &self,
        instance_id: u32,
        dir: &Path,
        timestamp: &str,
    ) -> Result<PathBuf, MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        };
        let player = player.ok_or(MpvError::NoSuchInstance(instance_id))?;
        let path = dir.join(screenshot_file_name(&player.video_id(), timestamp));
        player.screenshot(&path).await?;
        Ok(path)
    }

    /// 画質・PO Token・yt-dlp パス・タイムアウト等の設定変更を稼働中インスタンスの
    /// 先読み状態機械へ通知し、条件が変わったキャッシュを即時破棄して再評価する。
    pub fn refresh_prefetch_all(&self) {
        self.hover_prefetch.reset_on_settings_change();
        let players: Vec<Arc<MpvPlayer>> = lock(&self.players)
            .values()
            .map(|e| e.player.clone())
            .collect();
        for p in players {
            p.reevaluate_prefetch();
        }
    }

    /// 動画行へのホバー進入時に投機的 VOD マニフェスト先読みを予約する（300ms デバウンス）。
    pub fn hover_prefetch_enter(&self, video_id: &str, rt: &tokio::runtime::Handle) {
        self.hover_prefetch.on_hover_enter(video_id, rt);
    }

    /// 動画行からのホバー離脱時に未発火のデバウンス予約を取り消す。
    pub fn hover_prefetch_leave(&self, video_id: &str) {
        self.hover_prefetch.on_hover_leave(video_id);
    }

    /// 進行中・予約済みのホバー投機的先読みを即時キャンセルする。
    pub fn hover_prefetch_cancel_all(&self) {
        self.hover_prefetch.cancel_all();
    }

    /// 指定インスタンスの同梱 `ytb-player` へ `set-smtc-meta` を送信する（Issue #514）。
    /// 外部 `mpv` バックエンドでは何もせず `Ok(())` を返す。
    pub async fn set_smtc_meta(
        &self,
        instance_id: u32,
        update: SmtcMetaUpdate,
    ) -> Result<(), MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        }
        .ok_or(MpvError::NoSuchInstance(instance_id))?;
        player.set_smtc_meta(&update).await
    }

    /// 指定インスタンスの同梱 `ytb-player` へ `set-overlay-meta` を送信する（Issue #741 Phase 2）。
    /// 外部 `mpv` バックエンドでは何もせず `Ok(())` を返す。
    pub async fn set_overlay_meta(
        &self,
        instance_id: u32,
        update: OverlayMetaUpdate,
    ) -> Result<(), MpvError> {
        let player = {
            let players = lock(&self.players);
            players.get(&instance_id).map(|e| e.player.clone())
        }
        .ok_or(MpvError::NoSuchInstance(instance_id))?;
        player.set_overlay_meta(&update).await
    }

    /// `player.smtc` 設定の変更を稼働中の全 `ytb-player` インスタンスへ即時反映する（Issue #514）。
    /// `spawn_opts` / 再反映スナップショットは同期的に更新したうえで、各 IPC 送信を並行実行する。
    /// 外部 `mpv` バックエンドでは何もしない。
    pub async fn set_smtc_enabled_all(&self, enabled: bool) {
        let targets: Vec<Arc<MpvPlayer>> = {
            let players = lock(&self.players);
            players
                .values()
                .filter(|e| e.player.record_smtc_enabled(enabled))
                .map(|e| e.player.clone())
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let patch = SmtcMetaUpdate {
            enabled: Some(enabled),
            ..SmtcMetaUpdate::default()
        };
        let mut set = tokio::task::JoinSet::new();
        for p in targets {
            let patch = patch.clone();
            set.spawn(async move {
                if let Err(e) = p.set_smtc_meta(&patch).await {
                    tracing::warn!(
                        instance_id = p.instance_id(),
                        enabled,
                        error = %e,
                        "SMTC 有効状態の即時反映に失敗"
                    );
                }
            });
        }
        while set.join_next().await.is_some() {}
    }
}
