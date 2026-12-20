//! `ytb-player` 連続再生キュー向けの `load-manifest` ストリーム先読み解決器と
//! 3 状態スロット（Phase 4B-4 / Issue #352）。
//!
//! モジュール依存方向は `player -> prefetch -> crate::yt` の一方向に固定し、
//! `ytb-core` から `ytb-player` へのクレート依存は一切持たない。

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::watch;

use super::manifest_cache::MANIFEST_CACHE_MAX_TTL;
pub(crate) use super::manifest_cache::{
    is_vod_cacheable_manifest, IpcManifestPayload, IpcManifestStreamSource,
    IpcManifestSubtitleSource, ManifestCache, PrefetchKey, PrefetchedManifest,
};
use super::{
    network_timeout_ms, PlayerBackend, DEFAULT_YTDL_FORMAT, SETTING_MPV_NETWORK_TIMEOUT_MS,
};
use crate::db::Db;
use crate::yt::{po_token_setting, resolve_launch_format, YtDlpResolver, SETTING_QUALITY_FORMAT};

/// `load-manifest` の字幕トラック数上限（`ytb-player` 側の受信上限と一致）。
pub(crate) const MAX_IPC_MANIFEST_SUBTITLE_TRACKS: usize = 128;
/// `ytb-player` の IPC 1 行長上限（256 KiB）。送信側は厳密にこれ未満に抑える。
pub(crate) const MAX_IPC_LINE_BYTES: usize = 256 * 1024;
/// IPC 封筒（`{"command":...,"request_id":...}\n`）の安全余裕バイト数。
const IPC_ENVELOPE_OVERHEAD_BYTES: usize = 64;
/// URL クエリ `expire` から差し引く安全マージン（秒）。
const EXPIRE_SAFETY_MARGIN_SECS: u64 = 300;
/// `expire` 非含有時の保守的固定 TTL（15 分）。
const FALLBACK_TTL_SECS: u64 = 15 * 60;
/// CDN エッジホストの OS DNS キャッシュ事前ウォーム上限時間。
const DNS_PREWARM_TIMEOUT: Duration = Duration::from_secs(2);
/// 先読み `yt-dlp` 子プロセスの全体タイムアウト下限・上限。
const PREFETCH_PROCESS_TIMEOUT_FLOOR: Duration = Duration::from_secs(30);
const PREFETCH_PROCESS_TIMEOUT_CEIL: Duration = Duration::from_secs(90);

/// `isolated_perf` シナリオ向けの先読み進捗スナップショット。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefetchStatus {
    Idle,
    InFlight(String),
    Ready(String),
    Failed(String),
}

/// 先読み解決の失敗種別。失敗時は呼び出し側が `loadfile` 経路へ安全にフォールバックする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrefetchError {
    Spawn(String),
    Exit(i32),
    Timeout,
    Json(String),
    Malformed(String),
    SecurityRejected(String),
    Cancelled,
}

/// 先読みタスクの Drop 時即時キャンセルを保証する RAII ガード。
/// 起動されたタスク内の `tokio::process::Command` は `kill_on_drop(true)` のため、
/// ガードが破棄されると子プロセスも即座に終了する。
pub(crate) struct PrefetchAbortGuard(Option<tokio::task::AbortHandle>);

impl PrefetchAbortGuard {
    pub(crate) fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PrefetchAbortGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub(crate) type PrefetchWatchValue = Option<Result<Arc<PrefetchedManifest>, PrefetchError>>;

/// インスタンス単位・最大 1 件の 3 状態先読みスロット。
#[derive(Default)]
pub(crate) enum PrefetchSlot {
    #[default]
    Empty,
    InFlight {
        key: PrefetchKey,
        abort_guard: PrefetchAbortGuard,
        rx: watch::Receiver<PrefetchWatchValue>,
        /// `take_or_await_for_load` が合流待機中か。待機中は一時停止通知や
        /// `eligible == false` の再評価で横取りキャンセルさせない（`cancel_all` は常に優先）。
        coalescing: bool,
    },
    Ready {
        key: PrefetchKey,
        entry: Arc<PrefetchedManifest>,
    },
}

impl PrefetchSlot {
    /// 一時停止遷移時に進行中タスクだけを即時キャンセルし、`Ready` キャッシュは有効期限内なら温存する。
    /// `take_or_await_for_load` が合流待機中の `InFlight` は横取りキャンセルしない。
    pub(crate) fn cancel_in_flight_only(&mut self, now: Instant) -> bool {
        match self {
            Self::InFlight {
                coalescing: false, ..
            } => {
                *self = Self::Empty;
                true
            }
            Self::Ready { entry, .. } if !entry.is_usable_at(now) => {
                *self = Self::Empty;
                true
            }
            _ => false,
        }
    }
}

/// 実行時の最新設定を DB と `YtDlpResolver` から引くための環境コンテキスト。
#[derive(Clone)]
pub(crate) struct PrefetchContext {
    pub(crate) db: Db,
    pub(crate) ytdlp_resolver: YtDlpResolver,
}

/// 切替・先読み時点で算出された実効パラメータ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveYtdlParams {
    pub(crate) ytdl_format: String,
    pub(crate) po_token: Option<String>,
    pub(crate) network_timeout_ms: u64,
    pub(crate) ytdlp_program: String,
    pub(crate) js_runtime_deno: Option<PathBuf>,
}

/// プレイヤーインスタンス単位の `load-manifest` 先読み調停器。
/// バックグラウンド先読みタスクは `Weak<PrefetchController>` のみを保持し、
/// `Arc<MpvPlayer>` 強参照サイクルを作らない。
pub(crate) struct PrefetchController {
    backend: PlayerBackend,
    slot: Mutex<PrefetchSlot>,
    gen: AtomicU64,
    status_tx: watch::Sender<PrefetchStatus>,
    ctx: Option<PrefetchContext>,
    fallback_format: String,
    fallback_po_token: Option<String>,
    fallback_network_timeout_ms: u64,
    fallback_ytdlp_program: String,
    fallback_js_runtime_deno: Option<PathBuf>,
    resolver_override: Option<PrefetchResolverHook>,
    manifest_cache: Arc<ManifestCache>,
}

impl PrefetchController {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        backend: PlayerBackend,
        ctx: Option<PrefetchContext>,
        fallback_format: String,
        fallback_po_token: Option<String>,
        fallback_network_timeout_ms: u64,
        fallback_ytdlp_program: Option<String>,
        fallback_js_runtime_deno: Option<PathBuf>,
        resolver_override: Option<PrefetchResolverHook>,
        manifest_cache: Arc<ManifestCache>,
    ) -> Arc<Self> {
        let (status_tx, _) = watch::channel(PrefetchStatus::Idle);
        Arc::new(Self {
            backend,
            slot: Mutex::new(PrefetchSlot::Empty),
            gen: AtomicU64::new(0),
            status_tx,
            ctx,
            fallback_format,
            fallback_po_token: fallback_po_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            fallback_network_timeout_ms,
            fallback_ytdlp_program: fallback_ytdlp_program
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "yt-dlp".to_string()),
            fallback_js_runtime_deno,
            resolver_override,
            manifest_cache,
        })
    }

    pub(crate) fn get_cached_manifest(&self, key: &PrefetchKey) -> Option<Arc<PrefetchedManifest>> {
        if self.backend != PlayerBackend::YtbPlayer {
            return None;
        }
        self.manifest_cache.get_at(key, Instant::now())
    }

    pub(crate) fn evict_cached_video(&self, video_id: &str) {
        self.manifest_cache.evict_video(video_id);
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&*slot, PrefetchSlot::Ready { key, .. } if key.video_id == video_id) {
            self.gen.fetch_add(1, Ordering::SeqCst);
            *slot = PrefetchSlot::Empty;
            let _ = self.status_tx.send(PrefetchStatus::Idle);
        }
    }

    /// 実行時コンテキストから deno 実行ファイルパスを同期解決する。
    /// コンテキスト未接続の経路（`None`）と、解決結果が未検出（`Some(None)`）を区別する。
    pub(crate) fn resolve_js_runtime_deno_sync(&self) -> Option<Option<std::path::PathBuf>> {
        self.ctx
            .as_ref()
            .map(|ctx| ctx.ytdlp_resolver.js_runtime_deno_sync(&ctx.db))
    }

    pub(crate) fn resolve_effective_params(
        &self,
        explicit_format: Option<&str>,
    ) -> EffectiveYtdlParams {
        if let Some(ctx) = &self.ctx {
            let global_fmt = ctx.db.setting_get(SETTING_QUALITY_FORMAT).ok().flatten();
            let ytdl_format = resolve_launch_format(explicit_format, global_fmt)
                .unwrap_or_else(|| DEFAULT_YTDL_FORMAT.to_string());
            let po_token = po_token_setting(&ctx.db);
            let timeout_ms = network_timeout_ms(
                ctx.db
                    .setting_get(SETTING_MPV_NETWORK_TIMEOUT_MS)
                    .ok()
                    .flatten(),
            );
            let ytdlp_program = ctx
                .ytdlp_resolver
                .resolve_sync(&ctx.db)
                .unwrap_or_else(|| self.fallback_ytdlp_program.clone());
            let js_runtime_deno = ctx.ytdlp_resolver.js_runtime_deno_sync(&ctx.db);
            EffectiveYtdlParams {
                ytdl_format,
                po_token,
                network_timeout_ms: timeout_ms,
                ytdlp_program,
                js_runtime_deno,
            }
        } else {
            let ytdl_format = explicit_format
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| self.fallback_format.clone());
            EffectiveYtdlParams {
                ytdl_format,
                po_token: self.fallback_po_token.clone(),
                network_timeout_ms: self.fallback_network_timeout_ms,
                ytdlp_program: self.fallback_ytdlp_program.clone(),
                js_runtime_deno: self.fallback_js_runtime_deno.clone(),
            }
        }
    }

    /// 4 エッジ（`file-loaded` / `set_queue` / `pause` / 設定・画質変更）から呼ばれ、
    /// 先頭項目と条件の変化に応じて先読みスロットを温存・破棄・起動する。
    pub(crate) fn sync_queue_head(
        self: &Arc<Self>,
        eligible: bool,
        head_video_id: Option<&str>,
        explicit_format: Option<&str>,
    ) {
        if self.backend != PlayerBackend::YtbPlayer {
            return;
        }
        let Some(head_vid) = head_video_id else {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(
                *slot,
                PrefetchSlot::Empty
                    | PrefetchSlot::InFlight {
                        coalescing: true,
                        ..
                    }
            ) {
                self.gen.fetch_add(1, Ordering::SeqCst);
                *slot = PrefetchSlot::Empty;
                let _ = self.status_tx.send(PrefetchStatus::Idle);
            }
            return;
        };
        let params = self.resolve_effective_params(explicit_format);
        let desired_key = PrefetchKey {
            video_id: head_vid.to_string(),
            ytdl_format: params.ytdl_format,
            po_token: params.po_token,
            ytdlp_program: params.ytdlp_program,
            js_runtime_deno: params.js_runtime_deno,
        };
        let now = Instant::now();
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        match &*slot {
            PrefetchSlot::Ready { key, entry }
                if *key == desired_key && entry.is_usable_at(now) =>
            {
                return;
            }
            PrefetchSlot::InFlight {
                key, coalescing, ..
            } if *key == desired_key => {
                if eligible || *coalescing {
                    return;
                }
                self.gen.fetch_add(1, Ordering::SeqCst);
                *slot = PrefetchSlot::Empty;
                let _ = self.status_tx.send(PrefetchStatus::Idle);
                return;
            }
            PrefetchSlot::InFlight {
                coalescing: true, ..
            } => {
                // `load_video_inner` が合流待機中の `InFlight` は後続キュー更新で潰さない
                // （インスタンス終了や再起動時は `cancel_all()` が明示破棄する）。
                return;
            }
            _ => {}
        }

        // 条件変化・期限切れ・未起動のため旧スロットを破棄して必要なら新規起動する
        self.gen.fetch_add(1, Ordering::SeqCst);
        *slot = PrefetchSlot::Empty;
        if !eligible {
            let _ = self.status_tx.send(PrefetchStatus::Idle);
            return;
        }
        // 共有 VOD キャッシュに未期限切れエントリがあれば yt-dlp を起動せず Ready へ昇格する。
        if let Some(cached) = self.manifest_cache.get_at(&desired_key, now) {
            *slot = PrefetchSlot::Ready {
                key: desired_key.clone(),
                entry: cached,
            };
            let _ = self
                .status_tx
                .send(PrefetchStatus::Ready(desired_key.video_id));
            return;
        }
        let my_gen = self.gen.load(Ordering::SeqCst);
        let (tx, rx) = watch::channel(None);
        let weak: Weak<Self> = Arc::downgrade(self);
        let key_for_task = desired_key.clone();
        let resolver = self.resolver_override.clone();
        let timeout_ms = params.network_timeout_ms;
        let _ = self
            .status_tx
            .send(PrefetchStatus::InFlight(desired_key.video_id.clone()));

        let handle = tokio::spawn(async move {
            let result = match resolver {
                Some(hook) => hook(key_for_task.clone(), timeout_ms).await,
                None => resolve_manifest_for_prefetch(key_for_task.clone(), timeout_ms).await,
            };
            let Some(ctrl) = weak.upgrade() else {
                let _ = tx.send(Some(Err(PrefetchError::Cancelled)));
                return;
            };
            let mut slot = ctrl.slot.lock().unwrap_or_else(|e| e.into_inner());
            if ctrl.gen.load(Ordering::SeqCst) != my_gen {
                let _ = tx.send(Some(Err(PrefetchError::Cancelled)));
                return;
            }
            // 自タスク完了でスロットを差し替える前に abort_guard を解除し、自爆 abort を防ぐ。
            if let PrefetchSlot::InFlight {
                ref mut abort_guard,
                ..
            } = *slot
            {
                abort_guard.disarm();
            }
            match result {
                Ok(prefetched) if prefetched.is_usable_at(Instant::now()) => {
                    let now_done = Instant::now();
                    let entry = Arc::new(prefetched);
                    // 世代一致かつ未期限切れの解決結果のみ共有キャッシュへ登録する
                    // （内部で vod_cacheable 厳格判定と TTL 45 分クランプを実施）。
                    ctrl.manifest_cache.insert_at(
                        key_for_task.clone(),
                        Arc::clone(&entry),
                        now_done,
                    );
                    *slot = PrefetchSlot::Ready {
                        key: key_for_task.clone(),
                        entry: Arc::clone(&entry),
                    };
                    let _ = tx.send(Some(Ok(entry)));
                    let _ = ctrl
                        .status_tx
                        .send(PrefetchStatus::Ready(key_for_task.video_id));
                }
                Ok(_) => {
                    *slot = PrefetchSlot::Empty;
                    let err = PrefetchError::Malformed("先読み URL が既に期限切れです".to_string());
                    let _ = tx.send(Some(Err(err)));
                    let _ = ctrl
                        .status_tx
                        .send(PrefetchStatus::Failed(key_for_task.video_id));
                }
                Err(err) => {
                    tracing::debug!(
                        video_id = %key_for_task.video_id,
                        error = ?err,
                        "連続再生キュー次項目の先読みに失敗（遷移時に loadfile へフォールバック）"
                    );
                    *slot = PrefetchSlot::Empty;
                    let _ = tx.send(Some(Err(err)));
                    let _ = ctrl
                        .status_tx
                        .send(PrefetchStatus::Failed(key_for_task.video_id));
                }
            }
        });

        *slot = PrefetchSlot::InFlight {
            key: desired_key,
            abort_guard: PrefetchAbortGuard::new(handle.abort_handle()),
            rx,
            coalescing: false,
        };
    }

    /// `/settings` の全体画質保存適用時: 個別画質未指定インスタンス向けの実効画質式を返す。
    pub(crate) fn resolve_global_quality_for_instance(&self, global_format: &str) -> String {
        let trimmed = global_format.trim();
        let fallback_global = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        crate::yt::resolve_launch_format(None, fallback_global)
            .unwrap_or_else(|| DEFAULT_YTDL_FORMAT.to_string())
    }

    /// `--keep-open=yes` EOF の `take_next_for_end` で次項目を取り出した直後から
    /// `continue_video` が `take_or_await_for_load` へ入るまでの間に、並行スレッドの
    /// `pause=true` や `eof-reached=true` で一致 `InFlight` が横取りキャンセルされるのを防ぐ。
    pub(crate) fn protect_in_flight_for_continue(&self, video_id: &str) {
        if self.backend != PlayerBackend::YtbPlayer {
            return;
        }
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let PrefetchSlot::InFlight {
            ref key,
            ref mut coalescing,
            ..
        } = *slot
        {
            if key.video_id == video_id {
                *coalescing = true;
            }
        }
    }

    /// 一時停止遷移時: 進行中タスクだけを即時キャンセルし、`Ready` は有効期限内なら温存する。
    pub(crate) fn cancel_in_flight_on_pause(&self) {
        if self.backend != PlayerBackend::YtbPlayer {
            return;
        }
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.cancel_in_flight_only(Instant::now()) {
            self.gen.fetch_add(1, Ordering::SeqCst);
            let _ = self.status_tx.send(PrefetchStatus::Idle);
        }
    }

    /// インスタンス終了・再起動・キュークリア・403 失敗時: スロットを即時破棄して進行中タスクも殺す。
    pub(crate) fn cancel_all(&self) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*slot, PrefetchSlot::Empty) {
            self.gen.fetch_add(1, Ordering::SeqCst);
            *slot = PrefetchSlot::Empty;
            let _ = self.status_tx.send(PrefetchStatus::Idle);
        }
    }

    /// `switch_video` / `continue_video` から呼ばれ、一致する `Ready` を即時消費するか、
    /// 一致する `InFlight` の完了へ合流してマニフェストを返す。
    pub(crate) async fn take_or_await_for_load(
        &self,
        target_key: &PrefetchKey,
    ) -> Option<Arc<PrefetchedManifest>> {
        if self.backend != PlayerBackend::YtbPlayer {
            return None;
        }
        let inflight_rx = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::take(&mut *slot) {
                PrefetchSlot::Ready { key, entry } if key == *target_key => {
                    self.gen.fetch_add(1, Ordering::SeqCst);
                    let _ = self.status_tx.send(PrefetchStatus::Idle);
                    return entry.is_usable_at(Instant::now()).then_some(entry);
                }
                PrefetchSlot::InFlight {
                    key,
                    abort_guard,
                    rx,
                    ..
                } if key == *target_key => {
                    // `cancel_all()` が割り込めるようスロットに InFlight を戻したまま rx を購読する。
                    // 待機中に `pause` や `set_queue` で潰されないよう `coalescing = true` を立てる。
                    let rx_clone = rx.clone();
                    *slot = PrefetchSlot::InFlight {
                        key,
                        abort_guard,
                        rx,
                        coalescing: true,
                    };
                    Some(rx_clone)
                }
                PrefetchSlot::Empty => None,
                _other => {
                    // 別キーの残存スロットは破棄する
                    self.gen.fetch_add(1, Ordering::SeqCst);
                    let _ = self.status_tx.send(PrefetchStatus::Idle);
                    None
                }
            }
        };

        let Some(mut rx) = inflight_rx else {
            // 既存 PrefetchSlot の Ready / InFlight がミスした場合のみ共有 VOD キャッシュを照会する。
            return self.manifest_cache.get_at(target_key, Instant::now());
        };
        struct CoalesceResetGuard<'a> {
            ctrl: &'a PrefetchController,
            target_key: &'a PrefetchKey,
            active: bool,
        }
        impl Drop for CoalesceResetGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                if let Ok(mut slot) = self.ctrl.slot.lock() {
                    if let PrefetchSlot::InFlight {
                        ref key,
                        ref mut coalescing,
                        ..
                    } = *slot
                    {
                        if *key == *self.target_key {
                            *coalescing = false;
                        }
                    }
                }
            }
        }
        let mut guard = CoalesceResetGuard {
            ctrl: self,
            target_key,
            active: true,
        };
        loop {
            if let Some(res) = rx.borrow().clone() {
                // 合流完了したスロットを消費して Empty へ戻す
                guard.active = false;
                self.clear_slot_if_key(target_key);
                return match res {
                    Ok(entry) if entry.is_usable_at(Instant::now()) => Some(entry),
                    _ => None,
                };
            }
            if rx.changed().await.is_err() {
                // 送信側が未送出のままドロップされた場合も同一キーの待機スロットを解放する
                guard.active = false;
                self.clear_slot_if_key(target_key);
                return None;
            }
        }
    }

    /// スロットが `target_key` と一致する場合のみ世代を進めて `Empty` / `Idle` へ戻す。
    fn clear_slot_if_key(&self, target_key: &PrefetchKey) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let same_key = matches!(
            &*slot,
            PrefetchSlot::Ready { key, .. } | PrefetchSlot::InFlight { key, .. }
                if key == target_key
        );
        if same_key {
            self.gen.fetch_add(1, Ordering::SeqCst);
            *slot = PrefetchSlot::Empty;
            let _ = self.status_tx.send(PrefetchStatus::Idle);
        }
    }

    /// `isolated_perf` 用: `ytb-player` 時のみ先読み進捗監視チャネルを返す（`mpv` は `None`）。
    pub(crate) fn subscribe_status(&self) -> Option<watch::Receiver<PrefetchStatus>> {
        (self.backend == PlayerBackend::YtbPlayer).then(|| self.status_tx.subscribe())
    }
}

impl Drop for PrefetchController {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = PrefetchSlot::Empty;
        }
    }
}

/// テスト用の先読み解決器差し替えフック。
#[cfg(test)]
pub(crate) type PrefetchResolverHook = Arc<
    dyn Fn(
            PrefetchKey,
            u64,
        )
            -> Pin<Box<dyn Future<Output = Result<PrefetchedManifest, PrefetchError>> + Send>>
        + Send
        + Sync,
>;

#[cfg(not(test))]
#[allow(dead_code)]
pub(crate) type PrefetchResolverHook = Arc<
    dyn Fn(
            PrefetchKey,
            u64,
        )
            -> Pin<Box<dyn Future<Output = Result<PrefetchedManifest, PrefetchError>> + Send>>
        + Send
        + Sync,
>;

// ---------------------------------------------------------------------------
// 最小スキーマ JSON デシリアライズ（`serde_json::Value` 全量 DOM 構築を回避）
// ---------------------------------------------------------------------------

fn deserialize_string_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_vec_default<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_headers_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BTreeMap<String, Value>>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(map) = opt {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                out.insert(k, s.to_string());
            }
        }
    }
    Ok(out)
}

fn deserialize_subtitle_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<RawYtDlpSubtitle>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BTreeMap<String, Option<Vec<RawYtDlpSubtitle>>>>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(map) = opt {
        for (lang, list) in map {
            if let Some(entries) = list {
                out.insert(lang, entries);
            }
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct RawYtDlpJson {
    #[serde(default, deserialize_with = "deserialize_string_default")]
    title: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_vec_default")]
    requested_formats: Vec<RawYtDlpFormat>,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    subtitles: BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    automatic_captions: BTreeMap<String, Vec<RawYtDlpSubtitle>>,
}

#[derive(Deserialize)]
struct RawYtDlpFormat {
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
}

#[derive(Deserialize)]
struct RawYtDlpSubtitle {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
}

fn codec_is_present(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| !c.is_empty() && c != "none")
}

/// 本番経路は `https://` 限定（`ytb-player` 側検証と合わせ小文字厳格一致）。
/// テスト専用フック下のみ `http://` を許可する。
fn validate_stream_url(url: &str, allow_http_for_test: bool) -> Result<(), PrefetchError> {
    if url.is_empty() || url.chars().any(char::is_control) {
        return Err(PrefetchError::SecurityRejected(
            "URL に制御文字または空文字が含まれています".to_string(),
        ));
    }
    let rest = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if allow_http_for_test {
        url.strip_prefix("http://").ok_or_else(|| {
            PrefetchError::SecurityRejected("許可されていない URL スキームです".to_string())
        })?
    } else {
        return Err(PrefetchError::SecurityRejected(
            "許可されていない URL スキームです".to_string(),
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(PrefetchError::SecurityRejected(
            "URL のホスト部が空です".to_string(),
        ));
    }
    Ok(())
}

/// RFC 7230 `tchar`（`ytb-player/src/subtitle.rs::is_valid_header` と同一契約）。
fn is_http_header_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// HTTP ヘッダ名が RFC 7230 `tchar` のみで構成され、ヘッダ値に制御文字（`\r`, `\n`, `\0` 等）が
/// 含まれていないことを検証する（`ytb-player` 側検証契約および `subtitle.rs` と一致させる）。
fn validate_headers(headers: &BTreeMap<String, String>) -> Result<(), PrefetchError> {
    for (name, value) in headers {
        if name.is_empty()
            || !name.bytes().all(is_http_header_tchar)
            || value.chars().any(char::is_control)
        {
            return Err(PrefetchError::SecurityRejected(
                "HTTP ヘッダに制御文字または不正なヘッダ名が含まれています".to_string(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_stream_source(
    url: Option<&str>,
    fallback_headers: &BTreeMap<String, String>,
    own_headers: &BTreeMap<String, String>,
    vcodec: Option<&str>,
    acodec: Option<&str>,
    ext: Option<&str>,
    protocol: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
    allow_http_for_test: bool,
) -> Result<IpcManifestStreamSource, PrefetchError> {
    let url = url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| PrefetchError::Malformed("format に url がありません".to_string()))?;
    validate_stream_url(url, allow_http_for_test)?;
    let mut headers = fallback_headers.clone();
    headers.extend(own_headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    validate_headers(&headers)?;
    let codec = vcodec
        .filter(|c| !c.is_empty() && *c != "none")
        .or_else(|| acodec.filter(|c| !c.is_empty() && *c != "none"))
        .unwrap_or_default()
        .to_string();
    Ok(IpcManifestStreamSource {
        url: url.to_string(),
        headers,
        ext: ext.unwrap_or_default().to_string(),
        protocol: protocol.unwrap_or_default().to_string(),
        codec,
        width: width.filter(|&w| w > 0),
        height: height.filter(|&h| h > 0),
        fps: fps.filter(|f| f.is_finite() && *f > 0.0),
    })
}

fn is_webvtt_subtitle(ext: Option<&str>, url: &str) -> bool {
    if ext.is_some_and(|e| e.eq_ignore_ascii_case("vtt")) {
        return true;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.to_ascii_lowercase().ends_with(".vtt")
}

fn has_tlang_query(url: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("");
        key.eq_ignore_ascii_case("tlang")
    })
}

fn subtitle_lang_priority(language: &str) -> u8 {
    let lower = language.to_ascii_lowercase();
    if lower == "ja" || lower.starts_with("ja-") || lower.starts_with("ja_") {
        0
    } else if lower == "en" || lower.starts_with("en-") || lower.starts_with("en_") {
        1
    } else {
        2
    }
}

fn collect_normalized_subtitles(
    manual: &BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    automatic: &BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    fallback_headers: &BTreeMap<String, String>,
    allow_http_for_test: bool,
) -> Vec<IpcManifestSubtitleSource> {
    let mut seen: HashSet<(String, bool)> = HashSet::new();
    let mut collected = Vec::new();
    for (is_auto, map) in [(false, manual), (true, automatic)] {
        for (language, entries) in map {
            if language.trim().is_empty() || language.chars().any(char::is_control) {
                continue;
            }
            let dedup_key = (language.to_ascii_lowercase(), is_auto);
            if seen.contains(&dedup_key) {
                continue;
            }
            for entry in entries {
                let Some(url) = entry.url.as_deref().filter(|u| !u.is_empty()) else {
                    continue;
                };
                if !is_webvtt_subtitle(entry.ext.as_deref(), url) {
                    continue;
                }
                if is_auto && has_tlang_query(url) {
                    continue;
                }
                if validate_stream_url(url, allow_http_for_test).is_err() {
                    continue;
                }
                let mut merged_headers = fallback_headers.clone();
                merged_headers.extend(
                    entry
                        .http_headers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                if validate_headers(&merged_headers).is_err() {
                    continue;
                }
                seen.insert(dedup_key.clone());
                collected.push(IpcManifestSubtitleSource {
                    url: url.to_string(),
                    language: language.clone(),
                    extension: "vtt".to_string(),
                    automatic: is_auto,
                    headers: merged_headers,
                });
                break;
            }
        }
    }
    collected.sort_by(|a, b| {
        a.automatic
            .cmp(&b.automatic)
            .then_with(|| {
                subtitle_lang_priority(&a.language).cmp(&subtitle_lang_priority(&b.language))
            })
            .then_with(|| {
                a.language
                    .to_ascii_lowercase()
                    .cmp(&b.language.to_ascii_lowercase())
            })
    });
    collected.truncate(MAX_IPC_MANIFEST_SUBTITLE_TRACKS);
    collected
}

/// ストリーム URL の `expire=<UNIX秒>` クエリを抽出する。
pub(crate) fn extract_expire_unix(url: &str) -> Option<u64> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.eq_ignore_ascii_case("expire") {
                if let Ok(ts) = v.parse::<u64>() {
                    return Some(ts);
                }
            }
        }
    }
    None
}

/// 映像・音声 URL の `expire` クエリと現在 UNIX 時刻から先読みキャッシュの TTL を算出する。
/// `expire` 含有時は `expire - 300s`、非含有時は固定 15 分 TTL とし、いずれも
/// `MANIFEST_CACHE_MAX_TTL`（45 分）でクランプする。
pub(crate) fn compute_prefetch_ttl(
    video_url: &str,
    audio_url: Option<&str>,
    now_unix_secs: u64,
) -> Duration {
    let min_expire = [Some(video_url), audio_url]
        .into_iter()
        .flatten()
        .filter_map(extract_expire_unix)
        .min();
    let ttl = match min_expire {
        Some(expire_unix) => {
            let safe_deadline = expire_unix.saturating_sub(EXPIRE_SAFETY_MARGIN_SECS);
            Duration::from_secs(safe_deadline.saturating_sub(now_unix_secs))
        }
        None => Duration::from_secs(FALLBACK_TTL_SECS),
    };
    ttl.min(MANIFEST_CACHE_MAX_TTL)
}

/// `yt-dlp --dump-single-json` の標準出力バイト列を型付き最小スキーマで解析し、
/// セキュリティ検証と WebVTT 字幕正規化を行った `PrefetchedManifest` を生成する。
pub(crate) fn parse_ytdlp_manifest_bytes(
    stdout: &[u8],
    now_unix_secs: u64,
    now_instant: Instant,
    allow_http_for_test: bool,
) -> Result<PrefetchedManifest, PrefetchError> {
    let raw: RawYtDlpJson =
        serde_json::from_slice(stdout).map_err(|e| PrefetchError::Json(e.to_string()))?;

    let mut video: Option<IpcManifestStreamSource> = None;
    let mut audio: Option<IpcManifestStreamSource> = None;

    for fmt in &raw.requested_formats {
        if video.is_none() && codec_is_present(fmt.vcodec.as_deref()) {
            video = Some(build_stream_source(
                fmt.url.as_deref(),
                &raw.http_headers,
                &fmt.http_headers,
                fmt.vcodec.as_deref(),
                fmt.acodec.as_deref(),
                fmt.ext.as_deref(),
                fmt.protocol.as_deref(),
                fmt.width,
                fmt.height,
                fmt.fps,
                allow_http_for_test,
            )?);
        }
        if audio.is_none() && codec_is_present(fmt.acodec.as_deref()) {
            audio = Some(build_stream_source(
                fmt.url.as_deref(),
                &raw.http_headers,
                &fmt.http_headers,
                fmt.vcodec.as_deref(),
                fmt.acodec.as_deref(),
                fmt.ext.as_deref(),
                fmt.protocol.as_deref(),
                fmt.width,
                fmt.height,
                fmt.fps,
                allow_http_for_test,
            )?);
        }
    }

    if video.is_none() && audio.is_none() && raw.url.as_deref().is_some_and(|u| !u.is_empty()) {
        let empty = BTreeMap::new();
        let src = build_stream_source(
            raw.url.as_deref(),
            &empty,
            &raw.http_headers,
            raw.vcodec.as_deref(),
            raw.acodec.as_deref(),
            raw.ext.as_deref(),
            raw.protocol.as_deref(),
            raw.width,
            raw.height,
            raw.fps,
            allow_http_for_test,
        )?;
        let has_v = codec_is_present(raw.vcodec.as_deref());
        let has_a = codec_is_present(raw.acodec.as_deref());
        let codecs_unspecified = raw.vcodec.is_none() && raw.acodec.is_none();
        // muxed 単一 URL で vcodec/acodec が両方省略された場合は video/audio 同一 URL とし、
        // ytb-player の `same_media_input` 経路で映像・音声の双方を開けるようにする。
        if has_v || codecs_unspecified || !has_a {
            video = Some(src.clone());
        }
        if has_a || codecs_unspecified {
            audio = Some(src);
        }
    }

    let video = video.ok_or_else(|| {
        PrefetchError::Malformed("yt-dlp JSON に再生可能な映像ストリームがありません".to_string())
    })?;

    let duration_seconds = raw.duration.filter(|d| d.is_finite() && *d >= 0.0);
    let is_live = if raw.is_live == Some(true) || raw.live_status.as_deref() == Some("is_live") {
        Some(true)
    } else if raw.is_live.is_some() || raw.live_status.is_some() {
        Some(false)
    } else {
        None
    };
    let subtitles = collect_normalized_subtitles(
        &raw.subtitles,
        &raw.automatic_captions,
        &raw.http_headers,
        allow_http_for_test,
    );
    let ttl = compute_prefetch_ttl(
        &video.url,
        audio.as_ref().map(|a| a.url.as_str()),
        now_unix_secs,
    );
    let expires_at = now_instant.checked_add(ttl).ok_or_else(|| {
        PrefetchError::Malformed("先読み URL の有効期限計算が上限を超過しました".to_string())
    })?;
    let vod_cacheable = is_vod_cacheable_manifest(
        raw.is_live,
        raw.live_status.as_deref(),
        duration_seconds,
        &video,
        audio.as_ref(),
    );

    Ok(PrefetchedManifest {
        manifest: IpcManifestPayload {
            video,
            audio,
            duration_seconds,
            is_live,
            subtitles,
            title: raw.title,
            source_url: None,
        },
        expires_at,
        vod_cacheable,
        evicted: Arc::default(),
    })
}

/// `IpcManifestPayload` を複製せず直接 JSON 直列化するための借用ビュー。
#[derive(Serialize)]
struct BorrowedManifestPayload<'a> {
    video: &'a IpcManifestStreamSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<&'a IpcManifestStreamSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_live: Option<bool>,
    subtitles: &'a [IpcManifestSubtitleSource],
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<&'a str>,
}

/// `load-manifest` コマンド配列を借用ビューから直接 JSON 配列文字列へ直列化し、
/// IPC 1 行長が `MAX_IPC_LINE_BYTES`（256 KiB）未満に収まることを保証する。
/// 超過時は字幕を 64 件 → 0 件へ段階縮小し、なお超過する場合は `None` を返す。
pub(crate) fn build_load_manifest_command_raw(
    manifest: &IpcManifestPayload,
    start_sec: f64,
    source_url: Option<&str>,
) -> Option<String> {
    let resolved_source_url = manifest.source_url.as_deref().or(source_url);
    let start_opt = if start_sec.is_finite() && start_sec > 0.0 {
        Some(format!("{start_sec}"))
    } else {
        None
    };

    let mut bytes = Vec::with_capacity(4096);
    let mut prev_sub_len = None;
    for cap in [MAX_IPC_MANIFEST_SUBTITLE_TRACKS, 64, 0] {
        let sub_len = manifest.subtitles.len().min(cap);
        if prev_sub_len == Some(sub_len) {
            continue;
        }
        prev_sub_len = Some(sub_len);
        let payload = BorrowedManifestPayload {
            video: &manifest.video,
            audio: manifest.audio.as_ref(),
            duration_seconds: manifest.duration_seconds,
            is_live: manifest.is_live,
            subtitles: &manifest.subtitles[..sub_len],
            title: manifest.title.as_str(),
            source_url: resolved_source_url,
        };
        bytes.clear();
        bytes.extend_from_slice(br#"["load-manifest","#);
        serde_json::to_writer(&mut bytes, &payload).ok()?;
        bytes.extend_from_slice(br#","replace""#);
        if let Some(start_str) = start_opt.as_deref() {
            bytes.extend_from_slice(br#",{"start":"#);
            serde_json::to_writer(&mut bytes, start_str).ok()?;
            bytes.push(b'}');
        }
        bytes.push(b']');
        if bytes.len() + IPC_ENVELOPE_OVERHEAD_BYTES < MAX_IPC_LINE_BYTES {
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

/// 既存単体テスト互換用の `Value` 配列ラッパー。本番経路は `build_load_manifest_command_raw` を使う。
#[cfg(test)]
pub(crate) fn build_load_manifest_command(
    manifest: &IpcManifestPayload,
    start_sec: f64,
    source_url: Option<&str>,
) -> Option<Vec<Value>> {
    let raw = build_load_manifest_command_raw(manifest, start_sec, source_url)?;
    serde_json::from_str(&raw).ok()
}

/// `yt-dlp` 起動引数を組み立てる。`network_timeout_ms > 0` の場合は `--socket-timeout` を反映する。
pub(crate) fn build_prefetch_ytdlp_args(key: &PrefetchKey, network_timeout_ms: u64) -> Vec<String> {
    let mut args = vec![
        "--dump-single-json".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
    ];
    let fmt = key.ytdl_format.trim();
    if !fmt.is_empty() {
        args.push("-f".to_string());
        args.push(fmt.to_string());
    }
    if network_timeout_ms > 0 {
        let secs = network_timeout_ms.div_ceil(1000).max(1);
        args.push("--socket-timeout".to_string());
        args.push(secs.to_string());
    }
    args.extend(crate::yt::po_token_args(key.po_token.as_deref()));
    args.extend(crate::yt::js_runtime_args(key.js_runtime_deno.as_deref()));
    args.push("--".to_string());
    args.push(format!("https://www.youtube.com/watch?v={}", key.video_id));
    args
}

fn extract_host_from_https_url(url: &str) -> Option<String> {
    let rest = if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        &url[8..]
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.starts_with('[') {
        // IPv6 リテラルは DNS 解決不要
        return None;
    }
    let host = host_port.split(':').next()?.trim().trim_end_matches('.');
    if host.is_empty() || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// 解決済みマニフェストの CDN ホスト（最大 2 件）を重複除外で抽出する。
fn collect_manifest_dns_hosts(manifest: &IpcManifestPayload) -> [Option<String>; 2] {
    let mut hosts: [Option<String>; 2] = [None, None];
    let mut len = 0;
    for url in [
        Some(manifest.video.url.as_str()),
        manifest.audio.as_ref().map(|a| a.url.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(host) = extract_host_from_https_url(url) {
            let duplicate = hosts[..len]
                .iter()
                .any(|existing| existing.as_deref() == Some(host.as_str()));
            if !duplicate && len < hosts.len() {
                hosts[len] = Some(host);
                len += 1;
            }
        }
    }
    hosts
}

async fn prewarm_hosts_with<F, Fut>(hosts: [Option<String>; 2], lookup: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = ()>,
{
    let [first, second] = hosts;
    let resolve_one = |host: Option<String>| {
        let lookup = &lookup;
        async move {
            if let Some(host) = host {
                let _ = tokio::time::timeout(DNS_PREWARM_TIMEOUT, lookup(host)).await;
            }
        }
    };
    tokio::join!(resolve_one(first), resolve_one(second));
}

/// 解決済みマニフェストの CDN ホスト（最大 2 件）に対して OS DNS キャッシュを 1 回だけ並列事前ウォームする。
/// ソケット接続やアドレス保持は一切行わない。
pub(crate) async fn prewarm_manifest_dns(manifest: &IpcManifestPayload) {
    let hosts = collect_manifest_dns_hosts(manifest);
    prewarm_hosts_with(hosts, |host| async move {
        let _ = tokio::net::lookup_host((host.as_str(), 443)).await;
    })
    .await;
}

/// 本番用の先読み `yt-dlp` 実行とマニフェスト解決＋DNS 事前ウォーム。
pub(crate) async fn resolve_manifest_for_prefetch(
    key: PrefetchKey,
    network_timeout_ms: u64,
) -> Result<PrefetchedManifest, PrefetchError> {
    let args = build_prefetch_ytdlp_args(&key, network_timeout_ms);
    let mut cmd = Command::new(&key.ytdlp_program);
    cmd.args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::util::CREATE_NO_WINDOW);

    let process_timeout = if network_timeout_ms > 0 {
        Duration::from_millis(network_timeout_ms.saturating_mul(2)).clamp(
            PREFETCH_PROCESS_TIMEOUT_FLOOR,
            PREFETCH_PROCESS_TIMEOUT_CEIL,
        )
    } else {
        Duration::from_secs(60)
    };

    let output = tokio::time::timeout(
        process_timeout,
        crate::util::job_object::output_in_job(&mut cmd),
    )
    .await
    .map_err(|_| PrefetchError::Timeout)?
    .map_err(|e| PrefetchError::Spawn(e.to_string()))?;

    if !output.status.success() {
        return Err(PrefetchError::Exit(output.status.code().unwrap_or(-1)));
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let prefetched = parse_ytdlp_manifest_bytes(&output.stdout, now_unix, Instant::now(), false)?;
    prewarm_manifest_dns(&prefetched.manifest).await;
    Ok(prefetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ytdlp_json(video_url: &str, audio_url: Option<&str>) -> Vec<u8> {
        let mut requested = vec![json!({
            "url": video_url,
            "vcodec": "av01.0.08M.08",
            "acodec": "none",
            "ext": "mp4",
            "protocol": "https",
            "width": 1920,
            "height": 1080,
            "fps": 60.0,
            "http_headers": { "User-Agent": "Mozilla/5.0" }
        })];
        if let Some(aurl) = audio_url {
            requested.push(json!({
                "url": aurl,
                "vcodec": "none",
                "acodec": "opus",
                "ext": "webm",
                "protocol": "https",
                "http_headers": { "User-Agent": "Mozilla/5.0" }
            }));
        }
        serde_json::to_vec(&json!({
            "title": "Sample Video",
            "duration": 180.5,
            "requested_formats": requested,
            "formats": [{"format_id": "ignored-huge-list"}],
            "description": "ignored",
            "subtitles": {},
            "automatic_captions": {}
        }))
        .unwrap()
    }

    #[test]
    fn security_rejects_non_https_in_prod_and_allows_http_only_in_test_hook() {
        let http_json = sample_ytdlp_json("http://127.0.0.1:8080/v.mp4", None);
        let now = Instant::now();
        assert!(matches!(
            parse_ytdlp_manifest_bytes(&http_json, 1_700_000_000, now, false),
            Err(PrefetchError::SecurityRejected(_))
        ));
        let ok = parse_ytdlp_manifest_bytes(&http_json, 1_700_000_000, now, true)
            .expect("test hook allows http://");
        assert_eq!(ok.manifest.video.url, "http://127.0.0.1:8080/v.mp4");

        let file_json = sample_ytdlp_json("file:///etc/passwd", None);
        assert!(matches!(
            parse_ytdlp_manifest_bytes(&file_json, 1_700_000_000, now, true),
            Err(PrefetchError::SecurityRejected(_))
        ));

        // ytb-player 側の検証契約に合わせ、大文字スキームも送信前に拒否する
        let upper_json = sample_ytdlp_json("HTTPS://rr1---sn-test.googlevideo.com/v.mp4", None);
        assert!(matches!(
            parse_ytdlp_manifest_bytes(&upper_json, 1_700_000_000, now, false),
            Err(PrefetchError::SecurityRejected(_))
        ));
    }

    #[test]
    fn security_rejects_control_chars_in_header_names_and_values() {
        let now = Instant::now();
        for (bad_key, bad_val) in [
            ("X-Bad\r\nInjected", "ok"),
            ("X-Good", "val\r\nEvil: 1"),
            ("X-Null\0", "ok"),
            ("X-Good", "val\0null"),
            ("X-Colon:Bad", "ok"),
            ("X-Space Bad", "ok"),
        ] {
            let payload = serde_json::to_vec(&json!({
                "title": "Bad Header",
                "requested_formats": [{
                    "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=1700001000",
                    "vcodec": "avc1",
                    "acodec": "mp4a",
                    "http_headers": { bad_key: bad_val }
                }]
            }))
            .unwrap();
            assert!(
                matches!(
                    parse_ytdlp_manifest_bytes(&payload, 1_700_000_000, now, false),
                    Err(PrefetchError::SecurityRejected(_))
                ),
                "制御文字ヘッダ ({bad_key:?}: {bad_val:?}) を拒否すること"
            );
        }
    }

    #[test]
    fn subtitles_filter_webvtt_exclude_tlang_prioritize_manual_ja_en_and_cap_128() {
        let mut manual = serde_json::Map::new();
        let mut auto = serde_json::Map::new();
        manual.insert(
            "fr".to_string(),
            json!([
                {"ext": "json3", "url": "https://www.youtube.com/api/timedtext?lang=fr&fmt=json3"},
                {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=fr&fmt=vtt"}
            ]),
        );
        manual.insert(
            "ja".to_string(),
            json!([
                {"ext": "srv3", "url": "https://www.youtube.com/api/timedtext?lang=ja&fmt=srv3"},
                {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=ja&fmt=vtt"}
            ]),
        );
        manual.insert(
            "en-US".to_string(),
            json!([{"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en-US&fmt=vtt"}]),
        );
        // 自動翻訳（tlang=）は除外されること
        auto.insert(
            "ja".to_string(),
            json!([
                {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en&tlang=ja&fmt=vtt"}
            ]),
        );
        auto.insert(
            "en".to_string(),
            json!([
                {"ext": "vtt", "url": "https://www.youtube.com/api/timedtext?lang=en&fmt=vtt"}
            ]),
        );
        // 150 言語追加して 128 件切り詰めを確認
        for i in 0..150 {
            auto.insert(
                format!("zz-{i:03}"),
                json!([
                    {"ext": "json3", "url": format!("https://www.youtube.com/api/timedtext?lang=zz-{i}&fmt=json3")},
                    {"ext": "vtt", "url": format!("https://www.youtube.com/api/timedtext?lang=zz-{i}&fmt=vtt")}
                ]),
            );
        }

        let payload = serde_json::to_vec(&json!({
            "title": "Sub Test",
            "duration": 60.0,
            "requested_formats": [{
                "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=1700001000",
                "vcodec": "avc1",
                "acodec": "mp4a"
            }],
            "subtitles": manual,
            "automatic_captions": auto
        }))
        .unwrap();

        let parsed = parse_ytdlp_manifest_bytes(&payload, 1_700_000_000, Instant::now(), false)
            .expect("parsed");
        assert_eq!(
            parsed.manifest.subtitles.len(),
            MAX_IPC_MANIFEST_SUBTITLE_TRACKS
        );
        assert!(parsed
            .manifest
            .subtitles
            .iter()
            .all(|s| s.extension == "vtt"));
        assert!(parsed
            .manifest
            .subtitles
            .iter()
            .all(|s| !(s.automatic && s.url.contains("tlang="))));
        // 先頭順: 手動 ja -> 手動 en-US -> 手動 fr -> 自動 en -> 自動 zz-...
        assert_eq!(parsed.manifest.subtitles[0].language, "ja");
        assert!(!parsed.manifest.subtitles[0].automatic);
        assert_eq!(parsed.manifest.subtitles[1].language, "en-US");
        assert!(!parsed.manifest.subtitles[1].automatic);
        assert_eq!(parsed.manifest.subtitles[2].language, "fr");
        assert!(!parsed.manifest.subtitles[2].automatic);
        assert_eq!(parsed.manifest.subtitles[3].language, "en");
        assert!(parsed.manifest.subtitles[3].automatic);
    }

    #[test]
    fn ipc_line_length_guard_shrinks_subtitles_and_falls_back_when_still_oversized() {
        let big_sub_url = format!("https://www.youtube.com/sub/{}", "a".repeat(3000));
        let subtitles: Vec<IpcManifestSubtitleSource> = (0..120)
            .map(|i| IpcManifestSubtitleSource {
                url: format!("{big_sub_url}/{i}.vtt"),
                language: format!("lang-{i:03}"),
                extension: "vtt".to_string(),
                automatic: false,
                headers: BTreeMap::new(),
            })
            .collect();
        let manifest = IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: "https://rr1---sn-test.googlevideo.com/v".to_string(),
                headers: BTreeMap::new(),
                ext: "mp4".to_string(),
                protocol: "https".to_string(),
                codec: "av01".to_string(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60.0),
            },
            audio: None,
            duration_seconds: Some(120.0),
            is_live: None,
            subtitles,
            title: "Oversized Subtitles".to_string(),
            source_url: None,
        };
        let cmd = build_load_manifest_command(
            &manifest,
            15.5,
            Some("https://www.youtube.com/watch?v=test"),
        )
        .expect("字幕段階縮小で 256 KiB 未満に収まること");
        assert_eq!(
            cmd[1]["source_url"],
            json!("https://www.youtube.com/watch?v=test")
        );
        let serialized = serde_json::to_string(&cmd).unwrap();
        assert!(serialized.len() + IPC_ENVELOPE_OVERHEAD_BYTES < MAX_IPC_LINE_BYTES);
        assert_eq!(cmd[3], json!({ "start": "15.5" }));
        let shrunk_subs = cmd[1]["subtitles"].as_array().unwrap().len();
        assert!(shrunk_subs <= 64);

        // 本体 URL 自体が 256 KiB を超える場合は安全に None（loadfile フォールバック）を返す
        let huge_manifest = IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: format!(
                    "https://rr1---sn-test.googlevideo.com/{}",
                    "x".repeat(MAX_IPC_LINE_BYTES)
                ),
                headers: BTreeMap::new(),
                ext: String::new(),
                protocol: String::new(),
                codec: String::new(),
                width: None,
                height: None,
                fps: None,
            },
            audio: None,
            duration_seconds: None,
            is_live: None,
            subtitles: Vec::new(),
            title: String::new(),
            source_url: None,
        };
        assert!(build_load_manifest_command(&huge_manifest, 0.0, None).is_none());
    }

    #[test]
    fn compute_prefetch_ttl_uses_min_expire_minus_300s_or_15min_fallback() {
        let now = 1_700_000_000;
        let ttl = compute_prefetch_ttl(
            "https://rr1---sn-a.googlevideo.com/v?expire=1700001800",
            Some("https://rr2---sn-b.googlevideo.com/a?expire=1700001000"),
            now,
        );
        assert_eq!(ttl, Duration::from_secs(700)); // min(1800, 1000) - 300 = 700

        // expire 300 秒以内は即時期限切れ（TTL=0）
        let expired = compute_prefetch_ttl(
            "https://rr1---sn-a.googlevideo.com/v?expire=1700000200",
            None,
            now,
        );
        assert_eq!(expired, Duration::ZERO);

        // expire 非含有時は 15 分固定 TTL
        let fallback =
            compute_prefetch_ttl("https://rr1---sn-a.googlevideo.com/v?itag=137", None, now);
        assert_eq!(fallback, Duration::from_secs(15 * 60));
    }

    #[test]
    fn build_prefetch_ytdlp_args_includes_format_timeout_and_po_token() {
        let key = PrefetchKey {
            video_id: "YE7VzlLtp-4".to_string(),
            ytdl_format: "bv*[height<=1080]+ba/b".to_string(),
            po_token: Some("web.gvs+TOKEN123".to_string()),
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };
        let args = build_prefetch_ytdlp_args(&key, 12_500);
        assert!(args
            .windows(2)
            .any(|w| w == ["-f", "bv*[height<=1080]+ba/b"]));
        assert!(args.windows(2).any(|w| w == ["--socket-timeout", "13"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--extractor-args", "youtube:po_token=web.gvs+TOKEN123"]));
        assert!(!args.iter().any(|a| a == "--js-runtimes"));
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://www.youtube.com/watch?v=YE7VzlLtp-4")
        );
    }

    #[test]
    fn build_prefetch_ytdlp_args_includes_js_runtime_deno_when_absolute() {
        let deno_path = if cfg!(windows) {
            PathBuf::from(r"C:\Users\dev\AppData\Local\yt-browser\bin\deno.exe")
        } else {
            PathBuf::from("/opt/yt-browser/bin/deno")
        };
        let expected = format!("deno:{}", deno_path.display());
        let key = PrefetchKey {
            video_id: "YE7VzlLtp-4".to_string(),
            ytdl_format: "bv*[height<=1080]+ba/b".to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: Some(deno_path),
        };
        let args = build_prefetch_ytdlp_args(&key, 0);
        assert!(
            args.windows(2)
                .any(|w| w == ["--js-runtimes", expected.as_str()]),
            "args={args:?}"
        );
        // `--` より前に配置されること
        let js_idx = args.iter().position(|a| a == "--js-runtimes").unwrap();
        let sep_idx = args.iter().position(|a| a == "--").unwrap();
        assert!(js_idx < sep_idx);
    }

    fn make_test_manifest(video_url: &str, expires_at: Instant) -> PrefetchedManifest {
        PrefetchedManifest {
            manifest: IpcManifestPayload {
                video: IpcManifestStreamSource {
                    url: video_url.to_string(),
                    headers: BTreeMap::new(),
                    ext: "mp4".to_string(),
                    protocol: "https".to_string(),
                    codec: "av01".to_string(),
                    width: Some(1920),
                    height: Some(1080),
                    fps: Some(60.0),
                },
                audio: None,
                duration_seconds: Some(120.0),
                is_live: Some(false),
                subtitles: Vec::new(),
                title: "Test".to_string(),
                source_url: None,
            },
            expires_at,
            vod_cacheable: true,
            evicted: Arc::default(),
        }
    }

    #[tokio::test]
    async fn prefetch_controller_lifecycle_mpv_isolation_pause_expiry_and_settings_invalidation() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        let db = Db::connect_in_memory().unwrap();
        let ytdlp = YtDlpResolver::new(None);
        let calls = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());
        let block_next = Arc::new(std::sync::atomic::AtomicBool::new(false));

        struct DropCounter(Arc<AtomicUsize>, bool);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let hook: PrefetchResolverHook = {
            let calls = Arc::clone(&calls);
            let aborted = Arc::clone(&aborted);
            let gate = Arc::clone(&gate);
            let block_next = Arc::clone(&block_next);
            Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
                calls.fetch_add(1, Ordering::SeqCst);
                let aborted = Arc::clone(&aborted);
                let gate = Arc::clone(&gate);
                let should_block = block_next.load(Ordering::SeqCst);
                Box::pin(async move {
                    let mut guard = DropCounter(aborted, false);
                    if should_block {
                        gate.notified().await;
                    }
                    guard.1 = true;
                    Ok(make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        Instant::now() + Duration::from_secs(600),
                    ))
                })
            })
        };

        // 1. mpv バックエンドでは一切先読みを起動しない（M5 維持）
        let mpv_ctrl = PrefetchController::new(
            PlayerBackend::Mpv,
            Some(PrefetchContext {
                db: db.clone(),
                ytdlp_resolver: ytdlp.clone(),
            }),
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::new(ManifestCache::default()),
        );
        assert!(mpv_ctrl.subscribe_status().is_none());
        mpv_ctrl.sync_queue_head(true, Some("VID_B"), None);
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 2. ytb-player バックエンド: file-loaded 前（eligible=false）は起動しない
        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            Some(PrefetchContext {
                db: db.clone(),
                ytdlp_resolver: ytdlp.clone(),
            }),
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::new(ManifestCache::default()),
        );
        let mut status_rx = ctrl.subscribe_status().expect("ytb-player exposes status");
        ctrl.sync_queue_head(false, Some("VID_B"), None);
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 3. 再生中（ライブ duration==0.0 含む eligible=true）で起動して Ready へ到達
        ctrl.sync_queue_head(true, Some("VID_B"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
                status_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("Ready 到達");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 4. 先頭不変の再武装ではキャッシュを温存し再起動しない
        ctrl.sync_queue_head(true, Some("VID_B"), None);
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 5. Ready 状態での一時停止は Ready を温存する
        ctrl.cancel_in_flight_on_pause();
        assert_eq!(
            *status_rx.borrow(),
            PrefetchStatus::Ready("VID_B".to_string())
        );

        // 6. 画質設定変更・PO Token 変更時は旧キャッシュを破棄して再先読みする
        db.setting_set(SETTING_QUALITY_FORMAT, "bv*[height<=720]+ba/b")
            .unwrap();
        ctrl.sync_queue_head(true, Some("VID_B"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
                status_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("画質変更後の再先読み完了");

        db.setting_set(crate::yt::SETTING_PO_TOKEN, "web.gvs+NEWTOKEN")
            .unwrap();
        ctrl.sync_queue_head(true, Some("VID_B"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
            while *status_rx.borrow() != PrefetchStatus::Ready("VID_B".to_string()) {
                status_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("PO Token 変更後の再先読み完了");

        // 7. InFlight 中に一時停止・先頭変更・キュークリアが来たら即座に abort される
        block_next.store(true, Ordering::SeqCst);
        ctrl.sync_queue_head(true, Some("VID_C"), None);
        assert_eq!(
            *status_rx.borrow(),
            PrefetchStatus::InFlight("VID_C".to_string())
        );
        tokio::task::yield_now().await;
        ctrl.cancel_in_flight_on_pause();
        tokio::time::timeout(Duration::from_secs(2), async {
            while aborted.load(Ordering::SeqCst) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pause による InFlight 即時キャンセル");
        assert_eq!(*status_rx.borrow(), PrefetchStatus::Idle);

        // キュークリア（head = None）でも InFlight を即時キャンセル
        ctrl.sync_queue_head(true, Some("VID_D"), None);
        tokio::task::yield_now().await;
        ctrl.sync_queue_head(true, None, None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while aborted.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("キュークリアによる InFlight 即時キャンセル");

        // 8. 期限切れ Ready は消費時に None（loadfile フォールバック）を返す
        let expired_key = PrefetchKey {
            video_id: "VID_EXP".to_string(),
            ytdl_format: "bv*[height<=720]+ba/b".to_string(),
            po_token: Some("web.gvs+NEWTOKEN".to_string()),
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };
        *ctrl.slot.lock().unwrap() = PrefetchSlot::Ready {
            key: expired_key.clone(),
            entry: Arc::new(make_test_manifest(
                "https://rr1---sn-test.googlevideo.com/expired",
                Instant::now() - Duration::from_secs(1),
            )),
        };
        assert!(ctrl.take_or_await_for_load(&expired_key).await.is_none());
    }

    #[tokio::test]
    async fn prefetch_controller_coalesces_inflight_on_switch_without_double_spawn() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let hook: PrefetchResolverHook = {
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
                calls.fetch_add(1, Ordering::SeqCst);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    release.notified().await;
                    Ok(make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        Instant::now() + Duration::from_secs(600),
                    ))
                })
            })
        };

        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(hook),
            Arc::new(ManifestCache::default()),
        );
        ctrl.sync_queue_head(true, Some("VID_COALESCE"), None);
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let key = PrefetchKey {
            video_id: "VID_COALESCE".to_string(),
            ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };
        let waiter = {
            let ctrl = Arc::clone(&ctrl);
            let key = key.clone();
            tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
        };
        tokio::task::yield_now().await;
        release.notify_one();

        let entry = waiter
            .await
            .unwrap()
            .expect("InFlight 完了に合流してマニフェストを受け取れること");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let cmd = build_load_manifest_command(&entry.manifest, 42.5, None).expect("cmd built");
        assert_eq!(cmd[0], json!("load-manifest"));
        assert_eq!(cmd[2], json!("replace"));
        assert_eq!(cmd[3], json!({ "start": "42.5" }));
    }

    #[test]
    fn muxed_single_url_without_codec_fields_populates_both_video_and_audio() {
        let now = Instant::now();
        let muxed_unspecified = serde_json::to_vec(&json!({
            "title": "Muxed Unspecified",
            "duration": 90.0,
            "url": "https://rr1---sn-test.googlevideo.com/muxed.mp4?expire=1700001000"
        }))
        .unwrap();
        let parsed =
            parse_ytdlp_manifest_bytes(&muxed_unspecified, 1_700_000_000, now, false).unwrap();
        assert_eq!(
            parsed.manifest.audio.as_ref().map(|a| a.url.as_str()),
            Some(parsed.manifest.video.url.as_str()),
            "vcodec/acodec 省略の単一 URL は same_media_input 経路で音声も開けるよう audio にも設定すること"
        );

        let video_only = serde_json::to_vec(&json!({
            "title": "Video Only",
            "duration": 90.0,
            "url": "https://rr1---sn-test.googlevideo.com/vonly.mp4?expire=1700001000",
            "vcodec": "av01",
            "acodec": "none"
        }))
        .unwrap();
        let parsed_vonly =
            parse_ytdlp_manifest_bytes(&video_only, 1_700_000_000, now, false).unwrap();
        assert!(parsed_vonly.manifest.audio.is_none());
    }

    #[tokio::test]
    async fn coalescing_inflight_survives_pause_and_queue_update_until_resolved() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let hook: PrefetchResolverHook = {
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
                calls.fetch_add(1, Ordering::SeqCst);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    release.notified().await;
                    Ok(make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        Instant::now() + Duration::from_secs(600),
                    ))
                })
            })
        };

        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(hook),
            Arc::new(ManifestCache::default()),
        );
        ctrl.sync_queue_head(true, Some("VID_COAL"), None);
        tokio::task::yield_now().await;

        let key = PrefetchKey {
            video_id: "VID_COAL".to_string(),
            ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };
        let waiter = {
            let ctrl = Arc::clone(&ctrl);
            let key = key.clone();
            tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
        };
        tokio::task::yield_now().await;

        // 合流待機中に pause や eligible=false のキュー更新・キュークリアが割り込んでも潰されないこと
        ctrl.cancel_in_flight_on_pause();
        ctrl.sync_queue_head(false, Some("VID_COAL"), None);
        ctrl.sync_queue_head(false, None, None);

        release.notify_one();
        let entry = waiter
            .await
            .unwrap()
            .expect("合流待機中の InFlight は一時停止・キュー更新で中断されず完了すること");
        assert_eq!(
            entry.manifest.video.url,
            "https://rr1---sn-test.googlevideo.com/VID_COAL"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn subtitles_inherit_top_level_headers_and_reject_non_tchar_header_names() {
        let now = Instant::now();
        let bytes = serde_json::to_vec(&json!({
            "title": "Sub Headers",
            "duration": 60.0,
            "http_headers": {
                "User-Agent": "Mozilla/5.0 Test",
                "Accept-Language": "ja,en;q=0.9"
            },
            "url": "https://rr1---sn-test.googlevideo.com/v.mp4?expire=1700001000",
            "vcodec": "av01",
            "acodec": "opus",
            "subtitles": {
                "ja": [{
                    "ext": "vtt",
                    "url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja"
                }],
                "en": [{
                    "ext": "vtt",
                    "url": "https://www.youtube.com/api/timedtext?v=abc&lang=en",
                    "http_headers": {
                        "Accept-Language": "en-US"
                    }
                }],
                "fr": [{
                    "ext": "vtt",
                    "url": "https://www.youtube.com/api/timedtext?v=abc&lang=fr",
                    "http_headers": {
                        "Bad(Header)": "x"
                    }
                }]
            }
        }))
        .unwrap();
        let parsed = parse_ytdlp_manifest_bytes(&bytes, 1_700_000_000, now, false).unwrap();
        // `fr` は非 tchar ヘッダ名 `Bad(Header)` を含むため除外されること
        assert_eq!(parsed.manifest.subtitles.len(), 2);
        let ja = &parsed.manifest.subtitles[0];
        assert_eq!(ja.language, "ja");
        assert_eq!(
            ja.headers.get("User-Agent").map(String::as_str),
            Some("Mozilla/5.0 Test")
        );
        assert_eq!(
            ja.headers.get("Accept-Language").map(String::as_str),
            Some("ja,en;q=0.9")
        );
        let en = &parsed.manifest.subtitles[1];
        assert_eq!(en.language, "en");
        assert_eq!(
            en.headers.get("User-Agent").map(String::as_str),
            Some("Mozilla/5.0 Test")
        );
        assert_eq!(
            en.headers.get("Accept-Language").map(String::as_str),
            Some("en-US")
        );

        // ストリーム本体側も非 tchar ヘッダ名（`/` や `(` 等）を拒否すること
        let bad_stream = serde_json::to_vec(&json!({
            "title": "Bad Header",
            "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
            "http_headers": { "X/Bad": "1" }
        }))
        .unwrap();
        assert!(matches!(
            parse_ytdlp_manifest_bytes(&bad_stream, 1_700_000_000, now, false),
            Err(PrefetchError::SecurityRejected(_))
        ));
    }

    #[test]
    fn pc_01_parse_ytdlp_manifest_bytes_marks_vod_cacheable_strictly() {
        let now = Instant::now();
        let make_payload = |extra: Value| -> Vec<u8> {
            let mut obj = json!({
                "title": "Test Video",
                "duration": 120.0,
                "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
                "protocol": "https",
                "vcodec": "avc1",
                "acodec": "mp4a",
                "is_live": false,
                "live_status": "not_live"
            });
            for (k, v) in extra.as_object().unwrap() {
                obj.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            serde_json::to_vec(&obj).unwrap()
        };

        // 許可: not_live / was_live / live_status 欠落（かつ is_live == Some(false)）
        for extra in [
            json!({ "live_status": "not_live" }),
            json!({ "live_status": "was_live" }),
            json!({ "live_status": null }),
        ] {
            let parsed =
                parse_ytdlp_manifest_bytes(&make_payload(extra), 1_700_000_000, now, false)
                    .expect("valid vod");
            assert!(parsed.vod_cacheable);
            assert_eq!(parsed.manifest.is_live, Some(false));
        }

        // 罠 1: is_upcoming は現行実装で manifest.is_live = Some(false) へ畳まれるが
        // vod_cacheable は必ず false になること
        let upcoming = parse_ytdlp_manifest_bytes(
            &make_payload(json!({ "is_live": false, "live_status": "is_upcoming" })),
            1_700_000_000,
            now,
            false,
        )
        .expect("upcoming parses");
        assert_eq!(upcoming.manifest.is_live, Some(false));
        assert!(!upcoming.vod_cacheable);

        // その他非キャッシュ対象: is_live / post_live / is_live=null / duration=0 / HLS 3 条件
        for extra in [
            json!({ "is_live": true, "live_status": "is_live" }),
            json!({ "is_live": false, "live_status": "post_live" }),
            json!({ "is_live": null, "live_status": "not_live" }),
            json!({ "duration": 0.0 }),
            json!({ "duration": null }),
            json!({ "protocol": "m3u8_native" }),
            json!({ "protocol": "hls" }),
            json!({ "protocol": "", "ext": "m3u8" }),
            json!({ "protocol": "", "ext": "", "url": "https://rr1---sn-test.googlevideo.com/master.m3u8?foo=1" }),
        ] {
            let parsed =
                parse_ytdlp_manifest_bytes(&make_payload(extra), 1_700_000_000, now, false)
                    .expect("parses");
            assert!(!parsed.vod_cacheable, "should reject non-VOD manifest");
        }
        // 分離音声側が protocol 欠落 + .m3u8 URL でも非キャッシュになること
        let audio_hls = serde_json::to_vec(&json!({
            "title": "Audio HLS",
            "duration": 120.0,
            "is_live": false,
            "live_status": "not_live",
            "requested_formats": [
                {
                    "url": "https://rr1---sn-test.googlevideo.com/v.mp4",
                    "vcodec": "avc1",
                    "acodec": "none",
                    "ext": "mp4",
                    "protocol": "https"
                },
                {
                    "url": "https://rr1---sn-test.googlevideo.com/a.m3u8#frag",
                    "vcodec": "none",
                    "acodec": "mp4a",
                    "ext": "",
                    "protocol": ""
                }
            ]
        }))
        .unwrap();
        let parsed_audio_hls =
            parse_ytdlp_manifest_bytes(&audio_hls, 1_700_000_000, now, false).expect("parses");
        assert!(!parsed_audio_hls.vod_cacheable);
    }

    #[tokio::test]
    async fn pc_02_shared_cache_promotes_ready_without_respawning_resolver_and_separates_keys() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};

        let cache = Arc::new(ManifestCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let hook: PrefetchResolverHook = {
            let calls = Arc::clone(&calls);
            Arc::new(move |key, _timeout_ms| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, AtomOrd::SeqCst);
                    let mut entry = make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        Instant::now() + Duration::from_secs(600),
                    );
                    if key.video_id == "VID_LIVE" {
                        entry.vod_cacheable = false;
                        entry.manifest.is_live = Some(true);
                    }
                    Ok(entry)
                })
            })
        };

        let producer = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::clone(&cache),
        );
        let mut prod_rx = producer.subscribe_status().unwrap();
        producer.sync_queue_head(true, Some("VID_VOD"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while *prod_rx.borrow() != PrefetchStatus::Ready("VID_VOD".to_string()) {
                prod_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(AtomOrd::SeqCst), 1);

        // 別コントローラ（共有キャッシュ）は yt-dlp 再起動なしで Ready へ昇格する
        let consumer = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::clone(&cache),
        );
        let cons_rx = consumer.subscribe_status().unwrap();
        consumer.sync_queue_head(true, Some("VID_VOD"), None);
        assert_eq!(
            *cons_rx.borrow(),
            PrefetchStatus::Ready("VID_VOD".to_string())
        );
        assert_eq!(calls.load(AtomOrd::SeqCst), 1);

        // 空スロットまたは別キー破棄後の take_or_await_for_load も共有キャッシュからヒットする
        let consumer_empty = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::clone(&cache),
        );
        let base_key = PrefetchKey {
            video_id: "VID_VOD".to_string(),
            ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };
        assert!(consumer_empty
            .take_or_await_for_load(&base_key)
            .await
            .is_some());

        // 画質変更キーは分離されてキャッシュミスし、resolver が起動される
        let mut alt_fmt_key = base_key.clone();
        alt_fmt_key.ytdl_format = "bv*[height<=720]+ba/b".to_string();
        assert!(consumer_empty
            .take_or_await_for_load(&alt_fmt_key)
            .await
            .is_none());

        // 非 VOD (vod_cacheable == false) は共有キャッシュへ格納されない
        producer.sync_queue_head(true, Some("VID_LIVE"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while *prod_rx.borrow() != PrefetchStatus::Ready("VID_LIVE".to_string()) {
                prod_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(AtomOrd::SeqCst), 2);
        // 別コントローラで Ready 昇格済みのエントリも、他インスタンスからの evict_cached_video で失効する
        let ready_peer = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(Arc::clone(&hook)),
            Arc::clone(&cache),
        );
        let peer_rx = ready_peer.subscribe_status().unwrap();
        ready_peer.sync_queue_head(true, Some("VID_VOD"), None);
        assert_eq!(
            *peer_rx.borrow(),
            PrefetchStatus::Ready("VID_VOD".to_string())
        );
        assert_eq!(calls.load(AtomOrd::SeqCst), 2);
        producer.evict_cached_video("VID_VOD");
        assert!(ready_peer.take_or_await_for_load(&base_key).await.is_none());
        // Evict 後は同キーの sync_queue_head で再解決が走る（失効済み Ready を温存しない）
        ready_peer.sync_queue_head(true, Some("VID_VOD"), None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(AtomOrd::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pc_03_stale_inflight_completion_does_not_populate_shared_cache() {
        let cache = Arc::new(ManifestCache::default());
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hook: PrefetchResolverHook = {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Arc::new(move |key, _timeout_ms| {
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    started.notify_waiters();
                    release.notified().await;
                    Ok(make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{}", key.video_id),
                        Instant::now() + Duration::from_secs(600),
                    ))
                })
            })
        };

        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(hook),
            Arc::clone(&cache),
        );
        ctrl.sync_queue_head(true, Some("VID_STALE"), None);
        started.notified().await;
        ctrl.cancel_all();
        release.notify_waiters();
        tokio::task::yield_now().await;
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn pc_04_deno_path_and_managed_install_separate_prefetch_key_and_invalidate_cache() {
        let dir = tempfile::tempdir().unwrap();
        let managed_bin = dir.path().join("managed_bin");
        std::fs::create_dir_all(&managed_bin).unwrap();
        let deno_setting_a = dir
            .path()
            .join(crate::yt::executable_file_name("deno_setting_a"));
        let deno_setting_b = dir
            .path()
            .join(crate::yt::executable_file_name("deno_setting_b"));
        let managed_deno = managed_bin.join(crate::yt::executable_file_name("deno"));

        let db = Db::connect_in_memory().unwrap();
        let resolver = YtDlpResolver::new(None).with_managed_bin_dir(Some(managed_bin));
        let seen: Arc<Mutex<Vec<PrefetchKey>>> = Arc::new(Mutex::new(Vec::new()));
        let hook: PrefetchResolverHook = {
            let seen = Arc::clone(&seen);
            Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let vid = key.video_id.clone();
                    seen.lock().unwrap().push(key);
                    Ok(make_test_manifest(
                        &format!("https://rr1---sn-test.googlevideo.com/{vid}"),
                        Instant::now() + Duration::from_secs(600),
                    ))
                })
            })
        };
        let cache = Arc::new(ManifestCache::default());
        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            Some(PrefetchContext {
                db: db.clone(),
                ytdlp_resolver: resolver,
            }),
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            Some(hook),
            Arc::clone(&cache),
        );

        let status_rx = ctrl.subscribe_status().unwrap();
        async fn wait_ready_with_seen_len(
            seen: &Arc<Mutex<Vec<PrefetchKey>>>,
            status_rx: &watch::Receiver<PrefetchStatus>,
            expected: usize,
        ) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let done = seen.lock().unwrap().len() >= expected
                        && *status_rx.borrow() == PrefetchStatus::Ready("VID_DENO".to_string());
                    if done {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }

        // 1. 初期状態（deno.path 未設定・管理下 deno なし）は js_runtime_deno=None で解決される
        ctrl.sync_queue_head(true, Some("VID_DENO"), None);
        wait_ready_with_seen_len(&seen, &status_rx, 1).await;
        assert_eq!(seen.lock().unwrap()[0].js_runtime_deno, None);

        // 2. deno.path 設定後は旧キャッシュと分離され、新しい js_runtime_deno で再解決される
        db.setting_set(
            crate::yt::SETTING_DENO_PATH,
            &deno_setting_a.display().to_string(),
        )
        .unwrap();
        ctrl.sync_queue_head(true, Some("VID_DENO"), None);
        wait_ready_with_seen_len(&seen, &status_rx, 2).await;
        let key_a = seen.lock().unwrap()[1].clone();
        assert_eq!(key_a.js_runtime_deno, Some(deno_setting_a.clone()));

        // 3. deno.path を別パスへ変更すると再びキャッシュ分離され再解決される
        db.setting_set(
            crate::yt::SETTING_DENO_PATH,
            &deno_setting_b.display().to_string(),
        )
        .unwrap();
        ctrl.sync_queue_head(true, Some("VID_DENO"), None);
        wait_ready_with_seen_len(&seen, &status_rx, 3).await;
        assert_eq!(
            seen.lock().unwrap()[2].js_runtime_deno,
            Some(deno_setting_b.clone())
        );

        // 4. deno.path クリア後に管理下 deno を配置して再評価すると管理下 deno パスで解決される
        db.setting_set(crate::yt::SETTING_DENO_PATH, "").unwrap();
        std::fs::write(&managed_deno, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&managed_deno, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        ctrl.sync_queue_head(true, Some("VID_DENO"), None);
        wait_ready_with_seen_len(&seen, &status_rx, 4).await;
        assert_eq!(
            seen.lock().unwrap()[3].js_runtime_deno,
            Some(managed_deno.clone())
        );

        // 5. 共有キャッシュ上のキー分離: 旧 deno_setting_a と未解決パスは別エントリとして扱われる
        let mut key_missing = key_a.clone();
        key_missing.js_runtime_deno = Some(dir.path().join("other_deno.exe"));
        assert!(ctrl.get_cached_manifest(&key_a).is_some());
        assert!(ctrl.get_cached_manifest(&key_missing).is_none());
    }

    #[test]
    fn build_load_manifest_command_raw_matches_legacy_json() {
        let mut headers = BTreeMap::new();
        headers.insert("User-Agent".to_string(), "Mozilla/5.0".to_string());
        let manifest = IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: "https://rr1---sn-a.googlevideo.com/v".to_string(),
                headers: headers.clone(),
                ext: "mp4".to_string(),
                protocol: "https".to_string(),
                codec: "av01".to_string(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60.0),
            },
            audio: Some(IpcManifestStreamSource {
                url: "https://rr2---sn-b.googlevideo.com/a".to_string(),
                headers,
                ext: "webm".to_string(),
                protocol: "https".to_string(),
                codec: "opus".to_string(),
                width: None,
                height: None,
                fps: None,
            }),
            duration_seconds: Some(123.5),
            is_live: Some(false),
            subtitles: vec![IpcManifestSubtitleSource {
                url: "https://example.com/sub.vtt".to_string(),
                language: "ja".to_string(),
                extension: "vtt".to_string(),
                automatic: false,
                headers: BTreeMap::new(),
            }],
            title: "タイトル\"改行\nテスト".to_string(),
            source_url: None,
        };
        let fallback_url = "https://www.youtube.com/watch?v=rawtest";
        let raw = build_load_manifest_command_raw(&manifest, 15.5, Some(fallback_url)).unwrap();
        let mut expected_payload = manifest.clone();
        expected_payload.source_url = Some(fallback_url.to_string());
        let expected_value = Value::Array(vec![
            json!("load-manifest"),
            serde_json::to_value(&expected_payload).unwrap(),
            json!("replace"),
            json!({ "start": "15.5" }),
        ]);
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), expected_value);
        // serde_json::to_value 経由の BTreeMap キー整列を挟まない点を含め、直接直列化と完全一致すること
        let expected_direct = format!(
            r#"["load-manifest",{},"replace",{{"start":"15.5"}}]"#,
            serde_json::to_string(&expected_payload).unwrap()
        );
        assert_eq!(raw, expected_direct);
    }

    #[tokio::test]
    async fn prewarm_manifest_dns_resolves_two_hosts_concurrently() {
        let make_manifest = |video_url: &str, audio_url: &str| IpcManifestPayload {
            video: IpcManifestStreamSource {
                url: video_url.to_string(),
                headers: BTreeMap::new(),
                ext: String::new(),
                protocol: String::new(),
                codec: String::new(),
                width: None,
                height: None,
                fps: None,
            },
            audio: Some(IpcManifestStreamSource {
                url: audio_url.to_string(),
                headers: BTreeMap::new(),
                ext: String::new(),
                protocol: String::new(),
                codec: String::new(),
                width: None,
                height: None,
                fps: None,
            }),
            duration_seconds: Some(60.0),
            is_live: Some(false),
            subtitles: Vec::new(),
            title: "DNS Parallel".to_string(),
            source_url: None,
        };

        let same_host = make_manifest(
            "https://rr1---sn-a.googlevideo.com/v",
            "https://RR1---SN-A.GOOGLEVIDEO.COM/a",
        );
        assert_eq!(
            collect_manifest_dns_hosts(&same_host),
            [Some("rr1---sn-a.googlevideo.com".to_string()), None]
        );

        let two_hosts = make_manifest(
            "https://rr1---sn-a.googlevideo.com/v",
            "https://rr2---sn-b.googlevideo.com/a",
        );
        let hosts = collect_manifest_dns_hosts(&two_hosts);
        assert_eq!(
            hosts,
            [
                Some("rr1---sn-a.googlevideo.com".to_string()),
                Some("rr2---sn-b.googlevideo.com".to_string()),
            ]
        );

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let arrived = tokio::time::timeout(
            Duration::from_secs(1),
            prewarm_hosts_with(hosts, |host| {
                let barrier = Arc::clone(&barrier);
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(host);
                    barrier.wait().await;
                }
            }),
        )
        .await;
        assert!(arrived.is_ok(), "2 ホストの DNS 解決が並列実行されること");
        let mut resolved = seen.lock().unwrap().clone();
        resolved.sort();
        assert_eq!(
            resolved,
            vec![
                "rr1---sn-a.googlevideo.com".to_string(),
                "rr2---sn-b.googlevideo.com".to_string(),
            ]
        );
    }

    /// CR-02: 極端に大きい `expire` でも TTL を `MANIFEST_CACHE_MAX_TTL`（45 分）でクランプし、
    /// `parse_ytdlp_manifest_bytes` でパニックせず上限 TTL のマニフェストを返す。
    #[test]
    fn cr02_compute_prefetch_ttl_clamps_extreme_expire() {
        let now_unix = 1_700_000_000;
        let max_ttl = MANIFEST_CACHE_MAX_TTL;
        let video_max = format!("https://rr1---sn-a.googlevideo.com/v?expire={}", u64::MAX);
        assert_eq!(compute_prefetch_ttl(&video_max, None, now_unix), max_ttl);

        let video_day = format!(
            "https://rr1---sn-a.googlevideo.com/v?expire={}",
            now_unix + 86_400
        );
        assert_eq!(compute_prefetch_ttl(&video_day, None, now_unix), max_ttl);

        // 片方が極端値でももう片方が短ければ短い方を採用する
        assert_eq!(
            compute_prefetch_ttl(
                &video_max,
                Some("https://rr2---sn-b.googlevideo.com/a?expire=1700001000"),
                now_unix,
            ),
            Duration::from_secs(700)
        );

        let now_instant = Instant::now();
        let bytes = sample_ytdlp_json(&video_max, None);
        let parsed = parse_ytdlp_manifest_bytes(&bytes, now_unix, now_instant, false)
            .expect("極端 expire でもオーバーフローせずクランプされること");
        assert_eq!(parsed.expires_at, now_instant + max_ttl);
    }

    /// CR-02: `take_or_await_for_load` の待機中に送信側が未送出のままドロップされても、
    /// 同一キーの場合のみスロットを `Empty` / `Idle` へ戻し、別キーへ置換済みのスロットは保護する。
    #[tokio::test]
    async fn cr02_take_or_await_for_load_clears_same_key_on_sender_drop() {
        let ctrl = PrefetchController::new(
            PlayerBackend::YtbPlayer,
            None,
            DEFAULT_YTDL_FORMAT.to_string(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            None,
            None,
            Arc::new(ManifestCache::default()),
        );
        let mut status_rx = ctrl.subscribe_status().unwrap();
        let key = PrefetchKey {
            video_id: "VID_CR02_SAME".to_string(),
            ytdl_format: DEFAULT_YTDL_FORMAT.to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        };

        let (tx, rx) = watch::channel::<PrefetchWatchValue>(None);
        {
            let mut slot = ctrl.slot.lock().unwrap();
            *slot = PrefetchSlot::InFlight {
                key: key.clone(),
                abort_guard: PrefetchAbortGuard(None),
                rx,
                coalescing: false,
            };
            let _ = ctrl
                .status_tx
                .send(PrefetchStatus::InFlight(key.video_id.clone()));
        }

        let waiter = {
            let ctrl = Arc::clone(&ctrl);
            let key = key.clone();
            tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
        };
        for _ in 0..64 {
            let is_coalescing = matches!(
                &*ctrl.slot.lock().unwrap(),
                PrefetchSlot::InFlight {
                    coalescing: true,
                    ..
                }
            );
            if is_coalescing {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            &*ctrl.slot.lock().unwrap(),
            PrefetchSlot::InFlight {
                coalescing: true,
                ..
            }
        ));

        let gen_before = ctrl.gen.load(Ordering::SeqCst);
        drop(tx);
        assert!(waiter.await.unwrap().is_none());
        assert!(matches!(*ctrl.slot.lock().unwrap(), PrefetchSlot::Empty));
        assert!(ctrl.gen.load(Ordering::SeqCst) > gen_before);
        assert_eq!(*status_rx.borrow_and_update(), PrefetchStatus::Idle);

        // 別キーへ差し替わった後の旧送信側ドロップでは新キーのスロットを消さない
        let other_key = PrefetchKey {
            video_id: "VID_CR02_OTHER".to_string(),
            ..key.clone()
        };
        let (stale_tx, stale_rx) = watch::channel::<PrefetchWatchValue>(None);
        let (_other_tx, other_rx) = watch::channel::<PrefetchWatchValue>(None);
        {
            let mut slot = ctrl.slot.lock().unwrap();
            *slot = PrefetchSlot::InFlight {
                key: key.clone(),
                abort_guard: PrefetchAbortGuard(None),
                rx: stale_rx,
                coalescing: false,
            };
        }
        let stale_waiter = {
            let ctrl = Arc::clone(&ctrl);
            let key = key.clone();
            tokio::spawn(async move { ctrl.take_or_await_for_load(&key).await })
        };
        for _ in 0..64 {
            let is_coalescing = matches!(
                &*ctrl.slot.lock().unwrap(),
                PrefetchSlot::InFlight {
                    coalescing: true,
                    ..
                }
            );
            if is_coalescing {
                break;
            }
            tokio::task::yield_now().await;
        }
        {
            let mut slot = ctrl.slot.lock().unwrap();
            *slot = PrefetchSlot::InFlight {
                key: other_key.clone(),
                abort_guard: PrefetchAbortGuard(None),
                rx: other_rx,
                coalescing: false,
            };
        }
        drop(stale_tx);
        assert!(stale_waiter.await.unwrap().is_none());
        assert!(matches!(
            &*ctrl.slot.lock().unwrap(),
            PrefetchSlot::InFlight { key, .. } if key == &other_key
        ));
    }
}
