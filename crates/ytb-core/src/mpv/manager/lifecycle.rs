//! プレイヤーの起動・登録・動画切替・終了回収（`play` / `switch` / `close` / `close_all`）。

use super::super::player::{sync_wheel_lua, EndedSignal, MpvPlayer, SpawnOptions};
use super::super::prefetch::PrefetchContext;
use super::super::{
    demuxer_max_back_bytes_arg, demuxer_max_bytes_arg, hwdec_mode, initial_speed, initial_volume,
    is_valid_hdr_compute_peak, is_valid_tone_mapping, network_timeout_ms, parse_default_on_bool,
    player_backend, resolve_worker_program, MpvError, PlayerBackend, DEFAULT_YTDL_FORMAT,
    SETTING_HDR_COMPUTE_PEAK, SETTING_HDR_TONE_MAPPING, SETTING_MPV_DEMUXER_MAX_BACK_BYTES,
    SETTING_MPV_DEMUXER_MAX_BYTES, SETTING_MPV_EXTRA_ARGS, SETTING_MPV_HWDEC,
    SETTING_MPV_NETWORK_TIMEOUT_MS, SETTING_PLAYER_BACKEND, SETTING_PLAYER_INITIAL_SPEED,
    SETTING_PLAYER_INITIAL_VOLUME, SETTING_PLAYER_SMTC, SETTING_WHEEL_VOLUME_DELTA,
};
use super::emitter::{has_other_player_for_video, persist_now};
use super::{HistoryChannelHint, PlayerEntry, PlayerManager};
use crate::ports::{emit_event, AppEvent};
use crate::util::lock;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot};

/// 起動時の `(explicit_format, effective_launch_format)` を解決する。
/// `ytdl_format: None` のときも `quality.format` の DB 値を起動引数へ反映し、
/// `ytb-player` 起動時条件と `resolve_effective_params(None)` のキー食い違いを防ぐ。
pub(super) fn resolve_initial_ytdl_format(
    ytdl_format: Option<&str>,
    db_global_fmt: Option<String>,
) -> (Option<String>, String) {
    let db_default_fmt = crate::yt::resolve_launch_format(None, db_global_fmt);
    let effective_default_fmt = db_default_fmt.as_deref().unwrap_or(DEFAULT_YTDL_FORMAT);
    let normalized = ytdl_format.map(str::trim).filter(|s| !s.is_empty());
    let explicit_format = normalized
        .filter(|s| effective_default_fmt != *s)
        .map(str::to_string);
    let effective_launch_format = normalized.unwrap_or(effective_default_fmt).to_string();
    (explicit_format, effective_launch_format)
}

impl PlayerManager {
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
        self.hover_prefetch.cancel_for_play(video_id);
        #[cfg(test)]
        if let Some(ref recorder) = self.play_call_recorder {
            return recorder(super::RecordedPlayCall {
                video_id: video_id.to_string(),
                start_sec,
                ytdl_format,
                channel_id: channel_hint.and_then(|h| h.channel_id.map(str::to_string)),
                channel_title: channel_hint.and_then(|h| h.channel_title.map(str::to_string)),
                fallback_title: channel_hint.and_then(|h| h.fallback_title.map(str::to_string)),
            });
        }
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
        let (explicit_format, effective_launch_format) =
            resolve_initial_ytdl_format(ytdl_format.as_deref(), db_global_fmt);
        let opts = SpawnOptions {
            backend,
            worker_program,
            video_id: video_id.to_string(),
            start_sec,
            ytdl_format: effective_launch_format,
            ytdlp_path,
            // PO Token（FR-86、仕様決定 DK）。ここでは生値を保持し、
            // 起動引数構築・適用状態記録・先読み時にサービス能力で抑止する
            // （Twitch 起動→YouTube 連続再生→respawn で失われないようにする）。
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
    pub(super) fn register_player_and_start(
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
        self.hover_prefetch.cancel_for_play(video_id);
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
        self.hover_prefetch.cancel_all();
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
}
