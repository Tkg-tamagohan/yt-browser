//! 動画ロード・キュー継続遷移・先読みマニフェスト消費・ytdl 同期と再試行。
//! 同梱 `ytb-player` 固有の拡張 IPC（`load-manifest`・先読み・バッチ投入）と
//! 外部 `mpv` 共通の `loadfile` IPC を `PlayerBackend` の明示 `match` で分離する。
use super::state::{
    can_execute_load_retry, clone_ipc_error, prepare_terminal_for_continue, LoadTerminalPrep,
};
use super::{LoadMeasureKind, MpvPlayer, LOAD_RETRY_DELAY};
use crate::model::PlayStatus;
use crate::mpv::ipc::IpcBatchCommand;
use crate::mpv::prefetch::{
    build_load_manifest_command_raw, parse_manifest_resolved_event, PrefetchKey,
};
use crate::mpv::spawn::{enable_ytdl_verbose_once, loadfile_replace};
use crate::mpv::{IpcError, MpvError, PlayerBackend};
use crate::util::lock;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

/// `ytb-player` 向け 1 バッチロードのコマンド列と各エントリの位置索引。
pub(super) struct YtbPlayerLoadBatch {
    commands: Vec<IpcBatchCommand>,
    sync_len: usize,
    load_idx: usize,
    pause_idx: usize,
    fs_idx: Option<usize>,
    ab_a_idx: usize,
    ab_b_idx: usize,
}

/// 動画切替時の `ytb-player` 向け 1 バッチ（差分 ytdl 同期 → ロード → pause 解除 →
/// フルスクリーン再保証 → A-B リピート解除）を組み立てる。
pub(super) fn build_ytb_player_load_batch(
    sync_cmds: Vec<Vec<serde_json::Value>>,
    load_cmd: IpcBatchCommand,
    reassert_fs: bool,
) -> YtbPlayerLoadBatch {
    let sync_len = sync_cmds.len();
    let mut commands: Vec<IpcBatchCommand> =
        sync_cmds.into_iter().map(IpcBatchCommand::Json).collect();
    let load_idx = commands.len();
    commands.push(load_cmd);
    let pause_idx = commands.len();
    commands.push(IpcBatchCommand::Json(vec![
        json!("set_property"),
        json!("pause"),
        json!(false),
    ]));
    let fs_idx = if reassert_fs {
        let idx = commands.len();
        commands.push(IpcBatchCommand::Json(vec![
            json!("set_property"),
            json!("fullscreen"),
            json!(true),
        ]));
        Some(idx)
    } else {
        None
    };
    let ab_a_idx = commands.len();
    commands.push(IpcBatchCommand::Json(vec![
        json!("set_property"),
        json!("ab-loop-a"),
        json!("no"),
    ]));
    let ab_b_idx = commands.len();
    commands.push(IpcBatchCommand::Json(vec![
        json!("set_property"),
        json!("ab-loop-b"),
        json!("no"),
    ]));
    YtbPlayerLoadBatch {
        commands,
        sync_len,
        load_idx,
        pause_idx,
        fs_idx,
        ab_a_idx,
        ab_b_idx,
    }
}

impl MpvPlayer {
    /// 連続再生の次項目読み込み前に `TerminalTracker` を次ファイル向けに整える用途を
    /// `video_switch_op` 内で直列化するための準備指定（FR-95）。
    pub(crate) async fn continue_video(
        &self,
        video_id: &str,
        start_sec: f64,
        reason: &str,
        kept_open: bool,
    ) -> Result<(), MpvError> {
        self.load_video_inner(
            video_id,
            start_sec,
            LoadTerminalPrep::Continue { reason, kept_open },
        )
        .await
    }

    /// 既存インスタンスの動画差し替え（`PlayerManager::switch` 経路）。
    /// `video_switch_op` 内で `TerminalTracker::prepare_replace` と `arm_load` を直列化し、
    /// `handle_load_error` 待機中や自動再送待機中（旧ファイルは既にアンロード済み）に
    /// 動画切替しても不要な `pending_replaces` や旧 `ended_reason` で新動画の失敗を
    /// 飲み込まないようにする（FR-95、仕様決定 EA）。
    pub(crate) async fn switch_video(
        &self,
        video_id: &str,
        start_sec: f64,
    ) -> Result<(), MpvError> {
        self.load_video_inner(video_id, start_sec, LoadTerminalPrep::Replace)
            .await
    }

    /// 4 イベントエッジ（`file-loaded` / `set_queue` / `pause` / 設定・画質変更）から
    /// 先読みスロットの温存・破棄・起動を再評価する。
    /// `mpv` バックエンド時および非再生中（未ロード・一時停止・EOF・次項目なし）は起動しない。
    pub(crate) fn reevaluate_prefetch(&self) {
        match self.backend {
            PlayerBackend::Mpv => return,
            PlayerBackend::YtbPlayer => {}
        }
        let head_video_id = lock(&self.armed)
            .peek_next()
            .map(|item| item.video_id.clone());
        let paused = self.state.read(|st| st.pause);
        let explicit_format = lock(&self.explicit_format).clone();
        let eligible = self.current_file_loaded.load(Ordering::Acquire)
            && !paused
            && !self.eof_reached.load(Ordering::Acquire)
            && head_video_id.is_some();
        self.prefetch.sync_queue_head(
            eligible,
            head_video_id.as_deref(),
            explicit_format.as_deref(),
        );
    }

    /// `file-loaded` 到達エッジで再生中フラグを立てて次項目の先読みを起動する。
    pub(super) fn on_file_loaded_for_prefetch(&self) {
        self.current_file_loaded.store(true, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        self.reevaluate_prefetch();
    }

    /// 終端 `end-file` 到達エッジ。継続再生の `continue_video` が直後に先読みを消費できるよう
    /// スロット自体は維持し、新規先読み起動だけを抑止する。
    pub(super) fn on_end_file_for_prefetch(&self) {
        self.current_file_loaded.store(false, Ordering::Release);
    }

    /// `ytb-player` の通常 `loadfile` から届いた `manifest-resolved` IPC イベントを照合し、
    /// 現行 `load_gen`・`source_url`・`ytdl_format` が完全一致した VOD マニフェストのみを
    /// 共有 `ManifestCache` へ還流登録する。
    pub(super) fn record_resolved_manifest_event(&self, data: &serde_json::Value) -> bool {
        if self.backend != PlayerBackend::YtbPlayer {
            return false;
        }
        let has_pending = lock(&self.pending_loadfile_key).is_some();
        if !has_pending {
            return false;
        }
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Ok((source_url, format_expr, prefetched)) =
            parse_manifest_resolved_event(data, now_unix, Instant::now())
        else {
            return false;
        };
        let current_gen = self.load_gen.load(Ordering::SeqCst);
        let matched_key = {
            let mut pending = lock(&self.pending_loadfile_key);
            let matches = matches!(
                pending.as_ref(),
                Some((armed_gen, armed_url, armed_key))
                    if *armed_gen == current_gen
                        && *armed_url == source_url
                        && armed_key.ytdl_format == format_expr
            );
            if matches {
                pending.take().map(|(_, _, key)| key)
            } else {
                None
            }
        };
        let Some(key) = matched_key else {
            return false;
        };
        self.prefetch
            .insert_cached_manifest(key, Arc::new(prefetched))
    }

    /// 切断・再起動・終了時に進行中の先読みタスクとキャッシュを即時破棄する。
    pub(super) fn cancel_all_prefetch(&self) {
        self.current_file_loaded.store(false, Ordering::Release);
        self.clear_pending_loadfile_key();
        self.prefetch.cancel_all();
    }

    /// 予約済みの自動再送（または `load-manifest` 失敗時のゼロ待機 `loadfile` フォールバック）。
    /// 遅延の間にインスタンス終了・ポンプ停止・別のロードへの置き換え・IPC 切断が起きた世代は実行しない。
    pub(super) async fn retry_failed_load(
        self: &Arc<Self>,
        retry_gen: u64,
        expected_load_gen: u64,
        immediate_manifest_fallback: bool,
    ) {
        if !immediate_manifest_fallback {
            tokio::time::sleep(LOAD_RETRY_DELAY).await;
        }
        let _switch = self.video_switch_op.lock().await;
        if !can_execute_load_retry(
            self.load_gen.load(Ordering::SeqCst),
            expected_load_gen,
            lock(&self.ytdl_errors).is_disconnected(),
        ) {
            return;
        }
        let spec = lock(&self.load_retry).spec_for(retry_gen);
        let Some((url, options)) = spec else { return };
        if immediate_manifest_fallback {
            tracing::info!(
                instance_id = self.instance_id(),
                "load-manifest 失敗のため待機なしで loadfile 経路へ 1 回フォールバックする"
            );
        } else {
            tracing::info!(
                instance_id = self.instance_id(),
                "ロード失敗のため loadfile を再送する"
            );
        }
        self.terminal.mark_loading_started();
        self.begin_loading();
        let ipc = self.ipc.read().await;
        if immediate_manifest_fallback {
            let explicit = lock(&self.explicit_format).clone();
            let params = self.prefetch.resolve_effective_params(explicit.as_deref());
            let video_id = self.video_id();
            let effective_po =
                crate::mpv::effective_po_token_for_video(&video_id, params.po_token.as_deref());
            let (sync_cmds, sync_js_deno) = self
                .build_worker_ytdl_sync_commands_with_deno_snapshot(
                    &params.ytdl_format,
                    effective_po.as_deref(),
                );
            if !sync_cmds.is_empty() {
                if let Ok(sync_res) = ipc.command_batch(sync_cmds).await {
                    if sync_res.iter().all(Result::is_ok) {
                        self.record_worker_ytdl_applied_with_deno(
                            &params.ytdl_format,
                            effective_po.as_deref(),
                            sync_js_deno,
                        );
                    }
                }
            }
            if self.backend == PlayerBackend::YtbPlayer {
                // `sync_cmds` 失敗時も起動時 `ytdlp_path` を含むワーカー実適用条件と一致させる。
                let fallback_key = self.applied_prefetch_key(video_id);
                *lock(&self.pending_loadfile_key) =
                    Some((expected_load_gen, url.clone(), fallback_key));
            }
        } else {
            enable_ytdl_verbose_once(&self.ytdl_verbose_enabled, &ipc).await;
        }
        if let Err(e) = loadfile_replace(&ipc, &url, options).await {
            self.clear_pending_loadfile_key();
            self.terminal.cancel_prepared_replace(false);
            self.end_loading();
            tracing::warn!(
                instance_id = self.instance_id(),
                error = %e,
                "loadfile の再送に失敗"
            );
            if matches!(e, IpcError::Mpv(_))
                && !ipc.is_disconnected()
                && !lock(&self.ytdl_errors).is_disconnected()
            {
                self.end_with("error");
            } else {
                self.end_terminal_only("error");
            }
        }
    }

    /// 現在の設定・管理下・PATH（未接続時は起動時オプション）から実効の deno パスを返す。
    pub(super) fn effective_js_runtime_deno(&self) -> Option<std::path::PathBuf> {
        self.prefetch
            .resolve_js_runtime_deno_sync()
            .unwrap_or_else(|| lock(&self.spawn_opts).js_runtime_deno.clone())
    }

    #[cfg(test)]
    pub(super) fn build_worker_ytdl_sync_commands(
        &self,
        effective_format: &str,
        effective_po_token: Option<&str>,
    ) -> Vec<Vec<serde_json::Value>> {
        self.build_worker_ytdl_sync_commands_with_deno_snapshot(
            effective_format,
            effective_po_token,
        )
        .0
    }

    pub(super) fn build_worker_ytdl_sync_commands_with_deno_snapshot(
        &self,
        effective_format: &str,
        effective_po_token: Option<&str>,
    ) -> (Vec<Vec<serde_json::Value>>, Option<std::path::PathBuf>) {
        let mut cmds = Vec::new();
        if *lock(&self.applied_ytdl_format) != effective_format {
            cmds.push(vec![
                json!("set_property"),
                json!("ytdl-format"),
                json!(effective_format),
            ]);
        }
        let normalized_po = effective_po_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let effective_js_deno = self.effective_js_runtime_deno();
        let effective_js_raw = crate::yt::js_runtime_raw_option(effective_js_deno.as_deref());
        let po_changed = *lock(&self.applied_po_token) != normalized_po;
        let js_changed = *lock(&self.applied_js_runtime_raw) != effective_js_raw;
        if po_changed || js_changed {
            if let Some(combined) = crate::mpv::player_args::combine_ytdl_raw_options(
                normalized_po.as_deref(),
                effective_js_deno.as_deref(),
            ) {
                cmds.push(vec![
                    json!("change-list"),
                    json!("ytdl-raw-options"),
                    json!("set"),
                    json!(combined),
                ]);
            } else {
                cmds.push(vec![
                    json!("change-list"),
                    json!("ytdl-raw-options"),
                    json!("clr"),
                    json!(""),
                ]);
            }
        }
        (cmds, effective_js_deno)
    }

    pub(super) fn record_worker_ytdl_applied(
        &self,
        effective_format: &str,
        effective_po_token: Option<&str>,
    ) {
        let effective_js_deno = self.effective_js_runtime_deno();
        self.record_worker_ytdl_applied_with_deno(
            effective_format,
            effective_po_token,
            effective_js_deno,
        );
    }

    pub(super) fn record_worker_ytdl_applied_with_deno(
        &self,
        effective_format: &str,
        effective_po_token: Option<&str>,
        effective_js_deno: Option<std::path::PathBuf>,
    ) {
        *lock(&self.applied_ytdl_format) = effective_format.to_string();
        let normalized_po = effective_po_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let effective_js_raw = crate::yt::js_runtime_raw_option(effective_js_deno.as_deref());
        let po_changed = {
            let mut applied_po = lock(&self.applied_po_token);
            let changed = *applied_po != normalized_po;
            if changed {
                *applied_po = normalized_po;
            }
            changed
        };
        let js_changed = {
            let mut applied_js = lock(&self.applied_js_runtime_raw);
            let changed = *applied_js != effective_js_raw;
            if changed {
                *applied_js = effective_js_raw;
            }
            changed
        };
        *lock(&self.applied_js_runtime_deno) = effective_js_deno;
        if po_changed || js_changed {
            // `change-list ytdl-raw-options set/clr` で `verbose=` も上書き消去されるため
            // 次回の FR-95 リトライ診断で再付与できるようフラグを戻す。
            self.ytdl_verbose_enabled.store(false, Ordering::Release);
        }
        self.mutate_state(|st| {
            if st.format != effective_format {
                st.format = effective_format.to_string();
                ((), true)
            } else {
                ((), false)
            }
        });
    }

    /// 同梱 `ytb-player` 向けの先読みマニフェスト消費と `load-manifest` 拡張 IPC コマンド生成。
    /// 外部 `mpv` は `load-manifest` 非対応のため常に `None` を返す。
    #[allow(clippy::too_many_arguments)]
    async fn try_build_prefetched_manifest_command(
        &self,
        video_id: &str,
        url: &str,
        start_sec: f64,
        ytdl_format: &str,
        po_token: Option<&str>,
        ytdlp_program: &str,
        js_runtime_deno: Option<&std::path::Path>,
    ) -> Option<String> {
        match self.backend {
            PlayerBackend::YtbPlayer => {
                let target_key = PrefetchKey {
                    video_id: video_id.to_string(),
                    ytdl_format: ytdl_format.to_string(),
                    po_token: po_token.map(str::to_string),
                    ytdlp_program: ytdlp_program.to_string(),
                    js_runtime_deno: js_runtime_deno.map(std::path::Path::to_path_buf),
                };
                self.prefetch
                    .take_or_await_for_load(&target_key)
                    .await
                    .and_then(|entry| {
                        build_load_manifest_command_raw(&entry.manifest, start_sec, Some(url))
                    })
            }
            PlayerBackend::Mpv => None,
        }
    }

    /// 同梱 `ytb-player` 向け 1 バッチロード（`load-manifest` 拡張 IPC または `loadfile`）を実行する。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_ytb_player_batch_load(
        &self,
        batch: YtbPlayerLoadBatch,
        is_manifest_load: bool,
        armed_replace: bool,
        video_id: &str,
        effective_format: &str,
        effective_po_token: Option<&str>,
        effective_js_deno: Option<std::path::PathBuf>,
    ) -> Result<(), MpvError> {
        let results = match self
            .ipc
            .read()
            .await
            .command_batch_mixed(batch.commands)
            .await
        {
            Ok(results) => results,
            Err(e) => {
                self.clear_load_requested_at();
                self.clear_pending_loadfile_key();
                self.terminal.cancel_prepared_replace(armed_replace);
                self.end_loading();
                return Err(MpvError::Ipc(e));
            }
        };
        if batch.sync_len > 0 && results.len() >= batch.sync_len {
            if results[..batch.sync_len].iter().all(Result::is_ok) {
                self.record_worker_ytdl_applied_with_deno(
                    effective_format,
                    effective_po_token,
                    effective_js_deno,
                );
            } else if !is_manifest_load {
                // 同期コマンド失敗時はワーカー側の実条件と pending キーが食い違うため還流を中止する。
                self.clear_pending_loadfile_key();
            }
        }
        if let Some(Err(e)) = results.get(batch.load_idx) {
            if is_manifest_load && matches!(e, IpcError::Mpv(_)) {
                // `ytb-player` の `handle_load_manifest` がマニフェスト検証で `invalid parameter` を
                // 返した経路では、ワーカー側が既に `end-file("stop")` と `fail_load`（`end-file("error")`）
                // を送出済み。`armed_replace` と `loading` を維持したままイベントポンプ側の
                // ゼロ待機 `ManifestFallbackToLoadfile` へ委ね、誤終端や切替失敗を防ぐ。
                tracing::warn!(
                    instance_id = self.instance_id,
                    video_id = %video_id,
                    error = %e,
                    "load-manifest がワーカーに拒否されたため loadfile フォールバックへ委譲する"
                );
                self.clear_load_requested_at();
                self.prefetch.evict_cached_video(video_id);
                self.prefetch.cancel_all();
                return Ok(());
            } else {
                self.clear_load_requested_at();
                self.clear_pending_loadfile_key();
                self.terminal.cancel_prepared_replace(armed_replace);
                self.end_loading();
                return Err(MpvError::Ipc(clone_ipc_error(e)));
            }
        }
        if let Some(Err(e)) = results.get(batch.pause_idx) {
            tracing::warn!(
                instance_id = self.instance_id,
                error = %e,
                "動画切替後の pause 解除に失敗"
            );
        }
        if let Some(idx) = batch.fs_idx {
            if let Some(Err(e)) = results.get(idx) {
                tracing::warn!(
                    instance_id = self.instance_id,
                    error = %e,
                    "動画切替後のフルスクリーン再保証に失敗"
                );
            }
        }
        for (prop, idx) in [("ab-loop-a", batch.ab_a_idx), ("ab-loop-b", batch.ab_b_idx)] {
            if let Some(Err(e)) = results.get(idx) {
                tracing::warn!(
                    instance_id = self.instance_id,
                    property = prop,
                    error = %e,
                    "動画切替後の A-B リピート解除に失敗"
                );
            }
        }
        Ok(())
    }

    /// 外部 `mpv` 向けの共通 IPC ロード経路（差分 ytdl 同期 → `loadfile_replace` →
    /// pause 解除 → フルスクリーン再保証 → A-B リピート解除）。
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_external_mpv_loadfile(
        &self,
        sync_cmds: Vec<Vec<serde_json::Value>>,
        url: &str,
        options: serde_json::Value,
        reassert_fs: bool,
        armed_replace: bool,
        effective_format: &str,
        effective_po_token: Option<&str>,
    ) -> Result<(), MpvError> {
        if !sync_cmds.is_empty() {
            if let Ok(sync_res) = self.ipc.read().await.command_batch(sync_cmds).await {
                if sync_res.iter().all(Result::is_ok) {
                    self.record_worker_ytdl_applied(effective_format, effective_po_token);
                }
            }
        }
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, url, options).await {
            self.clear_load_requested_at();
            self.terminal.cancel_prepared_replace(armed_replace);
            self.end_loading();
            return Err(MpvError::Ipc(e));
        }
        // --keep-open=yes 下では EOF 後の mpv が pause=true で残るため、
        // loadfile だけでは次項目が一時停止のまま黒画面で止まる（実機検証で確認）。
        // 読み替えのたびに pause 解除・必要時フルスクリーン再保証・A-B リピート/字幕解除を
        // 1 回の command_batch でまとめて送信する（FR-37、Issue #428）。
        let mut post_props = Vec::with_capacity(if reassert_fs { 5 } else { 4 });
        let mut post_cmds = Vec::with_capacity(if reassert_fs { 5 } else { 4 });
        post_props.push("pause");
        post_cmds.push(vec![json!("set_property"), json!("pause"), json!(false)]);
        let fs_idx = if reassert_fs {
            post_props.push("fullscreen");
            post_cmds.push(vec![
                json!("set_property"),
                json!("fullscreen"),
                json!(true),
            ]);
            Some(1usize)
        } else {
            None
        };
        for prop in ["ab-loop-a", "ab-loop-b", "sid"] {
            post_props.push(prop);
            post_cmds.push(vec![json!("set_property"), json!(prop), json!("no")]);
        }
        let results = match self.ipc.read().await.command_batch(post_cmds).await {
            Ok(results) => results,
            Err(e) => {
                tracing::warn!(
                    instance_id = self.instance_id,
                    error = %e,
                    "動画切替後の後処理コマンド送信に失敗"
                );
                return Ok(());
            }
        };
        for (idx, res) in results.into_iter().enumerate() {
            if let Err(e) = res {
                if Some(idx) == fs_idx {
                    tracing::warn!(
                        instance_id = self.instance_id,
                        error = %e,
                        "動画切替後のフルスクリーン再保証に失敗"
                    );
                } else {
                    let prop = post_props.get(idx).copied().unwrap_or("unknown");
                    tracing::warn!(
                        instance_id = self.instance_id,
                        property = prop,
                        error = %e,
                        "動画切替後の後処理プロパティ設定に失敗"
                    );
                }
            }
        }
        Ok(())
    }

    async fn load_video_inner(
        &self,
        video_id: &str,
        start_sec: f64,
        prep: LoadTerminalPrep<'_>,
    ) -> Result<(), MpvError> {
        let switch_started_at = crate::util::perf::enabled().then(Instant::now);
        // 旧動画の SponsorBlock 予約シークが次動画へ誤発火しないよう即座に無効化し、
        // 実行中のスキップシークがあれば完了を待ってから読み込みを発行する。
        self.sponsor_gen.fetch_add(1, Ordering::SeqCst);
        let _switch = self.video_switch_op.lock().await;
        self.reset_sponsor_state();
        self.current_file_loaded.store(false, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);

        let explicit_format = lock(&self.explicit_format).clone();
        let params = self
            .prefetch
            .resolve_effective_params(explicit_format.as_deref());

        let url = crate::mpv::watch_url_for_playback(video_id);
        let options = json!({ "start": format!("{start_sec}") });
        let effective_po =
            crate::mpv::effective_po_token_for_video(video_id, params.po_token.as_deref());

        // `ytb-player` 時は一致する `Ready` 即時消費または `InFlight` 完了への合流を試みる。
        // 失敗・期限切れ・256 KiB 超過時は既存の `loadfile` 経路へ安全にフォールバックする。
        let manifest_cmd = self
            .try_build_prefetched_manifest_command(
                video_id,
                &url,
                start_sec,
                &params.ytdl_format,
                effective_po.as_deref(),
                &params.ytdlp_program,
                params.js_runtime_deno.as_deref(),
            )
            .await;

        let armed_replace = match prep {
            LoadTerminalPrep::Replace => self.terminal.prepare_replace(),
            LoadTerminalPrep::Continue { reason, kept_open } => {
                prepare_terminal_for_continue(&self.terminal, reason, kept_open)
            }
        };
        let (was_fullscreen, fs_exit_gen) = lock(&self.fs_track).snapshot_for_load();
        let reassert_fs =
            lock(&self.fs_track).should_reassert_fullscreen(was_fullscreen, fs_exit_gen);

        // 再生途中の HTTP 403 ワーカー内再解決でも最新の画質式・PO Token が使われるよう
        // 差分があればロード前に同期コマンドを積む（未変更時は 0 件で往復増なし）。
        let (sync_cmds, sync_js_deno) = self.build_worker_ytdl_sync_commands_with_deno_snapshot(
            &params.ytdl_format,
            effective_po.as_deref(),
        );

        match self.backend {
            PlayerBackend::YtbPlayer => {
                if let Some(load_manifest_cmd) = manifest_cmd {
                    self.arm_load_manifest(&url, options.clone());
                    if let Some(started) = switch_started_at {
                        *lock(&self.play_requested_at) =
                            Some((LoadMeasureKind::QueueSwitch("load-manifest"), started));
                    }
                    let batch = build_ytb_player_load_batch(
                        sync_cmds,
                        IpcBatchCommand::RawJsonArray(load_manifest_cmd),
                        reassert_fs,
                    );
                    self.dispatch_ytb_player_batch_load(
                        batch,
                        true,
                        armed_replace,
                        video_id,
                        &params.ytdl_format,
                        effective_po.as_deref(),
                        sync_js_deno,
                    )
                    .await?;
                } else {
                    let loadfile_key = PrefetchKey {
                        video_id: video_id.to_string(),
                        ytdl_format: params.ytdl_format.clone(),
                        po_token: effective_po.clone(),
                        // `ytdlp_path` は起動引数固定のため IPC 更新不可。常に実適用値を使う。
                        ytdlp_program: lock(&self.applied_ytdlp_program).clone(),
                        js_runtime_deno: sync_js_deno.clone(),
                    };
                    self.arm_load_with_prefetch_key(&url, options.clone(), Some(loadfile_key));
                    if let Some(started) = switch_started_at {
                        *lock(&self.play_requested_at) =
                            Some((LoadMeasureKind::QueueSwitch("loadfile"), started));
                    }
                    let loadfile_cmd = vec![
                        json!("loadfile"),
                        json!(&url),
                        json!("replace"),
                        json!(-1),
                        options,
                    ];
                    let batch = build_ytb_player_load_batch(
                        sync_cmds,
                        IpcBatchCommand::Json(loadfile_cmd),
                        reassert_fs,
                    );
                    self.dispatch_ytb_player_batch_load(
                        batch,
                        false,
                        armed_replace,
                        video_id,
                        &params.ytdl_format,
                        effective_po.as_deref(),
                        sync_js_deno,
                    )
                    .await?;
                }
            }
            PlayerBackend::Mpv => {
                self.arm_load(&url, options.clone());
                if let Some(started) = switch_started_at {
                    *lock(&self.play_requested_at) =
                        Some((LoadMeasureKind::QueueSwitch("loadfile"), started));
                }
                self.dispatch_external_mpv_loadfile(
                    sync_cmds,
                    &url,
                    options,
                    reassert_fs,
                    armed_replace,
                    &params.ytdl_format,
                    effective_po.as_deref(),
                )
                .await?;
            }
        }
        self.mutate_state(|st| {
            st.video_id = video_id.to_string();
            st.format = params.ytdl_format;
            st.media_title.clear();
            st.position = 0.0;
            st.duration = 0.0;
            st.fps = 0.0;
            st.state = PlayStatus::Idle;
            st.pause = false;
            // 字幕選択は動画ごとにオフ（"no"）へ戻す（Issue #428）。
            // 一覧は次の track-list 通知で再構成される
            st.sub_tracks = Arc::from([]);
            st.sid = "no".to_string();
            st.is_live = false;
            ((), true)
        });
        Ok(())
    }
}
