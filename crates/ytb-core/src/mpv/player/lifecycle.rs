//! `MpvPlayer` のライフサイクル管理（起動・初期監視登録・自動再起動・終了回収）。
use super::commands::{
    build_set_overlay_meta_command, build_set_smtc_meta_command, OverlayMetaUpdate, SmtcMetaUpdate,
};
use super::guarded_state::GuardedPlayerState;
use super::state::{
    clone_ipc_error, ArmedQueue, FullscreenTrackState, LoadRetryState, SponsorState,
};
use super::{observed_properties_for_backend, EventPumpFn, LoadMeasureKind, MpvPlayer, QUIT_GRACE};
use crate::model::{PlayStatus, PlayerState};
use crate::mpv::error_diag::{RuntimeErrorLogBuffer, YtdlErrorBuffer};
use crate::mpv::ipc::IpcBatchCommand;
use crate::mpv::manifest_cache::ManifestCache;
use crate::mpv::player_args::{
    effective_ytdlp_program, log_file_path, mpv_args, parse_sid, prepare_mpv_log_file, SpawnOptions,
};
use crate::mpv::prefetch::{
    build_load_manifest_command_raw, PrefetchContext, PrefetchController, PrefetchKey,
    PrefetchResolverHook,
};
use crate::mpv::spawn::{ipc_endpoint, launch, loadfile_replace};
use crate::mpv::terminal::TerminalTracker;
#[cfg(test)]
use crate::mpv::IpcEvent;
#[cfg(any(test, feature = "test-support"))]
use crate::mpv::{IpcClient, DEFAULT_PIP_GEOMETRY, DEFAULT_YTDL_FORMAT};
use crate::mpv::{IpcError, MpvError, PlayerBackend};
use crate::ports::EventSink;
use crate::util::lock;
use serde_json::json;
use std::path::Path;
#[cfg(any(test, feature = "test-support"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::mpsc;
use tokio::sync::{broadcast, watch, RwLock};

/// `MpvPlayer::spawn` 途中でフューチャがキャンセルされた場合に `event_pump` を即座に中断し、
/// `Arc<MpvPlayer>` の強参照サイクルとワーカープロセス残留を防ぐ RAII ガード。
pub(super) struct SpawnPumpGuard(Option<tokio::task::AbortHandle>);

impl SpawnPumpGuard {
    pub(super) fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for SpawnPumpGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// 自動再起動（`respawn`）後に新プロセスへ復元する実行時プロパティ一覧を構築する
/// （仕様決定 BE・EJ）。フルスクリーンは `was_fullscreen == true` のときだけ送る。
pub(super) fn respawn_restore_properties(
    snap: &PlayerState,
    was_fullscreen: bool,
) -> Vec<(&'static str, serde_json::Value)> {
    let mut props = vec![
        ("mute", json!(snap.mute)),
        ("volume", json!(snap.volume)),
        ("speed", json!(snap.speed)),
        ("audio-device", json!(snap.audio_device)),
        ("pause", json!(snap.pause)),
    ];
    if was_fullscreen {
        props.push(("fullscreen", json!(true)));
    }
    if let Some(val) = parse_sid(&snap.sid) {
        props.push(("sid", val));
    }
    props
}

/// 自動再起動（`respawn`）時の起動引数末尾へ付与する `--sid=` 引数を構築する。
/// `extra_args` より後段へ配置することで、`ytb-player` のロード完了後復元と
/// 外部 `mpv` の `extra_args` 上書き抑止（`"no"` 復元含む）を両立する。
pub(super) fn respawn_sid_arg(sid: &str) -> Option<String> {
    match sid {
        "no" | "auto" => Some(format!("--sid={sid}")),
        _ => sid
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .map(|id| format!("--sid={id}")),
    }
}

/// 自動再起動（`respawn`）後に `ytb-player` へ再反映する `SmtcMetaUpdate` を構築する。
/// 外部 `mpv` 時および一度もメタ情報を保持していない場合（`--smtc=yes|no` のみで足りる）は `None`。
pub(super) fn respawn_smtc_meta_update(
    backend: PlayerBackend,
    smtc_enabled: bool,
    last_meta: &SmtcMetaUpdate,
) -> Option<SmtcMetaUpdate> {
    if backend != PlayerBackend::YtbPlayer || last_meta.is_empty() {
        return None;
    }
    let mut restore = last_meta.clone();
    restore.enabled = Some(smtc_enabled);
    Some(restore)
}

/// 自動再起動（`respawn`）後に `ytb-player` へ再反映する `OverlayMetaUpdate` を構築する。
/// 外部 `mpv` 時および一度もメタ情報を保持していない場合は `None`。
pub(super) fn respawn_overlay_meta_update(
    backend: PlayerBackend,
    last_meta: &OverlayMetaUpdate,
) -> Option<OverlayMetaUpdate> {
    if backend != PlayerBackend::YtbPlayer || last_meta.is_empty() {
        return None;
    }
    Some(last_meta.clone())
}

impl MpvPlayer {
    /// mpv を起動し、IPC ソケットに接続してプロパティ監視とファイルロードを行う。
    /// イベントポンプ（IPC イベント→状態変換）は player 内部が所有し、
    /// 終了・再起動の経路で張り替える。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn(
        instance_id: u32,
        socket_dir: &Path,
        opts: SpawnOptions,
        event_pump_fn: EventPumpFn,
        events: Arc<dyn EventSink>,
        play_requested_at: Option<Instant>,
        prefetch_ctx: Option<PrefetchContext>,
        explicit_format: Option<String>,
        prefetch_resolver_override: Option<PrefetchResolverHook>,
        manifest_cache: Arc<ManifestCache>,
    ) -> Result<Arc<Self>, MpvError> {
        let socket_path = ipc_endpoint(socket_dir, instance_id);
        // 同名ソケットが残っていれば掃除する（前回プロセスの残骸対策、Unix のみ）
        #[cfg(unix)]
        let _ = tokio::fs::remove_file(&socket_path).await;

        let log_file = log_file_path(&opts, instance_id, 1);
        if let Some(ref path) = log_file {
            prepare_mpv_log_file(path);
        }
        let args = mpv_args(&opts, &socket_path, log_file);
        let observed = observed_properties_for_backend(opts.backend);
        let (child, ipc, ev_rx) = launch(
            &opts.worker_program,
            opts.backend,
            &socket_path,
            &args,
            &observed,
        )
        .await?;

        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(0u64);
        let raw_po_token = opts
            .po_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let normalized_po_token =
            crate::mpv::effective_po_token_for_video(&opts.video_id, raw_po_token.as_deref());
        let prefetch = PrefetchController::new(
            opts.backend,
            prefetch_ctx,
            opts.ytdl_format.clone(),
            raw_po_token,
            opts.network_timeout_ms,
            opts.ytdlp_path.clone(),
            opts.js_runtime_deno.clone(),
            prefetch_resolver_override,
            manifest_cache,
        );
        let player = Arc::new(Self {
            instance_id,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn,
            child: tokio::sync::Mutex::new(child),
            socket_path,
            spawn_opts: Mutex::new(opts.clone()),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(play_requested_at.map(|t| (LoadMeasureKind::Initial, t))),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            runtime_errors: Mutex::new(RuntimeErrorLogBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            last_smtc_meta: Mutex::new(SmtcMetaUpdate::default()),
            last_overlay_meta: Mutex::new(OverlayMetaUpdate::default()),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: GuardedPlayerState::new(PlayerState {
                instance_id,
                video_id: opts.video_id.clone(),
                pause: false,
                position: 0.0,
                duration: 0.0,
                fps: 0.0,
                state: PlayStatus::Idle,
                // 起動引数で指定した初期値（FR-39）。監視経由で実値へ追従する
                volume: opts.initial_volume,
                mute: false,
                speed: opts.initial_speed,
                media_title: String::new(),
                format: opts.ytdl_format.clone(),
                // 起動直後は mpv 既定。監視経由で実値へ追従する
                audio_device: "auto".to_string(),
                // 字幕は再生開始時は既定オフ（--sid=no）。監視経由で実値へ追従する（Issue #428）
                sub_tracks: Arc::from([]),
                sid: "no".to_string(),
                is_live: false,
                backend: opts.backend,
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events,
            sponsor: Mutex::new(SponsorState::default()),
            fs_track: Mutex::new(FullscreenTrackState::default()),
            video_aspect: Mutex::new(None),
            tile_op: tokio::sync::Mutex::new(()),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend: opts.backend,
            explicit_format: Mutex::new(explicit_format),
            applied_ytdl_format: Mutex::new(opts.ytdl_format.clone()),
            applied_po_token: Mutex::new(normalized_po_token),
            applied_js_runtime_raw: Mutex::new(crate::yt::js_runtime_raw_option(
                opts.js_runtime_deno.as_deref(),
            )),
            applied_ytdlp_program: Mutex::new(effective_ytdlp_program(opts.ytdlp_path.as_deref())),
            applied_js_runtime_deno: Mutex::new(opts.js_runtime_deno.clone()),
            current_file_loaded: AtomicBool::new(false),
            pending_loadfile_key: Mutex::new(None),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: opts.wheel_script.is_some(),
        });

        // IPC イベント → 状態スナップショット/終了通知への変換ポンプ。
        // `loadfile_replace` 待機中に `spawn` フューチャが `abort()` されると、
        // `event_pump` が保持する `Arc<MpvPlayer>` 強参照サイクルにより `MpvPlayer` が Drop されず
        // 子プロセスが孤立残留するため、成功返却まで `AbortHandle` を RAII ガードで保護する。
        let pump_handle = tokio::spawn((player.event_pump_fn)(player.clone(), ev_rx));
        let mut pump_guard = SpawnPumpGuard::new(pump_handle.abort_handle());
        *player.pump.lock().await = Some(pump_handle);

        if let Err(e) = player
            .load_initial_media(opts.backend, opts.start_sec)
            .await
        {
            player.end_loading();
            // この時点ではまだマネージャ未登録なので、ここで mpv を確実に止める。
            pump_guard.disarm();
            player.abort_pump().await;
            player.shutdown().await;
            return Err(e);
        }
        pump_guard.disarm();
        Ok(player)
    }

    /// 初回起動時のメディアロードを行う。
    /// `PlayerBackend::YtbPlayer` かつ共有 VOD `ManifestCache` ヒット時は
    /// ytdl 差分同期を前置して `load-manifest`（`source_url` 必須）を 1 バッチ送信し、
    /// ワーカー拒否 `IpcError::Mpv(_)` 時はインラインで `loadfile` を送らず、
    /// `dispatch_ytb_player_batch_load` と同様に `event_pump` 側のゼロ待機
    /// `ManifestFallbackToLoadfile` へ委譲する。
    pub(super) async fn load_initial_media(
        &self,
        backend: PlayerBackend,
        start_sec: f64,
    ) -> Result<(), MpvError> {
        let video_id = self.video_id();
        let url = crate::mpv::watch_url_for_playback(&video_id);
        let options = json!({ "start": format!("{start_sec}") });
        let mut fallback_prefetch_key = None;
        if backend == PlayerBackend::YtbPlayer {
            let explicit_fmt = lock(&self.explicit_format).clone();
            let params = self
                .prefetch
                .resolve_effective_params(explicit_fmt.as_deref());
            let effective_po =
                crate::mpv::effective_po_token_for_video(&video_id, params.po_token.as_deref());
            let target_key = PrefetchKey {
                video_id,
                ytdl_format: params.ytdl_format.clone(),
                po_token: effective_po.clone(),
                ytdlp_program: params.ytdlp_program,
                js_runtime_deno: params.js_runtime_deno,
            };
            let cached_manifest_cmd =
                self.prefetch
                    .get_cached_manifest(&target_key)
                    .and_then(|entry| {
                        build_load_manifest_command_raw(&entry.manifest, start_sec, Some(&url))
                    });
            if let Some(load_manifest_cmd) = cached_manifest_cmd {
                let (sync_cmds, sync_js_deno) = self
                    .build_worker_ytdl_sync_commands_with_deno_snapshot(
                        &params.ytdl_format,
                        effective_po.as_deref(),
                    );
                let sync_len = sync_cmds.len();
                let mut commands: Vec<IpcBatchCommand> =
                    sync_cmds.into_iter().map(IpcBatchCommand::Json).collect();
                commands.push(IpcBatchCommand::RawJsonArray(load_manifest_cmd));
                self.arm_load_manifest(&url, options.clone());
                let results = self
                    .ipc
                    .read()
                    .await
                    .command_batch_mixed(commands)
                    .await
                    .map_err(MpvError::Ipc)?;
                if sync_len > 0
                    && results.len() >= sync_len
                    && results[..sync_len].iter().all(Result::is_ok)
                {
                    self.record_worker_ytdl_applied_with_deno(
                        &params.ytdl_format,
                        effective_po.as_deref(),
                        sync_js_deno,
                    );
                }
                return match results.get(sync_len) {
                    Some(Ok(_)) => Ok(()),
                    Some(Err(e)) if matches!(e, IpcError::Mpv(_)) => {
                        tracing::warn!(
                            instance_id = self.instance_id,
                            video_id = %target_key.video_id,
                            error = %e,
                            "初回 spawn の load-manifest がワーカーに拒否されたため loadfile フォールバックへ委譲する"
                        );
                        self.clear_load_requested_at();
                        self.prefetch.evict_cached_video(&target_key.video_id);
                        self.prefetch.cancel_all();
                        Ok(())
                    }
                    Some(Err(e)) => Err(MpvError::Ipc(clone_ipc_error(e))),
                    None => Err(MpvError::Ipc(IpcError::Closed)),
                };
            }
            fallback_prefetch_key = Some(self.applied_prefetch_key(target_key.video_id));
        }
        // ファイルロード（レジューム位置つき）。mpv 0.38 で loadfile の引数形式が
        // 変わったため loadfile_replace が新旧両形式に対応する。
        // options の値は文字列のみ受ける mpv（0.34 系など）があるため文字列で渡す。
        self.arm_load_with_prefetch_key(&url, options.clone(), fallback_prefetch_key);
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
            self.clear_pending_loadfile_key();
            return Err(MpvError::Ipc(e));
        }
        Ok(())
    }

    /// 生存確認用の軽いコマンド（ウォッチドッグの ping、仕様決定 BE）。
    /// 応答の中身は使わず、届くかどうかだけを見る。
    pub(crate) async fn ping(&self) -> Result<(), MpvError> {
        self.ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!("mpv-version")])
            .await
            .map(|_| ())
            .map_err(MpvError::Ipc)
    }

    /// IPC 受信が止まってからの経過時間（ウォッチドッグの判定入力）。
    pub(crate) async fn ipc_idle(&self) -> Duration {
        self.ipc.read().await.idle_for()
    }

    /// イベントポンプを止める。再起動・終了のどちらでも旧ポンプを先に
    /// 殺してから後始末を行い、古いイベントを本物の終端にしない。
    /// 進行中のエラー分類待機・再送タスクも世代更新で即時無効化する。
    pub(crate) async fn abort_pump(&self) {
        self.cancel_all_prefetch();
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        self.notify_ytdl_signal();
        if let Some(p) = self.pump.lock().await.take() {
            p.abort();
        }
    }

    /// mpv プロセスを即 kill する。応答しない wedge 状態のインスタンスを
    /// 捨てる用途で、quit コマンドが通らない前提で直接殺す。
    pub(crate) async fn kill_child(&self) {
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// IPC 無応答 wedge からの同一インスタンス再起動（仕様決定 BE）。
    /// 旧プロセスを kill してプロセス・IPC・イベントポンプを差し替え、
    /// 最終スナップショット位置で `loadfile` を再実行する。
    /// `instanceId`・PlayerState・連続再生の武装キューは保持し、
    /// 終了イベントは発火しない（再起動前の mpv プロセスだけを捨てる）。
    /// 失敗時は呼び出し側が打ち切り（終端 reason=error 経路）を決める。
    pub(crate) async fn respawn(self: &Arc<Self>) -> Result<(), MpvError> {
        let _op = self.respawn_op.lock().await;
        // 旧プロセスの wedge IPC を切る前に SponsorBlock 予約を無効化しておく
        self.sponsor_gen.fetch_add(1, Ordering::SeqCst);
        // 先に旧ポンプを止める: kill で上がる Disconnected を本物の終端に
        // しないため。ended_tx は保持するので emitter の購読は維持される
        self.abort_pump().await;
        self.clear_load_requested_at();
        {
            let mut child = self.child.lock().await;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        #[cfg(unix)]
        let _ = tokio::fs::remove_file(&self.socket_path).await;

        let generation = self.spawn_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let snap = self.snapshot();
        let was_fullscreen = lock(&self.fs_track).take_for_respawn();
        // 起動条件は現在値へ引き直す（画質・動画・PO Token・deno 解決結果の変更を温存し、
        // 非対応サービスでは PO Token を抑止する）
        let mut opts = lock(&self.spawn_opts).clone();
        opts.video_id = snap.video_id.clone();
        opts.ytdl_format = snap.format.clone();
        let explicit_fmt = lock(&self.explicit_format).clone();
        let effective_params = self
            .prefetch
            .resolve_effective_params(explicit_fmt.as_deref());
        let effective_po_token = crate::mpv::effective_po_token_for_video(
            &opts.video_id,
            effective_params.po_token.as_deref(),
        );
        opts.po_token = effective_po_token.clone();
        opts.js_runtime_deno = self.effective_js_runtime_deno();
        opts.ytdlp_path = self
            .prefetch
            .resolve_ytdlp_path_sync()
            .unwrap_or_else(|| opts.ytdlp_path.clone());
        let log_file = log_file_path(&opts, self.instance_id, generation);
        if let Some(ref path) = log_file {
            prepare_mpv_log_file(path);
        }
        let mut args = mpv_args(&opts, &self.socket_path, log_file);
        if let Some(sid_arg) = respawn_sid_arg(&snap.sid) {
            args.push(sid_arg);
        }

        let observed = observed_properties_for_backend(opts.backend);
        let (child, ipc, ev_rx) = launch(
            &opts.worker_program,
            opts.backend,
            &self.socket_path,
            &args,
            &observed,
        )
        .await?;
        let _switch = self.video_switch_op.lock().await;
        *self.ipc.write().await = ipc;
        *self.child.lock().await = child;
        self.ytdl_verbose_enabled.store(false, Ordering::Release);
        *self.pump.lock().await = Some(tokio::spawn((self.event_pump_fn)(self.clone(), ev_rx)));

        // 新プロセス用に終端トラッカーと SponsorBlock 状態を掃除する。
        // last_healthy は旧世代の file-loaded 時刻が残ると、新世代が
        // file-loaded へ達する前に wedge しても「回復済み」と誤判定されて
        // 再起動カウンタが毎回リセットされるため、ここで消す
        self.terminal.reset();
        lock(&self.runtime_errors).clear();
        self.current_file_loaded.store(false, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *lock(&self.applied_ytdl_format) = opts.ytdl_format.clone();
        *lock(&self.applied_po_token) = effective_po_token;
        {
            let mut spawn_opts = lock(&self.spawn_opts);
            spawn_opts.js_runtime_deno = opts.js_runtime_deno.clone();
            spawn_opts.ytdlp_path = opts.ytdlp_path.clone();
        }
        *lock(&self.applied_js_runtime_raw) =
            crate::yt::js_runtime_raw_option(opts.js_runtime_deno.as_deref());
        *lock(&self.applied_ytdlp_program) = effective_ytdlp_program(opts.ytdlp_path.as_deref());
        *lock(&self.applied_js_runtime_deno) = opts.js_runtime_deno.clone();
        *lock(&self.last_healthy) = None;
        self.reset_sponsor_state();
        *lock(&self.video_aspect) = None;
        self.mutate_state(|st| {
            let changed = st.state != PlayStatus::Idle || st.pause;
            st.state = PlayStatus::Idle;
            st.pause = false;
            // position は保持する（再ロードの開始位置とカード表示の連続性のため）
            ((), changed)
        });

        let url = crate::mpv::watch_url_for_playback(&self.video_id());
        let options = json!({ "start": format!("{}", snap.position) });
        let respawn_key = (opts.backend == PlayerBackend::YtbPlayer)
            .then(|| self.applied_prefetch_key(opts.video_id.clone()));
        self.arm_load_with_prefetch_key(&url, options.clone(), respawn_key);
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
            self.clear_pending_loadfile_key();
            self.end_loading();
            return Err(MpvError::Ipc(e));
        }
        // 実行時設定を新プロセスへ復元する（mpv は再起動で音量・速度・
        // 出力先・一時停止・フルスクリーンを既定へ戻す）。復元失敗は再開自体を止めない
        for (name, value) in respawn_restore_properties(&snap, was_fullscreen) {
            let _ = self
                .ipc
                .read()
                .await
                .command(vec![json!("set_property"), json!(name), value])
                .await;
        }
        // `ytb-player` 再起動後に最新の SMTC 有効状態と直前メタ情報を再反映する。
        // 起動引数 `--smtc=` の構築後に設定が更新されていても最新値を引き継ぐ。
        let smtc_restore = {
            let current_enabled = lock(&self.spawn_opts).smtc_enabled;
            let last_meta = lock(&self.last_smtc_meta).clone();
            respawn_smtc_meta_update(opts.backend, current_enabled, &last_meta)
        };
        if let Some(cmd) = smtc_restore.as_ref().and_then(build_set_smtc_meta_command) {
            let _ = self.ipc.read().await.command(cmd).await;
        }
        // `ytb-player` 再起動後に最新のオーバーレイメタ情報（表示言語等）を再反映する。
        let overlay_restore = {
            let last_meta = lock(&self.last_overlay_meta).clone();
            respawn_overlay_meta_update(opts.backend, &last_meta)
        };
        if let Some(cmd) = overlay_restore
            .as_ref()
            .and_then(build_set_overlay_meta_command)
        {
            let _ = self.ipc.read().await.command(cmd).await;
        }
        Ok(())
    }

    /// mpv を終了させる。quit を送り、猶予後に生きていれば kill する。
    pub(crate) async fn shutdown(&self) {
        self.cancel_all_prefetch();
        let _ = tokio::time::timeout(QUIT_GRACE, async {
            let ipc = self.ipc.read().await;
            ipc.command(vec![json!("quit")]).await
        })
        .await;
        let mut child = self.child.lock().await;
        tokio::select! {
            _ = child.wait() => {}
            _ = tokio::time::sleep(QUIT_GRACE) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        drop(child);
        #[cfg(unix)]
        let _ = tokio::fs::remove_file(&self.socket_path).await;
    }

    /// 指定動画を再生中なら `(再生位置秒, 一時停止フラグ)` を同一ロック下で返す。
    pub(crate) fn position_and_paused_if_video(&self, video_id: &str) -> Option<(f64, bool)> {
        self.state
            .read(|st| (st.video_id == video_id).then_some((st.position, st.pause)))
    }

    /// テスト用: 再生状態（動画 ID・位置・一時停止）を更新し、`state_dirty` を通知する。
    #[cfg(test)]
    pub(crate) fn set_test_playback_state(&self, video_id: &str, position: f64, pause: bool) {
        self.mutate_state(|st| {
            let changed = st.video_id != video_id
                || st.position.to_bits() != position.to_bits()
                || st.pause != pause;
            st.video_id = video_id.to_string();
            st.position = position;
            st.pause = pause;
            ((), changed)
        });
    }

    /// テスト用: チャットリプレイ同期テスト向けの軽量 `MpvPlayer` を構築する。
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn new_for_replay_test(
        instance_id: u32,
        video_id: &str,
        position: f64,
        pause: bool,
    ) -> Arc<Self> {
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        #[cfg(windows)]
        let ipc = {
            use std::sync::atomic::AtomicU32 as TestSeq;
            use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
            static SEQ: TestSeq = TestSeq::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let pipe = PathBuf::from(format!(
                r"\\.\pipe\yt-browser-replay-test-{}-{instance_id}-{seq}",
                std::process::id()
            ));
            let server = ServerOptions::new().create(&pipe).expect("test pipe");
            let client = ClientOptions::new().open(&pipe).expect("test pipe client");
            tokio::spawn(async move {
                let _ = server.connect().await;
                let (mut r, _w) = tokio::io::split(server);
                let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
            });
            IpcClient::from_stream(client, ev_tx)
        };
        #[cfg(unix)]
        let ipc = {
            let dir = tempfile::tempdir().expect("tempdir");
            let sock = dir.path().join(format!("replay-test-{instance_id}.sock"));
            let listener = tokio::net::UnixListener::bind(&sock).expect("unix listener");
            let stream = tokio::net::UnixStream::connect(&sock)
                .await
                .expect("unix client");
            tokio::spawn(async move {
                let _keep_dir = dir;
                if let Ok((s, _)) = listener.accept().await {
                    let (mut r, _w) = s.into_split();
                    let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
                }
            });
            IpcClient::from_stream(stream, ev_tx)
        };

        let mut dummy = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            tokio::process::Command::new("true")
        };
        let child = dummy
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dummy child spawn");
        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(0u64);
        let default_fmt = DEFAULT_YTDL_FORMAT.to_string();
        let prefetch = PrefetchController::new(
            PlayerBackend::Mpv,
            None,
            default_fmt.clone(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            None,
            Arc::new(ManifestCache::default()),
        );
        let opts = SpawnOptions {
            backend: PlayerBackend::Mpv,
            worker_program: PathBuf::from("dummy"),
            video_id: video_id.to_string(),
            start_sec: position,
            ytdl_format: default_fmt.clone(),
            ytdlp_path: Some("yt-dlp".to_string()),
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 30_000,
            hwdec: "auto-safe".to_string(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        Arc::new(Self {
            instance_id,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn: super::event_pump_boxed,
            child: tokio::sync::Mutex::new(child),
            socket_path: PathBuf::from("dummy-replay-test-sock"),
            spawn_opts: Mutex::new(opts),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(None),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            runtime_errors: Mutex::new(RuntimeErrorLogBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            last_smtc_meta: Mutex::new(SmtcMetaUpdate::default()),
            last_overlay_meta: Mutex::new(OverlayMetaUpdate::default()),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: GuardedPlayerState::new(PlayerState {
                instance_id,
                video_id: video_id.to_string(),
                pause,
                position,
                duration: 600.0,
                fps: 30.0,
                state: if pause {
                    PlayStatus::Paused
                } else {
                    PlayStatus::Playing
                },
                volume: 100.0,
                mute: false,
                speed: 1.0,
                media_title: String::new(),
                format: default_fmt.clone(),
                audio_device: "auto".to_string(),
                sub_tracks: Arc::from([]),
                sid: "no".to_string(),
                is_live: false,
                backend: PlayerBackend::Mpv,
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events: Arc::new(crate::ports::NoopEventSink),
            sponsor: Mutex::new(SponsorState::default()),
            fs_track: Mutex::new(FullscreenTrackState::default()),
            video_aspect: Mutex::new(None),
            tile_op: tokio::sync::Mutex::new(()),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend: PlayerBackend::Mpv,
            explicit_format: Mutex::new(None),
            applied_ytdl_format: Mutex::new(default_fmt),
            applied_po_token: Mutex::new(None),
            applied_js_runtime_raw: Mutex::new(None),
            applied_ytdlp_program: Mutex::new("yt-dlp".to_string()),
            applied_js_runtime_deno: Mutex::new(None),
            current_file_loaded: AtomicBool::new(false),
            pending_loadfile_key: Mutex::new(None),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: false,
        })
    }

    /// テスト用: 設定変更による `refresh_prefetch_all` 再評価を検証するための
    /// `YtbPlayer` バックエンド・`file_loaded=true` の軽量 `MpvPlayer` を構築する。
    #[cfg(test)]
    pub(crate) async fn new_for_prefetch_refresh_test(
        instance_id: u32,
        prefetch_ctx: PrefetchContext,
        prefetch_resolver: PrefetchResolverHook,
    ) -> Arc<Self> {
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        #[cfg(windows)]
        let ipc = {
            use std::sync::atomic::AtomicU32 as TestSeq;
            use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
            static SEQ: TestSeq = TestSeq::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let pipe = PathBuf::from(format!(
                r"\\.\pipe\yt-browser-prefetch-refresh-test-{}-{instance_id}-{seq}",
                std::process::id()
            ));
            let server = ServerOptions::new().create(&pipe).expect("test pipe");
            let client = ClientOptions::new().open(&pipe).expect("test pipe client");
            tokio::spawn(async move {
                let _ = server.connect().await;
                let (mut r, _w) = tokio::io::split(server);
                let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
            });
            IpcClient::from_stream(client, ev_tx)
        };
        #[cfg(unix)]
        let ipc = {
            let dir = tempfile::tempdir().expect("tempdir");
            let sock = dir
                .path()
                .join(format!("prefetch-refresh-test-{instance_id}.sock"));
            let listener = tokio::net::UnixListener::bind(&sock).expect("unix listener");
            let stream = tokio::net::UnixStream::connect(&sock)
                .await
                .expect("unix client");
            tokio::spawn(async move {
                let _keep_dir = dir;
                if let Ok((s, _)) = listener.accept().await {
                    let (mut r, _w) = s.into_split();
                    let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
                }
            });
            IpcClient::from_stream(stream, ev_tx)
        };

        let mut dummy = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            tokio::process::Command::new("true")
        };
        let child = dummy
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dummy child spawn");
        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(1u64);
        let default_fmt = DEFAULT_YTDL_FORMAT.to_string();
        let prefetch = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            Some(prefetch_ctx),
            default_fmt.clone(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(prefetch_resolver),
            Arc::new(ManifestCache::default()),
        );
        let opts = SpawnOptions {
            backend: PlayerBackend::YtbPlayer,
            worker_program: PathBuf::from("dummy"),
            video_id: "VID_CUR".to_string(),
            start_sec: 0.0,
            ytdl_format: default_fmt.clone(),
            ytdlp_path: Some("yt-dlp".to_string()),
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 30_000,
            hwdec: "auto-safe".to_string(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        Arc::new(Self {
            instance_id,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn: super::event_pump_boxed,
            child: tokio::sync::Mutex::new(child),
            socket_path: PathBuf::from("dummy-prefetch-refresh-sock"),
            spawn_opts: Mutex::new(opts),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(None),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            runtime_errors: Mutex::new(RuntimeErrorLogBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            last_smtc_meta: Mutex::new(SmtcMetaUpdate::default()),
            last_overlay_meta: Mutex::new(OverlayMetaUpdate::default()),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: GuardedPlayerState::new(PlayerState {
                instance_id,
                video_id: "VID_CUR".to_string(),
                pause: false,
                position: 5.0,
                duration: 120.0,
                fps: 30.0,
                state: PlayStatus::Playing,
                volume: 100.0,
                mute: false,
                speed: 1.0,
                media_title: String::new(),
                format: default_fmt.clone(),
                audio_device: "auto".to_string(),
                sub_tracks: Arc::from([]),
                sid: "no".to_string(),
                is_live: false,
                backend: PlayerBackend::YtbPlayer,
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events: Arc::new(crate::ports::NoopEventSink),
            sponsor: Mutex::new(SponsorState::default()),
            fs_track: Mutex::new(FullscreenTrackState::default()),
            video_aspect: Mutex::new(None),
            tile_op: tokio::sync::Mutex::new(()),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend: PlayerBackend::YtbPlayer,
            explicit_format: Mutex::new(None),
            applied_ytdl_format: Mutex::new(default_fmt),
            applied_po_token: Mutex::new(None),
            applied_js_runtime_raw: Mutex::new(None),
            applied_ytdlp_program: Mutex::new("yt-dlp".to_string()),
            applied_js_runtime_deno: Mutex::new(None),
            current_file_loaded: AtomicBool::new(true),
            pending_loadfile_key: Mutex::new(None),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: false,
        })
    }

    /// 結合テスト用: 既存の `IpcClient` + `event_pump` に接続された `MpvPlayer` を構築する。
    #[cfg(test)]
    pub(super) async fn new_for_ipc_test(
        backend: PlayerBackend,
        ipc: IpcClient,
        ev_rx: mpsc::Receiver<IpcEvent>,
        prefetch_ctx: Option<PrefetchContext>,
        prefetch_resolver: Option<PrefetchResolverHook>,
    ) -> Arc<Self> {
        Self::new_for_ipc_test_with_cache(
            backend,
            ipc,
            ev_rx,
            prefetch_ctx,
            prefetch_resolver,
            Arc::new(ManifestCache::default()),
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn new_for_ipc_test_with_cache(
        backend: PlayerBackend,
        ipc: IpcClient,
        ev_rx: mpsc::Receiver<IpcEvent>,
        prefetch_ctx: Option<PrefetchContext>,
        prefetch_resolver: Option<PrefetchResolverHook>,
        manifest_cache: Arc<ManifestCache>,
    ) -> Arc<Self> {
        let mut dummy = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            tokio::process::Command::new("true")
        };
        let child = dummy
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dummy child spawn");
        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(0u64);
        let default_fmt = DEFAULT_YTDL_FORMAT.to_string();
        let prefetch = PrefetchController::new(
            backend,
            prefetch_ctx,
            default_fmt.clone(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            prefetch_resolver,
            manifest_cache,
        );
        let opts = SpawnOptions {
            backend,
            worker_program: PathBuf::from("dummy"),
            video_id: "VID_A".to_string(),
            start_sec: 0.0,
            ytdl_format: default_fmt.clone(),
            ytdlp_path: Some("yt-dlp".to_string()),
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 30_000,
            hwdec: "auto-safe".to_string(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        let player = Arc::new(Self {
            instance_id: 1,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn: super::event_pump_boxed,
            child: tokio::sync::Mutex::new(child),
            socket_path: PathBuf::from("dummy-test-sock"),
            spawn_opts: Mutex::new(opts),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(None),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            runtime_errors: Mutex::new(RuntimeErrorLogBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            last_smtc_meta: Mutex::new(SmtcMetaUpdate::default()),
            last_overlay_meta: Mutex::new(OverlayMetaUpdate::default()),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: GuardedPlayerState::new(PlayerState {
                instance_id: 1,
                video_id: "VID_A".to_string(),
                pause: false,
                position: 0.0,
                duration: 0.0,
                fps: 0.0,
                state: PlayStatus::Idle,
                volume: 100.0,
                mute: false,
                speed: 1.0,
                media_title: String::new(),
                format: default_fmt.clone(),
                audio_device: "auto".to_string(),
                sub_tracks: Arc::from([]),
                sid: "no".to_string(),
                is_live: false,
                backend,
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events: Arc::new(crate::ports::NoopEventSink),
            sponsor: Mutex::new(SponsorState::default()),
            fs_track: Mutex::new(FullscreenTrackState::default()),
            video_aspect: Mutex::new(None),
            tile_op: tokio::sync::Mutex::new(()),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend,
            explicit_format: Mutex::new(None),
            applied_ytdl_format: Mutex::new(default_fmt),
            applied_po_token: Mutex::new(None),
            applied_js_runtime_raw: Mutex::new(None),
            applied_ytdlp_program: Mutex::new("yt-dlp".to_string()),
            applied_js_runtime_deno: Mutex::new(None),
            current_file_loaded: AtomicBool::new(false),
            pending_loadfile_key: Mutex::new(None),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: false,
        });
        let pump = tokio::spawn((player.event_pump_fn)(player.clone(), ev_rx));
        *player.pump.lock().await = Some(pump);
        player
    }
}
