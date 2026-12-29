use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use tokio::sync::watch;

use super::dns::resolve_manifest_for_prefetch;
use super::{
    EffectiveYtdlParams, PrefetchContext, PrefetchError, PrefetchResolverHook, PrefetchStatus,
};
use crate::mpv::manifest_cache::{ManifestCache, PrefetchKey, PrefetchedManifest};
use crate::mpv::{
    network_timeout_ms, PlayerBackend, DEFAULT_YTDL_FORMAT, SETTING_MPV_NETWORK_TIMEOUT_MS,
};
use crate::yt::{po_token_setting, resolve_launch_format, SETTING_QUALITY_FORMAT};

/// 先読みタスクの Drop 時即時キャンセルを保証する RAII ガード。
/// 起動されたタスク内の `tokio::process::Command` は `kill_on_drop(true)` のため、
/// ガードが破棄されると子プロセスも即座に終了する。
pub(crate) struct PrefetchAbortGuard(pub(super) Option<tokio::task::AbortHandle>);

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

/// プレイヤーインスタンス単位の `load-manifest` 先読み調停器。
/// バックグラウンド先読みタスクは `Weak<PrefetchController>` のみを保持し、
/// `Arc<MpvPlayer>` 強参照サイクルを作らない。
pub(crate) struct PrefetchController {
    backend: PlayerBackend,
    pub(super) slot: Mutex<PrefetchSlot>,
    pub(super) gen: AtomicU64,
    pub(super) status_tx: watch::Sender<PrefetchStatus>,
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

    pub(crate) fn insert_cached_manifest(
        &self,
        key: PrefetchKey,
        entry: Arc<PrefetchedManifest>,
    ) -> bool {
        if self.backend != PlayerBackend::YtbPlayer {
            return false;
        }
        self.manifest_cache.insert_at(key, entry, Instant::now())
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

    /// 実行時コンテキストから yt-dlp 実行ファイルパスを同期解決する。
    /// コンテキスト未接続の経路（`None`）と、解決結果が未検出（`Some(None)`）を区別する。
    pub(crate) fn resolve_ytdlp_path_sync(&self) -> Option<Option<String>> {
        self.ctx
            .as_ref()
            .map(|ctx| ctx.ytdlp_resolver.resolve_sync(&ctx.db))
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
        let Some(head_vid) = head_video_id.filter(|vid| {
            !crate::mpv::should_skip_prefetch_for_video(vid)
                && (!vid.starts_with("tw:") || crate::model::MediaId::parse(vid).is_some())
        }) else {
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
        let po_token =
            crate::mpv::effective_po_token_for_video(head_vid, params.po_token.as_deref());
        let desired_key = PrefetchKey {
            video_id: head_vid.to_string(),
            ytdl_format: params.ytdl_format,
            po_token,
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
