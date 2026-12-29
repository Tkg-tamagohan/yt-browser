//! 全 mpv インスタンスの管理（`PlayerManager`）と履歴の永続化。
//!
//! 子モジュール間は `lifecycle -> emitter` の単方向のみとし、
//! `emitter`・`controls` は `super` のみに依存する非循環 DAG とする。

mod controls;
mod emitter;
mod lifecycle;
#[cfg(test)]
mod tests;

use super::manifest_cache::ManifestCache;
use super::player::{prune_mpv_logs, EventPumpFn, MpvPlayer, MPV_LOG_KEEP};
use super::prefetch::HoverPrefetchController;
use super::{
    is_valid_pip_geometry, screen_index_of, DEFAULT_PIP_GEOMETRY, SETTING_PIP_GEOMETRY,
    SETTING_WINDOW_SCREEN,
};
#[cfg(test)]
use super::{MpvError, PlayerBackend};
use crate::db::Db;
use crate::model::PlayerState;
use crate::ports::{emit_event, AppEvent, EventSink, MonitorProvider};
use crate::util::lock;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;

/// プレイヤー終了または別動画切替時に、対象動画の離脱を上位層へ通知するフック型。
/// 引数は `(video_id, player_closed, video_changed, has_other_player)`。
/// 必ず `players` ロックを解放してから呼び出す。
pub type VideoEndHook = Arc<dyn Fn(&str, bool, bool, bool) + Send + Sync>;

/// 動画再生開始・別動画切替・連続再生の次項目開始時に、対象動画 ID を上位層へ通知するフック型
/// （仕様決定 DY）。必ず `players` ロックを解放してから呼び出す。
pub type VideoStartHook = Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(test)]
type WorkerResolverFn = Arc<dyn Fn(PlayerBackend) -> Result<PathBuf, MpvError> + Send + Sync>;

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordedPlayCall {
    pub video_id: String,
    pub start_sec: f64,
    pub ytdl_format: Option<String>,
    pub channel_id: Option<String>,
    pub channel_title: Option<String>,
    pub fallback_title: Option<String>,
}

#[cfg(test)]
type PlayCallRecorderFn = Arc<dyn Fn(RecordedPlayCall) -> Result<u32, MpvError> + Send + Sync>;

/// 呼び出し元（`livewait::auto_play` 等）が再生開始前から保持している
/// チャンネル情報ヒント。待機削除直後の `history_upsert` に続けて書き戻すために使う。
#[derive(Debug, Clone, Copy, Default)]
pub struct HistoryChannelHint<'a> {
    pub channel_id: Option<&'a str>,
    pub channel_title: Option<&'a str>,
    pub fallback_title: Option<&'a str>,
}

/// 全 mpv インスタンスの管理（設計書 §4.5 のマルチビュー前提）。
/// `play` が発行する `instance_id` が UI 側の操作対象識別子。
pub struct PlayerManager {
    /// emitter タスクが終端イベント時に自分のエントリを外すため Arc で共有する。
    players: Arc<Mutex<HashMap<u32, PlayerEntry>>>,
    /// プレイヤーの追加・削除・再生動画切替を待機タスク（チャットリプレイ等）へ通知する。
    players_changed: Arc<tokio::sync::Notify>,
    next_id: AtomicU32,
    events: Arc<dyn EventSink>,
    monitors: Arc<dyn MonitorProvider>,
    db: Db,
    socket_dir: PathBuf,
    /// yt-dlp パスの解決器（settings `ytdlp.path` → 同梱リソース → PATH）。
    ytdlp_resolver: crate::yt::YtDlpResolver,
    /// `player.backend = "mpv"` 再生時に書き出して `--script` へ渡す wheel.lua の保存先パス。
    /// `ytb-player` 時は書き出しと `--script` 付与を省略する。
    wheel_lua_path: Option<PathBuf>,
    /// mpv の `--log-file` 出力先（アプリのログディレクトリ、仕様決定 BE）。
    /// 取得不能な環境では mpv ログを付けない。
    log_dir: Option<PathBuf>,
    /// SponsorBlock API 呼び出し用の HTTP クライアント（設計書 §4.4）。
    http: reqwest::Client,
    /// 動画離脱時の上位通知フック（`mpv` から `chat` への直接依存を避ける）。
    on_video_end: VideoEndHook,
    /// 動画開始時の上位通知フック（`mpv` から `innertube` 等への直接依存を避ける、仕様決定 DY）。
    on_video_start: VideoStartHook,
    /// 全プレイヤー間で共有する VOD 限定マニフェストキャッシュ（CORE-OPT-09 Phase B）。
    manifest_cache: Arc<ManifestCache>,
    /// ホバー起点の投機的 VOD マニフェスト先読み調停器（CORE-POST-04）。
    hover_prefetch: Arc<HoverPrefetchController>,
    event_pump_fn: EventPumpFn,
    #[cfg(test)]
    worker_resolver_override: Option<WorkerResolverFn>,
    #[cfg(test)]
    play_call_recorder: Option<PlayCallRecorderFn>,
}

struct PlayerEntry {
    player: Arc<MpvPlayer>,
    /// 状態サンプリング送出・履歴永続化・IPC ウォッチドッグのタスク。
    /// 終了通知で自然終了する。IPC イベントポンプは MpvPlayer が所有する。
    emitter: JoinHandle<()>,
}

impl PlayerManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        events: Arc<dyn EventSink>,
        monitors: Arc<dyn MonitorProvider>,
        db: Db,
        socket_dir: PathBuf,
        ytdlp_resolver: crate::yt::YtDlpResolver,
        wheel_lua_path: Option<PathBuf>,
        log_dir: Option<PathBuf>,
        http: reqwest::Client,
        on_video_end: VideoEndHook,
        on_video_start: VideoStartHook,
    ) -> Self {
        // mpv ログの掃除は「自アプリの mpv がまだ存在しない」起動時のみ行う。
        // Tokio ランタイム上ではワーカースレッドの同期 I/O ブロックを避けるため
        // spawn_blocking へ退避し、非 Tokio 単体テストでは直接実行する。
        // 現在 PID プレフィックスのログは prune_mpv_logs 側で除外されるため、
        // 起動直後の再生開始と並行しても自プロセスのログは誤削除しない。
        if let Some(dir) = &log_dir {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let dir = dir.clone();
                handle.spawn_blocking(move || prune_mpv_logs(&dir, MPV_LOG_KEEP));
            } else {
                prune_mpv_logs(dir, MPV_LOG_KEEP);
            }
        }
        let manifest_cache = Arc::new(ManifestCache::default());
        let hover_prefetch = HoverPrefetchController::new(
            db.clone(),
            ytdlp_resolver.clone(),
            Arc::clone(&manifest_cache),
        );
        Self {
            players: Arc::new(Mutex::new(HashMap::new())),
            players_changed: Arc::new(tokio::sync::Notify::new()),
            next_id: AtomicU32::new(1),
            events,
            monitors,
            db,
            socket_dir,
            ytdlp_resolver,
            wheel_lua_path,
            log_dir,
            http,
            on_video_end,
            on_video_start,
            manifest_cache,
            hover_prefetch,
            event_pump_fn: super::event_pump_boxed,
            #[cfg(test)]
            worker_resolver_override: None,
            #[cfg(test)]
            play_call_recorder: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_worker_resolver(
        mut self,
        resolver: impl Fn(PlayerBackend) -> Result<PathBuf, MpvError> + Send + Sync + 'static,
    ) -> Self {
        self.worker_resolver_override = Some(Arc::new(resolver));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_play_call_recorder(
        mut self,
        recorder: impl Fn(RecordedPlayCall) -> Result<u32, MpvError> + Send + Sync + 'static,
    ) -> Self {
        self.play_call_recorder = Some(Arc::new(recorder));
        self
    }

    /// SponsorBlock の区間取得をバックグラウンドで行い、判定用にプレイヤーへ差し込む。
    /// 取得失敗は再生を阻害しない（スキップが動かないだけ）。連続再生の次項目でも再利用する。
    /// 取得完了時は `sponsor://segments` で区間を UI へ送る（FR-36、仕様決定 BI）。
    /// 失敗時も空列を送って前動画の区間が残らないようにする。
    fn spawn_sponsor_fetch(
        db: &Db,
        http: &reqwest::Client,
        player: Arc<MpvPlayer>,
        video_id: String,
    ) {
        let gen = player.sponsor_generation();
        if !crate::mpv::supports_sponsorblock_for_video(&video_id) {
            if player.set_sponsor_segments_if_current(gen, &video_id, Vec::new()) {
                let payload =
                    crate::sponsor::segments_payload(player.instance_id(), &video_id, &[]);
                emit_event(player.events().as_ref(), AppEvent::SponsorSegments(payload));
            }
            return;
        }
        let http = http.clone();
        let categories = db
            .setting_get(crate::sponsor::SETTING_CATEGORIES)
            .ok()
            .flatten();
        tokio::spawn(async move {
            let cats = crate::sponsor::parse_categories(categories.as_deref());
            let segments = match crate::sponsor::fetch_segments(&http, &video_id, &cats).await {
                Ok(segs) => segs,
                Err(e) => {
                    tracing::warn!(video_id, error = %e, "SponsorBlock の区間取得に失敗");
                    Vec::new()
                }
            };
            // 応答が遅れて動画切替や再起動（世代変化）・別動画再生に入っていたら、
            // video_id 更新前であっても旧動画の区間を反映・送出しない
            if !player.set_sponsor_segments_if_current(gen, &video_id, segments.clone()) {
                return;
            }
            if player.sponsor_generation() != gen || player.video_id() != video_id {
                return;
            }
            let payload =
                crate::sponsor::segments_payload(player.instance_id(), &video_id, &segments);
            emit_event(player.events().as_ref(), AppEvent::SponsorSegments(payload));
        });
    }

    /// 稼働中インスタンスのスナップショット一覧。
    /// ページ再読み込み後に `player://state` が流れない一時停止中の
    /// カードを復元するための一覧取得に使う。
    pub fn list(&self) -> Vec<PlayerState> {
        lock(&self.players)
            .values()
            .map(|e| e.player.snapshot())
            .collect()
    }

    /// アクティブな再生プレイヤーが 1 件以上存在するか（WebView2 TrySuspend の除外条件）。
    pub fn has_active_players(&self) -> bool {
        !lock(&self.players).is_empty()
    }

    /// 指定動画を再生中のインスタンスの再生位置（秒）。
    /// 複数インスタンスが同一動画を再生中なら最初に見つかったもの。
    /// 見つからなければ None（チャットリプレイの照合用、FR-24）。
    pub fn position_of(&self, video_id: &str) -> Option<f64> {
        lock(&self.players)
            .values()
            .find_map(|e| e.player.position_if_video(video_id))
    }

    /// プレイヤー集合の変更通知（追加・終了・動画切替）を取得する。
    /// チャットリプレイ同期の待機経路でロストウェイクアップ防止に `pin! + enable()` と併用する。
    pub(crate) fn players_changed(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.players_changed)
    }

    /// チャットリプレイ同期対象のプレイヤーを解決する（FR-24）。
    /// `instance_id` 指定時はそのインスタンスが `video_id` を再生中なら優先し、
    /// 無ければ同じ `video_id` を再生中の別インスタンスへフォールバックする。
    pub(crate) fn replay_target_player(
        &self,
        video_id: &str,
        instance_id: Option<u32>,
    ) -> Option<Arc<MpvPlayer>> {
        let g = lock(&self.players);
        if let Some(id) = instance_id {
            if let Some(entry) = g.get(&id) {
                if entry.player.is_playing_video(video_id) {
                    return Some(Arc::clone(&entry.player));
                }
            }
        }
        g.values()
            .find(|e| e.player.is_playing_video(video_id))
            .map(|e| Arc::clone(&e.player))
    }

    /// テスト用: 指定 `MpvPlayer` を管理表へ登録し、`players_changed` を通知する。
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn insert_test_player(&self, player: Arc<MpvPlayer>) {
        let id = player.instance_id();
        let emitter = tokio::spawn(std::future::pending::<()>());
        lock(&self.players).insert(id, PlayerEntry { player, emitter });
        self.players_changed.notify_waiters();
    }

    /// テスト用: ダミー `MpvPlayer` を生成して管理表へ登録する（#702 `ShellView` 結合テスト用）。
    #[cfg(any(test, feature = "test-support"))]
    pub async fn insert_dummy_test_player(&self, instance_id: u32, video_id: &str) {
        let player = MpvPlayer::new_for_replay_test(instance_id, video_id, 0.0, false).await;
        self.insert_test_player(player);
    }

    /// テスト用: 指定インスタンスを管理表から外し、`players_changed` を通知する。
    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_test_player(&self, instance_id: u32) {
        let removed = lock(&self.players).remove(&instance_id);
        if let Some(entry) = removed {
            entry.emitter.abort();
            self.players_changed.notify_waiters();
        }
    }

    /// 指定インスタンスが指定動画を再生中ならその位置（秒）。
    /// キュー遷移等で別動画へ移ったインスタンスは対象外にする。
    /// リプレイの同期先を、パネルを開いたインスタンスへ固定するのに使う
    /// （同一動画の複数窓で位置がずれないよう、FR-24）。
    pub fn position_of_instance(&self, instance_id: u32, video_id: &str) -> Option<f64> {
        lock(&self.players)
            .get(&instance_id)
            .and_then(|e| e.player.position_if_video(video_id))
    }

    /// `pip.geometry` 設定値を検証して返す。無効・未設定は既定値に戻す。
    fn pip_geometry(&self) -> String {
        self.db
            .setting_get(SETTING_PIP_GEOMETRY)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_pip_geometry(s))
            .unwrap_or_else(|| DEFAULT_PIP_GEOMETRY.to_string())
    }

    /// `window.screen` の保存名を現在接続中モニターのインデックスへ解決する
    /// （FR-31、仕様決定 AZ）。未設定・保存名が現在の列挙に無い・モニター
    /// 列挙自体の失敗は None（mpv 既定の配置にフォールバックする）。
    /// `--screen` は起動時引数のため、稼働中インスタンスには影響しない。
    fn screen_index(&self) -> Option<u32> {
        let saved = self.db.setting_get(SETTING_WINDOW_SCREEN).ok().flatten()?;
        let names = self.monitors.monitor_names()?;
        screen_index_of(&names, saved.trim())
    }

    /// 終了時 / close 時の履歴保存。`completed` は終了理由 eof のときのみ立てる。
    async fn persist_history(&self, player: &MpvPlayer, completed: bool) {
        emitter::persist_now(&self.db, player, completed).await;
    }
}
