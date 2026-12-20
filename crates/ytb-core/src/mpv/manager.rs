//! 全 mpv インスタンスの管理（`PlayerManager`）と履歴の永続化。
use super::manifest_cache::ManifestCache;
use super::player::{
    prune_mpv_logs, screenshot_file_name, sync_wheel_lua, EndedSignal, EventPumpFn,
    FrameDropSnapshot, MpvPlayer, SmtcMetaUpdate, SpawnOptions, LOADING_GRACE, MAX_RESTARTS,
    MPV_LOG_KEEP, RECOVERY_WINDOW,
};
use super::prefetch::{PrefetchContext, PrefetchStatus};
use super::{
    close_instance_on_end, close_on_eof_enabled, demuxer_max_back_bytes_arg, demuxer_max_bytes_arg,
    hwdec_mode, initial_speed, initial_volume, is_valid_hdr_compute_peak, is_valid_pip_geometry,
    is_valid_tone_mapping, network_timeout_ms, parse_default_on_bool, player_backend,
    resolve_worker_program, screen_index_of, MpvError, PlayerBackend, DEFAULT_PIP_GEOMETRY,
    DEFAULT_YTDL_FORMAT, SETTING_HDR_COMPUTE_PEAK, SETTING_HDR_TONE_MAPPING,
    SETTING_MPV_DEMUXER_MAX_BACK_BYTES, SETTING_MPV_DEMUXER_MAX_BYTES, SETTING_MPV_EXTRA_ARGS,
    SETTING_MPV_HWDEC, SETTING_MPV_NETWORK_TIMEOUT_MS, SETTING_PIP_GEOMETRY,
    SETTING_PLAYER_BACKEND, SETTING_PLAYER_CLOSE_ON_EOF, SETTING_PLAYER_INITIAL_SPEED,
    SETTING_PLAYER_INITIAL_VOLUME, SETTING_PLAYER_SMTC, SETTING_WHEEL_VOLUME_DELTA,
    SETTING_WINDOW_SCREEN,
};
use crate::db::Db;
use crate::model::{PlayerAction, PlayerEnded, PlayerState, QueueArmItem};
use crate::ports::{emit_event, AppEvent, EventSink, MonitorProvider};
use crate::util::lock;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// `player://state` の送出間隔（設計書 §3.2 の 200〜500ms の中を取る）。
const EMIT_INTERVAL: Duration = Duration::from_millis(300);
/// 再生位置を `watch_history` へ永続化する間隔。
const PERSIST_INTERVAL: Duration = Duration::from_secs(5);
/// IPC 無応答ウォッチドッグの再生中生存確認間隔（仕様決定 BE）。
/// この間隔より新しい IPC 受信がある間は ping を省略する。
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);
/// IPC 無応答ウォッチドッグの一時停止中生存確認間隔（CORE-OPT-15 Option A・仕様決定 BE 追補）。
/// 一時停止中は 60 秒へ伸長し、再開時は即座に 15 秒へ復帰する。
const WATCHDOG_PAUSED_INTERVAL: Duration = Duration::from_secs(60);

fn watchdog_interval_for(paused_mode: bool) -> Duration {
    if paused_mode {
        WATCHDOG_PAUSED_INTERVAL
    } else {
        WATCHDOG_INTERVAL
    }
}
/// ping 応答タイムアウトの連続回数で無応答と判定する閾値（仕様決定 BE）。
const WATCHDOG_PING_LIMIT: u32 = 3;

/// プレイヤー終了または別動画切替時に、対象動画の離脱を上位層へ通知するフック型。
/// 引数は `(video_id, player_closed, video_changed, has_other_player)`。
/// 必ず `players` ロックを解放してから呼び出す。
pub type VideoEndHook = Arc<dyn Fn(&str, bool, bool, bool) + Send + Sync>;

/// 動画再生開始・別動画切替・連続再生の次項目開始時に、対象動画 ID を上位層へ通知するフック型
/// （仕様決定 DY）。必ず `players` ロックを解放してから呼び出す。
pub type VideoStartHook = Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(test)]
type WorkerResolverFn = Arc<dyn Fn(PlayerBackend) -> Result<PathBuf, MpvError> + Send + Sync>;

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
    event_pump_fn: EventPumpFn,
    #[cfg(test)]
    worker_resolver_override: Option<WorkerResolverFn>,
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
            manifest_cache: Arc::new(ManifestCache::default()),
            event_pump_fn: super::event_pump_boxed,
            #[cfg(test)]
            worker_resolver_override: None,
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

    /// `play_video` の実体。再生ワーカー起動→監視タスク起動→履歴行の確保まで行う。
    /// `start_sec` はレジューム位置（0 で先頭）。
    pub async fn play(
        &self,
        video_id: &str,
        start_sec: f64,
        ytdl_format: Option<String>,
    ) -> Result<u32, MpvError> {
        self.play_with_channel_hint(video_id, start_sec, ytdl_format, None)
            .await
    }

    /// 再生開始元の既知チャンネルヒント付きで再生ワーカーを起動する（ライブ待機自動再生用）。
    pub async fn play_with_channel_hint(
        &self,
        video_id: &str,
        start_sec: f64,
        ytdl_format: Option<String>,
        channel_hint: Option<HistoryChannelHint<'_>>,
    ) -> Result<u32, MpvError> {
        let play_requested_at = crate::util::perf::enabled().then(std::time::Instant::now);
        // バックエンド解決を先に行い、ytb-player 未検出時は mpv へフォールバックせず即座にエラー停止する
        let backend = player_backend(self.db.setting_get(SETTING_PLAYER_BACKEND).ok().flatten());
        #[cfg(test)]
        let worker_program = if let Some(ref resolver) = self.worker_resolver_override {
            resolver(backend)?
        } else {
            resolve_worker_program(backend)?
        };
        #[cfg(not(test))]
        let worker_program = resolve_worker_program(backend)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let db_owned = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let wheel_lua_path = match backend {
            PlayerBackend::Mpv => self.wheel_lua_path.clone(),
            PlayerBackend::YtbPlayer => None,
        };
        let (ytdlp_path, js_runtime_deno, wheel_script) = tokio::task::spawn_blocking(move || {
            let ytdlp_path = resolver.resolve_sync(&db_owned);
            // 設定 deno.path または管理ディレクトリの deno を ytdl_hook / ytb-player 経由の yt-dlp へ伝える（Issue #513）
            let js_runtime_deno = resolver.js_runtime_deno_sync(&db_owned);
            // wheel.lua の書き出しと --script 付与は mpv 時のみ行い、ytb-player 時は省略する
            let wheel_script = wheel_lua_path.and_then(|path| sync_wheel_lua(&path));
            (ytdlp_path, js_runtime_deno, wheel_script)
        })
        .await
        .unwrap_or((None, None, None));
        // 音量変化量は数値として解釈できる値だけを script-opts に渡す
        // （ytb-player も --script-opts=wheel-volume_delta=<値> をネイティブ解釈するため両バックエンド共通）
        let wheel_volume_delta = self
            .db
            .setting_get(SETTING_WHEEL_VOLUME_DELTA)
            .ok()
            .flatten()
            .filter(|v| v.trim().parse::<f64>().is_ok());
        // HDR 設定（仕様決定 Y）。値は受理集合に検証してから渡し、
        // `auto` や空欄・不正値は未指定として mpv 既定に任せる
        let tone_mapping = self
            .db
            .setting_get(SETTING_HDR_TONE_MAPPING)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_tone_mapping(s));
        let hdr_compute_peak = self
            .db
            .setting_get(SETTING_HDR_COMPUTE_PEAK)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_hdr_compute_peak(s));
        let extra_args = self
            .db
            .setting_get(SETTING_MPV_EXTRA_ARGS)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let db_global_fmt = self
            .db
            .setting_get(crate::yt::SETTING_QUALITY_FORMAT)
            .ok()
            .flatten();
        let db_default_fmt = crate::yt::resolve_launch_format(None, db_global_fmt);
        let explicit_format = ytdl_format
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|s| db_default_fmt.as_deref().unwrap_or(DEFAULT_YTDL_FORMAT) != *s)
            .map(str::to_string);
        let opts = SpawnOptions {
            backend,
            worker_program,
            video_id: video_id.to_string(),
            start_sec,
            ytdl_format: ytdl_format.unwrap_or_else(|| DEFAULT_YTDL_FORMAT.to_string()),
            ytdlp_path,
            // PO Token（FR-86、仕様決定 DK）。起動引数へ載せるため
            // 変更は次回の再生開始から有効（ytdlp.path と同じ有効化経路）
            po_token: crate::yt::po_token_setting(&self.db),
            js_runtime_deno,
            wheel_script,
            wheel_volume_delta,
            window_geometry: self.pip_geometry(),
            tone_mapping,
            hdr_compute_peak,
            extra_args,
            screen: self.screen_index(),
            network_timeout_ms: network_timeout_ms(
                self.db
                    .setting_get(SETTING_MPV_NETWORK_TIMEOUT_MS)
                    .ok()
                    .flatten(),
            ),
            hwdec: hwdec_mode(self.db.setting_get(SETTING_MPV_HWDEC).ok().flatten()),
            demuxer_max_bytes: demuxer_max_bytes_arg(
                self.db
                    .setting_get(SETTING_MPV_DEMUXER_MAX_BYTES)
                    .ok()
                    .flatten(),
            ),
            demuxer_max_back_bytes: demuxer_max_back_bytes_arg(
                self.db
                    .setting_get(SETTING_MPV_DEMUXER_MAX_BACK_BYTES)
                    .ok()
                    .flatten(),
            ),
            log_dir: self.log_dir.clone(),
            // 初期速度・初期音量（FR-39、仕様決定 BO）。起動引数へ渡すため
            // 変更は次回の再生開始から有効で、稼働中インスタンスへは適用しない
            initial_speed: initial_speed(
                self.db
                    .setting_get(SETTING_PLAYER_INITIAL_SPEED)
                    .ok()
                    .flatten(),
            ),
            initial_volume: initial_volume(
                self.db
                    .setting_get(SETTING_PLAYER_INITIAL_VOLUME)
                    .ok()
                    .flatten(),
            ),
            smtc_enabled: parse_default_on_bool(
                self.db.setting_get(SETTING_PLAYER_SMTC).ok().flatten(),
            ),
        };
        let prefetch_ctx = Some(PrefetchContext {
            db: self.db.clone(),
            ytdlp_resolver: self.ytdlp_resolver.clone(),
        });
        let player = MpvPlayer::spawn(
            id,
            &self.socket_dir,
            opts,
            self.event_pump_fn,
            Arc::clone(&self.events),
            play_requested_at,
            prefetch_ctx,
            explicit_format,
            None,
            Arc::clone(&self.manifest_cache),
        )
        .await?;
        // 履歴 DB 書込待機中に初回 load-manifest 拒否のゼロ待機フォールバック失敗が
        // broadcast で流れて取りこぼされないよう、spawn 直後に ended_rx を購読する。
        let ended_rx = player.subscribe_ended();
        // 再生開始時点で履歴行を確保（タイトルは media-title 変化で追従）。
        // emitter 起動前に spawn_blocking(...).await で直列実行することで、
        // Tokio ワーカーをブロックせず `player://state` や進捗保存より先に履歴行と
        // チャンネルヒントが確定した状態を保証する。
        {
            let db = self.db.clone();
            let vid = video_id.to_string();
            let hint_owned = channel_hint.map(|h| {
                (
                    h.channel_id.map(str::to_string),
                    h.channel_title.map(str::to_string),
                    h.fallback_title.map(str::to_string),
                )
            });
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = db.history_upsert(&vid) {
                    tracing::warn!(video_id = %vid, error = %e, "履歴行の作成に失敗");
                }
                if let Some((channel_id, channel_title, fallback_title)) = hint_owned {
                    if let Err(e) = db.history_set_channel(
                        &vid,
                        channel_id.as_deref(),
                        channel_title.as_deref(),
                        fallback_title.as_deref(),
                    ) {
                        tracing::warn!(video_id = %vid, error = %e, "履歴チャンネルヒントの保存に失敗");
                    }
                }
            })
            .await;
        }
        // ライブ待機の自動再生等でサスペンド中にプレイヤーが起動した場合は、
        // アクティブプレイヤー存在中はサスペンド除外の不変条件と SponsorBlock 区間配信のため
        // emitter / sponsor 取得開始前にホストの復帰を行う（Phase 3C / Issue #243）
        self.events.wake_host();
        self.register_player_and_start(player, ended_rx, video_id);
        Ok(id)
    }

    /// プレイヤー登録と `emitter` 起動を同一ロック下で原子化し、開始ゲートで
    /// `on_video_start` 完了後に `emitter` 側の `on_video_end` 実行を許可する。
    /// ロック解放後に残存している場合のみ SponsorBlock 取得を開始する。
    fn register_player_and_start(
        &self,
        player: Arc<MpvPlayer>,
        ended_rx: broadcast::Receiver<EndedSignal>,
        video_id: &str,
    ) {
        let id = player.instance_id();
        let (start_tx, start_rx) = oneshot::channel();
        {
            let mut g = lock(&self.players);
            let emitter = self.spawn_emitter(player.clone(), ended_rx, start_rx);
            g.insert(
                id,
                PlayerEntry {
                    player: player.clone(),
                    emitter,
                },
            );
        }
        self.players_changed.notify_waiters();
        (self.on_video_start)(video_id);
        let _ = start_tx.send(());
        if lock(&self.players).contains_key(&id) {
            Self::spawn_sponsor_fetch(&self.db, &self.http, player, video_id.to_string());
        }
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
        let http = http.clone();
        let gen = player.sponsor_generation();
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
    #[cfg(test)]
    pub(crate) fn insert_test_player(&self, player: Arc<MpvPlayer>) {
        let id = player.instance_id();
        let emitter = tokio::spawn(std::future::pending::<()>());
        lock(&self.players).insert(id, PlayerEntry { player, emitter });
        self.players_changed.notify_waiters();
    }

    /// テスト用: 指定インスタンスを管理表から外し、`players_changed` を通知する。
    #[cfg(test)]
    pub(crate) fn remove_test_player(&self, instance_id: u32) {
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

    /// `player_switch` の実体。稼働中インスタンスの再生内容を別動画へ
    /// 読み替える（実行中キューの「ここから連続再生」再開始で窓を増やさず
    /// 同じ mpv へ引き継ぐセッション引き継ぎ用、FR-26）。
    /// 切り替え前に現在項目の再生位置を履歴へ保存し、読み替えで発生する
    /// 旧ファイルの end-file は replace 予約で終端扱いしない
    /// （終端→継続の流れを起こさない）。読み替え後は武装キューを空に戻す
    /// （旧スナップショットの項目が新しい再生の終端へ継続しないよう。
    /// 呼び出し側が直後に `player_set_queue` で張り替える）。
    /// 存在しないインスタンスでは MpvError::NoSuchInstance。
    pub async fn switch(
        &self,
        instance_id: u32,
        video_id: &str,
        start_sec: f64,
    ) -> Result<(), MpvError> {
        let player = {
            let g = lock(&self.players);
            g.get(&instance_id).map(|e| e.player.clone())
        }
        .ok_or(MpvError::NoSuchInstance(instance_id))?;
        let prev_video = player.video_id();
        persist_now(&self.db, &player, player.terminal_completed()).await;
        player.switch_video(video_id, start_sec).await?;
        player.set_queue(Vec::new(), false, None);
        self.players_changed.notify_waiters();
        // 再生開始時点で履歴行を確保（タイトルは media-title 変化で追従）
        {
            let db = self.db.clone();
            let vid = video_id.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = db.history_upsert(&vid) {
                    tracing::warn!(video_id = %vid, error = %e, "履歴行の作成に失敗");
                }
            })
            .await;
        }
        (self.on_video_start)(video_id);
        Self::spawn_sponsor_fetch(&self.db, &self.http, player.clone(), video_id.to_string());
        if prev_video != video_id {
            let has_other =
                has_other_player_for_video(&lock(&self.players), &prev_video, Some(instance_id));
            (self.on_video_end)(&prev_video, false, true, has_other);
        }
        Ok(())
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

    /// 画質・PO Token・yt-dlp パス・タイムアウト等の設定変更を稼働中インスタンスの
    /// 先読み状態機械へ通知し、条件が変わったキャッシュを即時破棄して再評価する。
    pub fn refresh_prefetch_all(&self) {
        let players: Vec<Arc<MpvPlayer>> = lock(&self.players)
            .values()
            .map(|e| e.player.clone())
            .collect();
        for p in players {
            p.reevaluate_prefetch();
        }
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

    /// `player_close` の実体。最終位置を保存してから mpv を止める。
    /// 既に終端処理済み（emitter が除去済み）のインスタンスに対しても冪等に成功する。
    pub async fn close(&self, instance_id: u32) -> Result<(), MpvError> {
        let entry = lock(&self.players).remove(&instance_id);
        let Some(PlayerEntry { player, emitter }) = entry else {
            // 終端イベントで既に掃除済み。close は冪等に成功させる。
            tracing::debug!(instance_id, "close 対象のインスタンスは既に存在しない");
            return Ok(());
        };
        self.players_changed.notify_waiters();
        let video_id = player.video_id();
        emitter.abort();
        let _ = emitter.await;
        player.abort_pump().await;
        // 終端理由が eof なら completed を維持して保存する（途中保存で上書きしない）
        self.persist_history(&player, player.terminal_completed())
            .await;
        player.shutdown().await;
        // 手動 close は emitter を先に止めるため player://ended が出ない。
        // 別ウィンドウ（チャットポップアップ等）がインスタンス消滅を検知できる
        // よう、クローズ専用のイベントをここで出す（FR-27、仕様決定 AT）
        emit_event(self.events.as_ref(), AppEvent::PlayerClosed { instance_id });
        let has_other = has_other_player_for_video(&lock(&self.players), &video_id, None);
        (self.on_video_end)(&video_id, true, false, has_other);
        Ok(())
    }

    /// アプリ終了時のクリーンアップ。全インスタンスを止める。
    pub async fn close_all(&self) {
        let entries: Vec<PlayerEntry> = lock(&self.players).drain().map(|(_, e)| e).collect();
        if !entries.is_empty() {
            self.players_changed.notify_waiters();
        }
        let mut closing = tokio::task::JoinSet::new();
        for PlayerEntry { player, emitter } in entries {
            let db = self.db.clone();
            closing.spawn(async move {
                emitter.abort();
                let _ = emitter.await;
                player.abort_pump().await;
                persist_now(&db, &player, player.terminal_completed()).await;
                player.shutdown().await;
            });
        }
        while let Some(res) = closing.join_next().await {
            if let Err(e) = res {
                tracing::warn!(error = %e, "プレイヤー終了タスクが失敗");
            }
        }
    }

    /// 状態のサンプリング送出と履歴の定期保存。
    /// 終了通知を受けたら最終保存・UI への ended 送出をして、エントリを外して mpv を止める。
    /// 終端で mpv プロセスを残さないのは、UI がカードを外した後もプロセスが浮遊するのを防ぐため。
    /// あわせて IPC 無応答ウォッチドッグ（仕様決定 BE）を載せ、検知時は同一
    /// インスタンス内で mpv を再起動する（上限超過時は reason=error の終端経路へ切替）。
    fn spawn_emitter(
        &self,
        player: Arc<MpvPlayer>,
        mut ended_rx: broadcast::Receiver<EndedSignal>,
        start_rx: oneshot::Receiver<()>,
    ) -> JoinHandle<()> {
        let events = Arc::clone(&self.events);
        let db = self.db.clone();
        let http = self.http.clone();
        let players = Arc::clone(&self.players);
        let players_changed = Arc::clone(&self.players_changed);
        let on_video_end = Arc::clone(&self.on_video_end);
        let on_video_start = Arc::clone(&self.on_video_start);
        let state_dirty = player.state_dirty();
        tokio::spawn(async move {
            let mut start_rx = Some(start_rx);
            let mut ticker = tokio::time::interval(EMIT_INTERVAL);
            let mut watchdog_paused = false;
            let mut watchdog = tokio::time::interval(WATCHDOG_INTERVAL);
            let mut ping_fails: u32 = 0;
            let mut emitter_state = EmitterState::new(Instant::now());
            enum EmitterWake {
                Tick,
                Dirty,
                Watchdog,
                Ended(Result<EndedSignal, broadcast::error::RecvError>),
            }
            loop {
                if watchdog_paused != emitter_state.paused_mode {
                    watchdog_paused = emitter_state.paused_mode;
                    let interval = watchdog_interval_for(watchdog_paused);
                    watchdog = tokio::time::interval_at(Instant::now() + interval, interval);
                }
                let wake = if emitter_state.paused_mode {
                    let dirty = state_dirty.notified();
                    tokio::pin!(dirty);
                    dirty.as_mut().enable();

                    if emitter_state.needs_snapshot_on_paused_check(player.state_gen()) {
                        let (snap, snap_gen) = player.snapshot_with_gen();
                        let (emit, persist, resumed) =
                            emitter_state.on_paused_check(&snap, snap_gen, Instant::now());
                        if emit {
                            let ev = Arc::new(AppEvent::PlayerState(snap));
                            events.emit(Arc::clone(&ev));
                            if persist {
                                if let AppEvent::PlayerState(ref s) = *ev {
                                    persist_snapshot_async(&db, s, player.terminal_completed())
                                        .await;
                                }
                            }
                        } else if persist {
                            persist_snapshot_async(&db, &snap, player.terminal_completed()).await;
                        }
                        if resumed {
                            ticker.reset();
                            continue;
                        }
                    }

                    tokio::select! {
                        _ = &mut dirty => EmitterWake::Dirty,
                        _ = watchdog.tick() => EmitterWake::Watchdog,
                        signal = ended_rx.recv() => EmitterWake::Ended(signal),
                    }
                } else {
                    tokio::select! {
                        _ = ticker.tick() => EmitterWake::Tick,
                        _ = watchdog.tick() => EmitterWake::Watchdog,
                        signal = ended_rx.recv() => EmitterWake::Ended(signal),
                    }
                };
                match wake {
                    EmitterWake::Tick => {
                        crate::util::perf::log_wakeup("spawn_emitter");
                        let now = Instant::now();
                        if emitter_state.needs_snapshot_on_active_tick(player.state_gen(), now) {
                            let (snap, snap_gen) = player.snapshot_with_gen();
                            let (emit, persist) =
                                emitter_state.on_active_tick(&snap, snap_gen, now);
                            if emit {
                                let ev = Arc::new(AppEvent::PlayerState(snap));
                                events.emit(Arc::clone(&ev));
                                if persist {
                                    if let AppEvent::PlayerState(ref s) = *ev {
                                        persist_snapshot_async(&db, s, player.terminal_completed())
                                            .await;
                                    }
                                }
                            } else if persist {
                                persist_snapshot_async(&db, &snap, player.terminal_completed())
                                    .await;
                            }
                        }
                    }
                    EmitterWake::Dirty => {
                        crate::util::perf::log_wakeup("spawn_emitter");
                        // 次周回先頭の on_paused_check で即時 1 回送出・必要時保存して再び待機する
                    }
                    EmitterWake::Watchdog => {
                        crate::util::perf::log_wakeup("spawn_emitter_watchdog");
                        // IPC 無応答の検知（仕様決定 BE）。loadfile 処理中は
                        // オープン完了まで猶予し、猶予超過は wedge として扱う。
                        // 直近に IPC 受信がある間は ping を省略する
                        let current_watchdog_interval =
                            watchdog_interval_for(emitter_state.paused_mode);
                        let wedged = match player.loading_age() {
                            Some(age) => age > LOADING_GRACE,
                            None => {
                                if player.ipc_idle().await < current_watchdog_interval {
                                    ping_fails = 0;
                                    false
                                } else {
                                    match player.ping().await {
                                        Ok(()) => {
                                            ping_fails = 0;
                                            false
                                        }
                                        Err(_) => {
                                            ping_fails += 1;
                                            ping_fails >= WATCHDOG_PING_LIMIT
                                        }
                                    }
                                }
                            }
                        };
                        if !wedged {
                            continue;
                        }
                        tracing::warn!(
                            instance_id = player.instance_id(),
                            ping_fails,
                            "mpv が IPC 無応答と判定された"
                        );
                        // 回復済み（file-loaded 後 30 秒稼働）なら連続カウントを
                        // リセットしてから試行番号を採る
                        if player.healthy_for(RECOVERY_WINDOW) {
                            player.reset_restarts();
                        }
                        let attempt = player.bump_restarts();
                        let mut give_up = attempt > MAX_RESTARTS;
                        if !give_up {
                            let video_id = player.video_id();
                            emit_event(
                                events.as_ref(),
                                AppEvent::PlayerRestarted {
                                    instance_id: player.instance_id(),
                                    video_id: video_id.clone(),
                                    attempt: Some(attempt),
                                },
                            );
                            match player.respawn().await {
                                Ok(()) => {
                                    ping_fails = 0;
                                    Self::spawn_sponsor_fetch(&db, &http, player.clone(), video_id);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        instance_id = player.instance_id(),
                                        error = %e,
                                        "mpv の自動再起動に失敗"
                                    );
                                    give_up = true;
                                }
                            }
                        }
                        if give_up {
                            // 再起動上限の超過・再起動自体の失敗は、通常の終端
                            // reason=error 経路へ切り替えて失敗を通知する。
                            // 先にポンプとプロセスを潰してから終端を注入し、
                            // 後続の Disconnected が先着して reason が
                            // process_exit へ化けるのを防ぐ。ワーカー終了済みのため
                            // 連続再生は抑止する。
                            player.abort_pump().await;
                            player.kill_child().await;
                            player.end_terminal_only("error");
                        }
                    }
                    EmitterWake::Ended(signal) => {
                        let signal = signal.unwrap_or_else(|_| EndedSignal::plain("unknown"));
                        let reason = signal.reason;
                        let kept_open = signal.kept_open;
                        let allow_continue = signal.allow_continue;
                        let error_kind = signal.error_kind;
                        let error_detail = signal.error_detail;
                        // close_on_eof=off で残されたインスタンスの後続終端
                        // （窓の手動終了等）でも履歴の completed を維持する
                        // （FR-43、仕様決定 BS）
                        let completed = reason == "eof" || player.terminal_completed();
                        persist_now(&db, &player, completed).await;
                        let ended_video = player.video_id();
                        // 連続再生: 武装した次項目があれば同一 mpv で先頭から読み込む
                        // （FR-10、仕様決定 S。途中失敗の終端でも次へ進む暫定仕様）。
                        // ワーカー終了・IPC 切断済みの終端や非継続理由では次項目を消費しない。
                        // ロードに失敗した場合は通常どおり終端処理へ進む。
                        let ipc_disconnected = player.is_ipc_disconnected().await;
                        let mut continued = false;
                        let mut continued_video_id: Option<String> = None;
                        let mut continued_uid: Option<i64> = None;
                        if allow_continue && !ipc_disconnected {
                            if let Some(next) = player.take_next_for_end(&reason, &ended_video) {
                                let next_id = next.video_id.clone();
                                match player
                                    .continue_video(&next_id, 0.0, &reason, kept_open)
                                    .await
                                {
                                    Ok(()) => {
                                        continued = true;
                                        continued_video_id = Some(next_id.clone());
                                        continued_uid = Some(next.uid);
                                        players_changed.notify_waiters();
                                        {
                                            let db = db.clone();
                                            let vid = next_id.clone();
                                            let _ = tokio::task::spawn_blocking(move || {
                                                if let Err(e) = db.history_upsert(&vid) {
                                                    tracing::warn!(video_id = %vid, error = %e, "履歴行の作成に失敗");
                                                }
                                            })
                                            .await;
                                        }
                                        if let Some(rx) = start_rx.take() {
                                            let _ = rx.await;
                                        }
                                        (on_video_start)(&next_id);
                                        Self::spawn_sponsor_fetch(
                                            &db,
                                            &http,
                                            player.clone(),
                                            next_id,
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!(video_id = %next_id, error = %e, "連続再生の次項目ロードに失敗");
                                    }
                                }
                            }
                        }
                        // 終端時点の設定値で自動クローズを判定する（FR-43、
                        // 仕様決定 BS）。非継続の eof 終端だけが設定に従い、
                        // off（既定）ではインスタンスとカードを残す。
                        // ただし消費時点（または継続失敗後）に IPC が切断済みなら、
                        // 閉じたウィンドウの残留とウォッチドッグ誤再起動を防ぐため強制クローズする。
                        let ipc_disconnected_after = if ipc_disconnected || continued {
                            ipc_disconnected
                        } else {
                            player.is_ipc_disconnected().await
                        };
                        let close_on_eof = close_on_eof_enabled(
                            db.setting_get(SETTING_PLAYER_CLOSE_ON_EOF).ok().flatten(),
                        );
                        let close_instance = ipc_disconnected_after
                            || close_instance_on_end(&reason, continued, close_on_eof);
                        let payload = PlayerEnded {
                            instance_id: player.instance_id(),
                            video_id: ended_video.clone(),
                            reason,
                            continued,
                            continued_video_id: continued_video_id.clone(),
                            continued_uid,
                            armed_seq: player.armed_seq(),
                            closed: close_instance,
                            error_kind,
                            error_detail,
                        };
                        emit_event(events.as_ref(), AppEvent::PlayerEnded(payload));
                        if !close_instance {
                            // 継続再生、または close_on_eof=off の eof 終端で
                            // インスタンスを残す。残す eof 経路では終端理由を
                            // 解除し、後続の終端（窓の手動終了やシーク巻き戻し
                            // 後の再 eof）を受理できるようにする
                            if !continued {
                                player.rearm_after_eof();
                            } else if continued_video_id.as_deref() != Some(ended_video.as_str()) {
                                if let Some(rx) = start_rx.take() {
                                    let _ = rx.await;
                                }
                                let has_other = has_other_player_for_video(
                                    &lock(&players),
                                    &ended_video,
                                    Some(player.instance_id()),
                                );
                                (on_video_end)(&ended_video, false, true, has_other);
                            }
                            continue;
                        }
                        // 管理表から外し、ポンプを止めて mpv を終了させる。
                        // close() との競合は先に外した側が掃除を担い、後着側は冪等に成功する。
                        let (removed, has_other) = {
                            let mut g = lock(&players);
                            let removed = g.remove(&player.instance_id()).map(|entry| {
                                drop(entry.emitter);
                            });
                            let has_other = has_other_player_for_video(&g, &ended_video, None);
                            (removed.is_some(), has_other)
                        };
                        if removed {
                            players_changed.notify_waiters();
                        }
                        if let Some(rx) = start_rx.take() {
                            let _ = rx.await;
                        }
                        (on_video_end)(&ended_video, true, false, has_other);
                        player.abort_pump().await;
                        player.shutdown().await;
                        break;
                    }
                }
            }
        })
    }

    /// 終了時 / close 時の履歴保存。`completed` は終了理由 eof のときのみ立てる。
    async fn persist_history(&self, player: &MpvPlayer, completed: bool) {
        persist_now(&self.db, player, completed).await;
    }
}

/// `spawn_emitter` の再生中 / 一時停止中モード遷移と送出・保存判定（Phase 2A / CORE-OPT-16）。
///
/// `MpvPlayer.state` の単調増加世代 `state_gen` を比較することで、未変更ティックの
/// `PlayerState` 複製と全フィールド比較を省きつつ 5 秒定期保存と一時停止時即フラッシュを維持する。
struct EmitterState {
    last_sent_gen: Option<u64>,
    last_sent_position: Option<(String, f64)>,
    last_persist: Instant,
    paused_mode: bool,
}

impl EmitterState {
    fn new(now: Instant) -> Self {
        Self {
            last_sent_gen: None,
            last_sent_position: None,
            last_persist: now,
            paused_mode: false,
        }
    }

    /// 再生中 300ms ティック時に `PlayerState` スナップショット取得が必要か判定する。
    fn needs_snapshot_on_active_tick(&self, state_gen: u64, now: Instant) -> bool {
        self.last_sent_gen != Some(state_gen)
            || now.duration_since(self.last_persist) >= PERSIST_INTERVAL
    }

    /// 一時停止中の起床確認時に `PlayerState` スナップショット取得が必要か判定する。
    fn needs_snapshot_on_paused_check(&self, state_gen: u64) -> bool {
        self.last_sent_gen != Some(state_gen)
    }

    /// 再生中 300ms ティック時の判定。`(emit, persist)` を返す。
    /// `pause == false` から `pause == true` へ遷移した直後は未保存位置を 1 回フラッシュし、
    /// 次周回から一時停止モード（300ms タイマー停止）へ入る。
    fn on_active_tick(&mut self, snap: &PlayerState, state_gen: u64, now: Instant) -> (bool, bool) {
        let emit = self.last_sent_gen != Some(state_gen);
        let mut persist = false;
        if snap.pause {
            persist = true;
            self.last_persist = now;
            self.paused_mode = true;
        } else if now.duration_since(self.last_persist) >= PERSIST_INTERVAL {
            persist = true;
            self.last_persist = now;
        }
        if emit {
            self.last_sent_gen = Some(state_gen);
            self.last_sent_position = Some((snap.video_id.clone(), snap.position));
        }
        (emit, persist)
    }

    /// 一時停止中の `state_dirty` 起床時（または入室直後）の判定。
    /// `(emit, persist, resumed)` を返す。位置変化があるときのみ永続化する。
    fn on_paused_check(
        &mut self,
        snap: &PlayerState,
        state_gen: u64,
        now: Instant,
    ) -> (bool, bool, bool) {
        let position_changed =
            self.last_sent_position
                .as_ref()
                .is_none_or(|(prev_vid, prev_pos)| {
                    (*prev_pos - snap.position).abs() > f64::EPSILON || prev_vid != &snap.video_id
                });
        let emit = self.last_sent_gen != Some(state_gen);
        let persist = emit && position_changed;
        if persist {
            self.last_persist = now;
        }
        if emit {
            self.last_sent_gen = Some(state_gen);
            self.last_sent_position = Some((snap.video_id.clone(), snap.position));
        }
        let resumed = !snap.pause;
        if resumed {
            self.paused_mode = false;
        }
        (emit, persist, resumed)
    }
}

async fn persist_now(db: &Db, player: &MpvPlayer, completed: bool) {
    let snap = player.snapshot();
    persist_snapshot_async(db, &snap, completed).await;
}

/// 既存スナップショットから履歴保存に必要なスカラーのみを抽出し、
/// `spawn_blocking(...).await` で直列保存する（完了フラグ・最終位置の巻き戻り防止）。
async fn persist_snapshot_async(db: &Db, snap: &PlayerState, completed: bool) {
    let db = db.clone();
    let video_id = snap.video_id.clone();
    // mpv はタイトル未取得時に URL 片（`watch?v=...` や `https://...`）を
    // media-title に置く。その値を履歴へ書くとライブラリ表示が壊れるため、
    // URL 形式のタイトルは空として保存しない（行は既存タイトルを維持する）。
    let sanitized_title = sanitize_media_title(&snap.media_title).to_string();
    let position = snap.position;
    let duration = (snap.duration > 0.0).then_some(snap.duration as i64);
    let _ = tokio::task::spawn_blocking(move || {
        persist_history_scalars(
            &db,
            &video_id,
            &sanitized_title,
            position,
            duration,
            completed,
        );
    })
    .await;
}

fn persist_history_scalars(
    db: &Db,
    video_id: &str,
    sanitized_title: &str,
    position: f64,
    duration: Option<i64>,
    completed: bool,
) {
    if let Err(e) =
        db.history_update_progress(video_id, sanitized_title, position, duration, completed)
    {
        tracing::warn!(video_id = %video_id, error = %e, "履歴の保存に失敗");
    }
}

#[cfg(test)]
fn persist_snapshot(db: &Db, snap: &PlayerState, completed: bool) {
    let title = sanitize_media_title(&snap.media_title);
    persist_history_scalars(
        db,
        &snap.video_id,
        title,
        snap.position,
        (snap.duration > 0.0).then_some(snap.duration as i64),
        completed,
    );
}

/// 履歴保存用に media-title を検証する。URL 形式の値はタイトル未取得の
/// フォールバックなので空文字へ潰す。
fn sanitize_media_title(title: &str) -> &str {
    let t = title.trim();
    if t.starts_with("watch?") || t.starts_with("http://") || t.starts_with("https://") {
        ""
    } else {
        t
    }
}

/// 稼働中のエントリ列に条件を満たす別インスタンスが残っているか判定する。
/// `exclude_instance` を指定すると、遷移直前や切替元の自インスタンスを除外できる。
fn has_other_video_by<T>(
    entries: impl IntoIterator<Item = (u32, T)>,
    exclude_instance: Option<u32>,
    mut matches: impl FnMut(T) -> bool,
) -> bool {
    entries
        .into_iter()
        .any(|(id, item)| exclude_instance != Some(id) && matches(item))
}

/// 稼働中のプレイヤー群に同一動画を再生中の別インスタンスが残っているか判定する。
/// 遷移元自身を除外する場合は `exclude_instance` にそのインスタンス ID を渡す。
fn has_other_player_for_video(
    players: &HashMap<u32, PlayerEntry>,
    video_id: &str,
    exclude_instance: Option<u32>,
) -> bool {
    has_other_video_by(
        players.iter().map(|(&id, entry)| (id, &entry.player)),
        exclude_instance,
        |player| player.is_playing_video(video_id),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::has_other_video_by;

    fn has_other_video_id<'a>(
        entries: impl IntoIterator<Item = (u32, &'a str)>,
        video_id: &str,
        exclude_instance: Option<u32>,
    ) -> bool {
        has_other_video_by(entries, exclude_instance, |vid| vid == video_id)
    }

    /// DB-CP-11: 同動画残存プレイヤー判定の自己インスタンス除外（FR-93、仕様決定 DV）。
    /// 遷移元自身を除外したうえで他インスタンスの有無を正しく判定する。
    #[test]
    fn has_other_video_id_excludes_self() {
        let entries = [(1_u32, "vidA"), (2_u32, "vidB")];
        assert!(has_other_video_id(entries, "vidA", None));
        assert!(!has_other_video_id(entries, "vidA", Some(1)));

        let multi = [(1_u32, "vidA"), (2_u32, "vidA")];
        assert!(has_other_video_id(multi, "vidA", Some(1)));
        assert!(!has_other_video_id(multi, "vidC", None));
    }

    /// P2A-06: `EmitterState` の一時停止時 1 回フラッシュ＋タイマー停止および `state_dirty` 駆動を検証する。
    #[tokio::test(start_paused = true)]
    async fn p2a_06_emitter_state_pause_flush_and_dirty_wake() {
        use super::{EmitterState, PERSIST_INTERVAL};
        use crate::model::{PlayStatus, PlayerState};
        use std::time::Duration;
        use tokio::time::Instant;

        let make_snap = |pause: bool, pos: f64, vol: f64| PlayerState {
            instance_id: 1,
            video_id: "vid00000001".to_string(),
            pause,
            position: pos,
            duration: 300.0,
            fps: 30.0,
            state: if pause {
                PlayStatus::Paused
            } else {
                PlayStatus::Playing
            },
            volume: vol,
            mute: false,
            speed: 1.0,
            media_title: "Test".to_string(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "auto".to_string(),
            is_live: false,
        };

        let t0 = Instant::now();
        let mut st = EmitterState::new(t0);

        // 再生中ティック（PERSIST_INTERVAL 未満）: emit=true, persist=false, paused_mode=false
        assert!(st.needs_snapshot_on_active_tick(1, t0));
        let (emit, persist) = st.on_active_tick(&make_snap(false, 10.0, 100.0), 1, t0);
        assert!(emit);
        assert!(!persist);
        assert!(!st.paused_mode);

        // 同一世代かつ PERSIST_INTERVAL 未満: スナップショット取得自体をスキップできる
        let t0_5 = t0 + Duration::from_millis(300);
        assert!(!st.needs_snapshot_on_active_tick(1, t0_5));

        // 同一世代でも PERSIST_INTERVAL 経過時は 5 秒定期保存のためスナップショット取得・永続化
        let t_persist = t0 + PERSIST_INTERVAL;
        assert!(st.needs_snapshot_on_active_tick(1, t_persist));
        let (emit, persist) = st.on_active_tick(&make_snap(false, 10.0, 100.0), 1, t_persist);
        assert!(!emit);
        assert!(persist);
        assert!(!st.paused_mode);

        // pause == false -> true 遷移直後: PERSIST_INTERVAL 未満でも未保存位置を 1 回フラッシュし一時停止モードへ
        let t1 = t_persist + Duration::from_secs(1);
        let (emit, persist) = st.on_active_tick(&make_snap(true, 11.0, 100.0), 2, t1);
        assert!(emit);
        assert!(persist);
        assert!(st.paused_mode);

        // 一時停止モード入室直後（状態変化なし）: 送出も保存もせず待機継続
        assert!(!st.needs_snapshot_on_paused_check(2));
        let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 11.0, 100.0), 2, t1);
        assert!(!emit);
        assert!(!persist);
        assert!(!resumed);
        assert!(st.paused_mode);

        // 一時停止中の音量変更（位置変化なし）: 1 回だけ送出し、位置保存は行わない
        let t2 = t1 + PERSIST_INTERVAL + Duration::from_secs(10);
        assert!(st.needs_snapshot_on_paused_check(3));
        let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 11.0, 50.0), 3, t2);
        assert!(emit);
        assert!(!persist);
        assert!(!resumed);
        assert!(st.paused_mode);

        // 一時停止中のシーク（位置変化あり）: 1 回だけ送出し、位置を保存して待機へ戻る
        let t3 = t2 + Duration::from_secs(1);
        let (emit, persist, resumed) = st.on_paused_check(&make_snap(true, 42.0, 50.0), 4, t3);
        assert!(emit);
        assert!(persist);
        assert!(!resumed);
        assert!(st.paused_mode);

        // 再生再開（pause == false）: 1 回送出し、一時停止モードを解除して 300ms タイマーへ戻る
        let t4 = t3 + Duration::from_secs(1);
        let (emit, persist, resumed) = st.on_paused_check(&make_snap(false, 42.0, 50.0), 5, t4);
        assert!(emit);
        assert!(!persist);
        assert!(resumed);
        assert!(!st.paused_mode);
    }

    /// P2A-08: `close_on_eof=off` の EOF 保持直後に一時停止フラッシュが走っても、
    /// `TerminalTracker::is_completed()` を伝播することで `watch_history.completed` と
    /// `position_sec = 0.0` が上書きされないことを検証する。
    #[tokio::test(start_paused = true)]
    async fn p2a_08_eof_kept_pause_flush_preserves_completed_flag() {
        use super::{persist_snapshot, EmitterState};
        use crate::db::Db;
        use crate::model::{PlayStatus, PlayerState};
        use crate::mpv::terminal::TerminalTracker;
        use std::time::Duration;
        use tokio::time::Instant;

        let db = Db::connect_in_memory().unwrap();
        db.history_upsert("vid_eof_001").unwrap();

        let terminal = TerminalTracker::default();
        assert!(terminal.on_end_file("eof"));
        terminal.rearm_after_eof();
        assert!(terminal.completed());

        let snap_eof = PlayerState {
            instance_id: 1,
            video_id: "vid_eof_001".to_string(),
            pause: true,
            position: 299.5,
            duration: 300.0,
            fps: 30.0,
            state: PlayStatus::Ended,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: "EOF Video".to_string(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "auto".to_string(),
            is_live: false,
        };

        // 1. Ended 経路での完了保存
        persist_snapshot(&db, &snap_eof, true);
        let h1 = db.history_get("vid_eof_001").unwrap().unwrap();
        assert!(h1.completed);
        assert_eq!(h1.position_sec, 0);

        // 2. 直後の 300ms ティックで pause=true による一時停止フラッシュが発火
        let t0 = Instant::now();
        let mut st = EmitterState::new(t0);
        let (_emit, persist) = st.on_active_tick(&snap_eof, 1, t0 + Duration::from_millis(300));
        assert!(persist);
        assert!(st.paused_mode);
        persist_snapshot(&db, &snap_eof, terminal.completed());

        let h2 = db.history_get("vid_eof_001").unwrap().unwrap();
        assert!(
            h2.completed,
            "EOF 保持中の一時停止フラッシュで completed が維持されるべき"
        );
        assert_eq!(h2.position_sec, 0);
    }

    /// CORE-OPT-14: 非 Tokio コンテキストから `PlayerManager::new` を呼んでも
    /// `Handle::try_current()` 分岐によりパニックせず、現在 PID のログを保護しつつ古いログを掃除する。
    #[test]
    fn player_manager_new_prunes_logs_outside_tokio_without_panic() {
        use super::PlayerManager;
        use crate::db::Db;
        use crate::ports::{NoopEventSink, NoopMonitorProvider};
        use std::path::PathBuf;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let cur_log = dir.path().join(format!("mpv-{pid}-1-1.log"));
        std::fs::write(&cur_log, b"cur").unwrap();
        for i in 0..12 {
            let p = dir.path().join(format!("mpv-1-{i}-1.log"));
            std::fs::write(&p, b"old").unwrap();
        }

        let db = Db::connect_in_memory().unwrap();
        let http = crate::util::http::HttpClients::new().unwrap().standard;
        let _mgr = PlayerManager::new(
            Arc::new(NoopEventSink),
            Arc::new(NoopMonitorProvider),
            db,
            PathBuf::from("."),
            crate::yt::YtDlpResolver::new(None),
            None,
            Some(dir.path().to_path_buf()),
            http,
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        );

        assert!(cur_log.exists());
        let old_count = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("mpv-1-"))
            .count();
        assert_eq!(old_count, super::MPV_LOG_KEEP);
    }

    /// CORE-OPT-14: Tokio ランタイムへ enter 済みのコンテキストから `PlayerManager::new` を呼ぶと、
    /// `Handle::try_current()` が `Ok` となり `spawn_blocking` 経由で古いログが掃除され現在 PID ログが保護される。
    #[tokio::test]
    async fn player_manager_new_prunes_logs_async_when_tokio_entered() {
        use super::PlayerManager;
        use crate::db::Db;
        use crate::ports::{NoopEventSink, NoopMonitorProvider};
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let cur_log = dir.path().join(format!("mpv-{pid}-2-1.log"));
        std::fs::write(&cur_log, b"cur").unwrap();
        for i in 0..12 {
            let p = dir.path().join(format!("mpv-2-{i}-1.log"));
            std::fs::write(&p, b"old").unwrap();
        }

        let db = Db::connect_in_memory().unwrap();
        let http = crate::util::http::HttpClients::new().unwrap().standard;
        let _mgr = PlayerManager::new(
            Arc::new(NoopEventSink),
            Arc::new(NoopMonitorProvider),
            db,
            PathBuf::from("."),
            crate::yt::YtDlpResolver::new(None),
            None,
            Some(dir.path().to_path_buf()),
            http,
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let old_count = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("mpv-2-"))
                .count();
            if old_count == super::MPV_LOG_KEEP {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "spawn_blocking によるログ掃除が完了しませんでした (old_count={old_count})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cur_log.exists());
    }

    /// CORE-OPT-14: `persist_snapshot_async` は必要スカラーのみ抽出して `spawn_blocking(...).await` で
    /// 直列保存し、完了フラグと最終位置の順序逆転・巻き戻りを起こさない。
    #[tokio::test]
    async fn persist_snapshot_async_serializes_progress_and_completed_flag() {
        use super::persist_snapshot_async;
        use crate::db::Db;
        use crate::model::{PlayStatus, PlayerState};

        let db = Db::connect_in_memory().unwrap();
        db.history_upsert("vid_async_01").unwrap();

        let mut snap = PlayerState {
            instance_id: 1,
            video_id: "vid_async_01".to_string(),
            pause: false,
            position: 120.0,
            duration: 300.0,
            fps: 30.0,
            state: PlayStatus::Playing,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: "https://www.youtube.com/watch?v=vid_async_01".to_string(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "no".to_string(),
            is_live: false,
        };
        persist_snapshot_async(&db, &snap, false).await;
        let h1 = db.history_get("vid_async_01").unwrap().unwrap();
        assert_eq!(h1.position_sec, 120);
        assert!(!h1.completed);
        assert!(h1.title.is_empty());

        snap.media_title = "Valid Title".to_string();
        snap.position = 299.0;
        persist_snapshot_async(&db, &snap, true).await;
        let h2 = db.history_get("vid_async_01").unwrap().unwrap();
        assert!(h2.completed);
        assert_eq!(h2.position_sec, 0);
        assert_eq!(h2.title, "Valid Title");
    }

    /// CORE-OPT-15 Option A: 一時停止中はウォッチドッグ間隔を 60 秒へ伸長し、
    /// 再開時に即 15 秒へ復帰することを検証する（停止 Option B は禁止）。
    #[test]
    fn watchdog_interval_adapts_for_pause_and_resume() {
        use super::{watchdog_interval_for, WATCHDOG_INTERVAL, WATCHDOG_PAUSED_INTERVAL};
        use std::time::Duration;

        assert_eq!(WATCHDOG_INTERVAL, Duration::from_secs(15));
        assert_eq!(WATCHDOG_PAUSED_INTERVAL, Duration::from_secs(60));
        assert_eq!(watchdog_interval_for(false), Duration::from_secs(15));
        assert_eq!(watchdog_interval_for(true), Duration::from_secs(60));
    }

    fn build_test_manager(
        on_video_end: super::VideoEndHook,
        on_video_start: super::VideoStartHook,
    ) -> super::PlayerManager {
        use crate::db::Db;
        use crate::ports::{NoopEventSink, NoopMonitorProvider};
        use std::path::PathBuf;

        let db = Db::connect_in_memory().unwrap();
        // テスト中に SponsorBlock へ外部通信させない
        db.setting_set(crate::sponsor::SETTING_CATEGORIES, "{}")
            .unwrap();
        let http = crate::util::http::HttpClients::new().unwrap().standard;
        super::PlayerManager::new(
            Arc::new(NoopEventSink),
            Arc::new(NoopMonitorProvider),
            db,
            PathBuf::from("."),
            crate::yt::YtDlpResolver::new(None),
            None,
            None,
            http,
            on_video_end,
            on_video_start,
        )
    }

    /// CR-01: 登録直前に終端通知が積まれていても、`spawn_emitter` と `insert` の原子化により
    /// 管理表に死んだエントリが残留しない。
    #[tokio::test]
    async fn cr01_early_end_before_insert_does_not_leak_dead_entry() {
        use super::super::player::MpvPlayer;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;

        let end_seen = Arc::new(AtomicBool::new(false));
        let end_notify = Arc::new(Notify::new());
        let mgr = build_test_manager(
            {
                let end_seen = Arc::clone(&end_seen);
                let end_notify = Arc::clone(&end_notify);
                Arc::new(move |_vid, closed, _changed, _has_other| {
                    assert!(closed);
                    end_seen.store(true, Ordering::SeqCst);
                    end_notify.notify_one();
                })
            },
            Arc::new(|_| {}),
        );

        let player = MpvPlayer::new_for_replay_test(1, "vid_cr01_early", 0.0, false).await;
        let ended_rx = player.subscribe_ended();
        player.end_terminal_only("error");

        mgr.register_player_and_start(player, ended_rx, "vid_cr01_early");

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = end_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if end_seen.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("即時終端の on_video_end が完了すること");

        assert!(!mgr.has_active_players());
        assert!(mgr.list().is_empty());
    }

    /// CR-01: 即時終端が `on_video_start` 実行中に到着しても、開始ゲートにより
    /// `on_video_start` の完了後にのみ `on_video_end` が呼ばれる。
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn cr01_on_video_start_completes_before_on_video_end_on_immediate_end() {
        use super::super::player::MpvPlayer;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;
        use std::time::Duration;
        use tokio::sync::{oneshot, Notify};

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (start_entered_tx, start_entered_rx) = oneshot::channel::<()>();
        let start_entered_tx = Arc::new(Mutex::new(Some(start_entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let end_seen = Arc::new(AtomicBool::new(false));
        let end_notify = Arc::new(Notify::new());

        let mgr = Arc::new(build_test_manager(
            {
                let order = Arc::clone(&order);
                let end_seen = Arc::clone(&end_seen);
                let end_notify = Arc::clone(&end_notify);
                Arc::new(move |_vid, closed, _changed, _has_other| {
                    assert!(closed);
                    order.lock().unwrap().push("end");
                    end_seen.store(true, Ordering::SeqCst);
                    end_notify.notify_one();
                })
            },
            {
                let order = Arc::clone(&order);
                let start_entered_tx = Arc::clone(&start_entered_tx);
                let release_rx = Arc::clone(&release_rx);
                Arc::new(move |_vid| {
                    order.lock().unwrap().push("start_begin");
                    if let Some(tx) = start_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = release_rx.lock().unwrap().take().unwrap();
                    rx.recv().unwrap();
                    order.lock().unwrap().push("start_end");
                })
            },
        ));

        let player = MpvPlayer::new_for_replay_test(2, "vid_cr01_order", 0.0, false).await;
        let ended_rx = player.subscribe_ended();
        player.end_terminal_only("error");

        // 同期フック `on_video_start` 内で意図的に待機するため、Tokio ワーカースレッドの
        // LIFO スロットに `emitter` を滞留させないよう `spawn_blocking` 上から登録する。
        let handle = tokio::runtime::Handle::current();
        let reg_task = tokio::task::spawn_blocking({
            let mgr = Arc::clone(&mgr);
            let player = Arc::clone(&player);
            move || {
                let _guard = handle.enter();
                mgr.register_player_and_start(player, ended_rx, "vid_cr01_order");
            }
        });

        tokio::time::timeout(Duration::from_secs(5), start_entered_rx)
            .await
            .expect("on_video_start への進入待機がタイムアウト")
            .unwrap();

        // emitter が即時終端を処理して管理表から外し、開始ゲートで待機していることを保証する
        tokio::time::timeout(Duration::from_secs(5), async {
            let changed = mgr.players_changed();
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !mgr.has_active_players() {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("emitter がエントリを除去すること");

        assert_eq!(*order.lock().unwrap(), vec!["start_begin"]);
        assert!(!end_seen.load(Ordering::SeqCst));

        release_tx.send(()).unwrap();
        reg_task.await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = end_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if end_seen.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("開始ゲート解放後に on_video_end が完了すること");

        assert_eq!(
            *order.lock().unwrap(),
            vec!["start_begin", "start_end", "end"]
        );
        assert!(!mgr.has_active_players());
    }

    /// CR-03: `close` および `close_all` は `emitter.abort()` 後に `emitter.await` を完了してから
    /// `abort_pump`・永続化・`shutdown`・`on_video_end` へ進む。
    #[tokio::test]
    async fn cr03_close_and_close_all_await_emitter_before_shutdown() {
        use super::super::player::MpvPlayer;
        use super::PlayerEntry;
        use crate::util::lock;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;

        struct DropObserver {
            player: Arc<MpvPlayer>,
            initial_load_gen: u64,
            dropped: Arc<AtomicBool>,
            dropped_before_abort_pump: Arc<AtomicBool>,
        }
        impl Drop for DropObserver {
            fn drop(&mut self) {
                let unchanged = self.player.load_gen_for_test() == self.initial_load_gen;
                self.dropped_before_abort_pump
                    .store(unchanged, Ordering::SeqCst);
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let close_dropped = Arc::new(AtomicBool::new(false));
        let close_before_abort_pump = Arc::new(AtomicBool::new(false));
        let end_saw_dropped = Arc::new(AtomicBool::new(false));
        let mgr = build_test_manager(
            {
                let close_dropped = Arc::clone(&close_dropped);
                let end_saw_dropped = Arc::clone(&end_saw_dropped);
                Arc::new(move |_vid, closed, _changed, _has_other| {
                    assert!(closed);
                    end_saw_dropped.store(close_dropped.load(Ordering::SeqCst), Ordering::SeqCst);
                })
            },
            Arc::new(|_| {}),
        );

        let p1 = MpvPlayer::new_for_replay_test(11, "vid_cr03_close", 12.0, false).await;
        let started1 = Arc::new(Notify::new());
        let emitter1 = {
            let observer = DropObserver {
                player: Arc::clone(&p1),
                initial_load_gen: p1.load_gen_for_test(),
                dropped: Arc::clone(&close_dropped),
                dropped_before_abort_pump: Arc::clone(&close_before_abort_pump),
            };
            let started = Arc::clone(&started1);
            tokio::spawn(async move {
                let _observer = observer;
                started.notify_one();
                std::future::pending::<()>().await;
            })
        };
        tokio::time::timeout(Duration::from_secs(5), started1.notified())
            .await
            .expect("close 用 emitter が開始すること");
        lock(&mgr.players).insert(
            p1.instance_id(),
            PlayerEntry {
                player: Arc::clone(&p1),
                emitter: emitter1,
            },
        );

        mgr.close(p1.instance_id()).await.unwrap();
        assert!(close_dropped.load(Ordering::SeqCst));
        assert!(
            close_before_abort_pump.load(Ordering::SeqCst),
            "close は abort_pump 前に emitter 終了を待機すること"
        );
        assert!(end_saw_dropped.load(Ordering::SeqCst));

        let close_all_dropped = Arc::new(AtomicBool::new(false));
        let close_all_before_abort_pump = Arc::new(AtomicBool::new(false));
        let p2 = MpvPlayer::new_for_replay_test(12, "vid_cr03_close_all", 34.0, false).await;
        let started2 = Arc::new(Notify::new());
        let emitter2 = {
            let observer = DropObserver {
                player: Arc::clone(&p2),
                initial_load_gen: p2.load_gen_for_test(),
                dropped: Arc::clone(&close_all_dropped),
                dropped_before_abort_pump: Arc::clone(&close_all_before_abort_pump),
            };
            let started = Arc::clone(&started2);
            tokio::spawn(async move {
                let _observer = observer;
                started.notify_one();
                std::future::pending::<()>().await;
            })
        };
        tokio::time::timeout(Duration::from_secs(5), started2.notified())
            .await
            .expect("close_all 用 emitter が開始すること");
        lock(&mgr.players).insert(
            p2.instance_id(),
            PlayerEntry {
                player: Arc::clone(&p2),
                emitter: emitter2,
            },
        );

        mgr.close_all().await;
        assert!(close_all_dropped.load(Ordering::SeqCst));
        assert!(
            close_all_before_abort_pump.load(Ordering::SeqCst),
            "close_all は abort_pump 前に emitter 終了を待機すること"
        );
        assert!(!mgr.has_active_players());
    }
}
