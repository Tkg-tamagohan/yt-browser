//! ホバー投機的先読み調停器（CORE-POST-04 / Issue #493 項目 2）。
//!
//! 動画行ホバーから 300ms の単発デバウンス後に、`PlayerBackend::YtbPlayer` のときだけ
//! 同時実行上限 1 で VOD マニフェストを事前解決し、プロセス内共有 `ManifestCache` へ格納する。
//! バックグラウンドの定期ポーリングや掃除タイマーは一切起動せず（M5 == 0.0 回/分維持）、
//! HTTP 429 検知時はクールダウン期間中の投機的先読みを全面抑止する。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::controller::PrefetchAbortGuard;
use super::dns::resolve_manifest_for_prefetch;
use super::{PrefetchError, PrefetchResolverHook};
use crate::db::Db;
use crate::mpv::manifest_cache::{ManifestCache, PrefetchKey};
use crate::mpv::{
    effective_po_token_for_video, network_timeout_ms, player_backend,
    should_skip_prefetch_for_video, PlayerBackend, DEFAULT_YTDL_FORMAT,
    SETTING_MPV_NETWORK_TIMEOUT_MS, SETTING_PLAYER_BACKEND,
};
use crate::yt::{po_token_setting, resolve_launch_format, YtDlpResolver, SETTING_QUALITY_FORMAT};

/// ホバー開始から先読み `yt-dlp` 起動までの単発デバウンス時間（仕様帯: 250〜350 ms）。
pub(crate) const HOVER_PREFETCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// HTTP 429 検知後の全ホバー先読みクールダウン時間。
pub(crate) const HOVER_PREFETCH_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(120);
/// 非 429 失敗・非 VOD（ライブ／予定／HLS）動画の同一動画再試行抑止時間。
pub(crate) const HOVER_PREFETCH_FAILURE_BACKOFF: Duration = Duration::from_secs(60);
/// `failed_videos` バックオフ表の上限件数（有界メモリ）。
const HOVER_PREFETCH_FAILURE_CACHE_CAP: usize = 32;

struct PendingDebounce {
    video_id: String,
    abort_guard: PrefetchAbortGuard,
}

struct ActiveResolve {
    key: PrefetchKey,
    abort_guard: PrefetchAbortGuard,
}

struct HoverPrefetchState {
    debounce_gen: u64,
    resolve_gen: u64,
    pending_debounce: Option<PendingDebounce>,
    active_resolve: Option<ActiveResolve>,
    cooldown_until: Option<Instant>,
    failed_videos: Vec<(String, Instant)>,
}

impl HoverPrefetchState {
    fn new() -> Self {
        Self {
            debounce_gen: 0,
            resolve_gen: 0,
            pending_debounce: None,
            active_resolve: None,
            cooldown_until: None,
            failed_videos: Vec::new(),
        }
    }

    fn is_in_cooldown(&mut self, now: Instant) -> bool {
        match self.cooldown_until {
            Some(until) if now < until => true,
            Some(_) => {
                self.cooldown_until = None;
                false
            }
            None => false,
        }
    }

    fn is_in_failure_backoff(&mut self, video_id: &str, now: Instant) -> bool {
        self.failed_videos.retain(|(_, until)| now < *until);
        self.failed_videos.iter().any(|(vid, _)| vid == video_id)
    }

    fn record_failure_backoff(&mut self, video_id: String, now: Instant, backoff: Duration) {
        self.failed_videos
            .retain(|(vid, until)| now < *until && vid != &video_id);
        while self.failed_videos.len() >= HOVER_PREFETCH_FAILURE_CACHE_CAP {
            self.failed_videos.remove(0);
        }
        if let Some(until) = now.checked_add(backoff) {
            self.failed_videos.push((video_id, until));
        }
    }
}

struct ResolvedHoverTarget {
    key: PrefetchKey,
    timeout_ms: u64,
}

fn resolve_hover_target_sync(
    db: &Db,
    ytdlp_resolver: &YtDlpResolver,
    video_id: &str,
) -> Option<ResolvedHoverTarget> {
    let backend = player_backend(db.setting_get(SETTING_PLAYER_BACKEND).ok().flatten());
    if backend != PlayerBackend::YtbPlayer {
        return None;
    }
    let global_fmt = db.setting_get(SETTING_QUALITY_FORMAT).ok().flatten();
    let ytdl_format =
        resolve_launch_format(None, global_fmt).unwrap_or_else(|| DEFAULT_YTDL_FORMAT.to_string());
    let po_token = effective_po_token_for_video(video_id, po_token_setting(db).as_deref());
    let timeout_ms = network_timeout_ms(
        db.setting_get(SETTING_MPV_NETWORK_TIMEOUT_MS)
            .ok()
            .flatten(),
    );
    let ytdlp_program = ytdlp_resolver
        .resolve_sync(db)
        .unwrap_or_else(|| "yt-dlp".to_string());
    let js_runtime_deno = ytdlp_resolver.js_runtime_deno_sync(db);
    Some(ResolvedHoverTarget {
        key: PrefetchKey {
            video_id: video_id.to_string(),
            ytdl_format,
            po_token,
            ytdlp_program,
            js_runtime_deno,
        },
        timeout_ms,
    })
}

/// ホバー起点の投機的マニフェスト先読みを調停するコントローラ。
pub(crate) struct HoverPrefetchController {
    db: Db,
    ytdlp_resolver: YtDlpResolver,
    manifest_cache: Arc<ManifestCache>,
    resolver_override: Option<PrefetchResolverHook>,
    debounce: Duration,
    rate_limit_cooldown: Duration,
    failure_backoff: Duration,
    state: Mutex<HoverPrefetchState>,
}

impl HoverPrefetchController {
    pub(crate) fn new(
        db: Db,
        ytdlp_resolver: YtDlpResolver,
        manifest_cache: Arc<ManifestCache>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            ytdlp_resolver,
            manifest_cache,
            resolver_override: None,
            debounce: HOVER_PREFETCH_DEBOUNCE,
            rate_limit_cooldown: HOVER_PREFETCH_RATE_LIMIT_COOLDOWN,
            failure_backoff: HOVER_PREFETCH_FAILURE_BACKOFF,
            state: Mutex::new(HoverPrefetchState::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        db: Db,
        ytdlp_resolver: YtDlpResolver,
        manifest_cache: Arc<ManifestCache>,
        resolver_override: PrefetchResolverHook,
        debounce: Duration,
        rate_limit_cooldown: Duration,
        failure_backoff: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            ytdlp_resolver,
            manifest_cache,
            resolver_override: Some(resolver_override),
            debounce,
            rate_limit_cooldown,
            failure_backoff,
            state: Mutex::new(HoverPrefetchState::new()),
        })
    }

    /// 動画行へのホバー進入を通知する。UI スレッドからは DB / PATH 解決を行わず、
    /// 適格判定・クールダウン判定のみ同期で済ませて単発デバウンスを予約する。
    pub(crate) fn on_hover_enter(self: &Arc<Self>, video_id: &str, rt: &tokio::runtime::Handle) {
        let vid = video_id.trim();
        if vid.is_empty()
            || should_skip_prefetch_for_video(vid)
            || crate::model::MediaId::parse(vid).is_none()
        {
            return;
        }
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_in_cooldown(now) || st.is_in_failure_backoff(vid, now) {
            return;
        }
        if matches!(&st.pending_debounce, Some(p) if p.video_id == vid) {
            return;
        }
        st.debounce_gen = st.debounce_gen.wrapping_add(1);
        let my_debounce_gen = st.debounce_gen;
        // 既存の未発火デバウンスは Drop で即座に abort される。
        st.pending_debounce = None;

        let weak = Arc::downgrade(self);
        let vid_owned = vid.to_string();
        let rt_clone = rt.clone();
        let debounce = self.debounce;
        let handle = rt.spawn(async move {
            tokio::time::sleep(debounce).await;
            let Some(ctrl) = weak.upgrade() else {
                return;
            };
            let (db, resolver, vid_for_blocking) = {
                let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.debounce_gen != my_debounce_gen {
                    return;
                }
                if let Some(mut pending) = st.pending_debounce.take() {
                    pending.abort_guard.disarm();
                }
                let now = Instant::now();
                if st.is_in_cooldown(now) || st.is_in_failure_backoff(&vid_owned, now) {
                    return;
                }
                (
                    ctrl.db.clone(),
                    ctrl.ytdlp_resolver.clone(),
                    vid_owned.clone(),
                )
            };

            let target = rt_clone
                .spawn_blocking(move || {
                    resolve_hover_target_sync(&db, &resolver, &vid_for_blocking)
                })
                .await
                .ok()
                .flatten();
            let Some(target) = target else {
                return;
            };

            let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.debounce_gen != my_debounce_gen {
                return;
            }
            let now = Instant::now();
            if st.is_in_cooldown(now) || st.is_in_failure_backoff(&target.key.video_id, now) {
                return;
            }
            if ctrl.manifest_cache.get_at(&target.key, now).is_some() {
                return;
            }
            if matches!(&st.active_resolve, Some(active) if active.key == target.key) {
                return;
            }

            // 同時実行上限 1 を厳守するため、別動画の進行中解決があれば即座に abort（kill_on_drop）する。
            st.resolve_gen = st.resolve_gen.wrapping_add(1);
            let my_resolve_gen = st.resolve_gen;
            st.active_resolve = None;

            let weak_resolve = Arc::downgrade(&ctrl);
            let key_for_task = target.key.clone();
            let hook = ctrl.resolver_override.clone();
            let timeout_ms = target.timeout_ms;
            let resolve_handle = rt_clone.spawn(async move {
                let result = match hook {
                    Some(hook) => hook(key_for_task.clone(), timeout_ms).await,
                    None => resolve_manifest_for_prefetch(key_for_task.clone(), timeout_ms).await,
                };
                let Some(ctrl) = weak_resolve.upgrade() else {
                    return;
                };
                let is_current = {
                    let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.resolve_gen != my_resolve_gen {
                        false
                    } else {
                        if let Some(mut active) = st.active_resolve.take() {
                            active.abort_guard.disarm();
                        }
                        true
                    }
                };
                if !is_current {
                    return;
                }
                let now_done = Instant::now();
                match result {
                    Ok(prefetched) => {
                        let inserted = ctrl.manifest_cache.insert_at(
                            key_for_task.clone(),
                            Arc::new(prefetched),
                            now_done,
                        );
                        if !inserted {
                            // ライブ・予定配信・HLS・期限切れ等は短時間抑止して再実行スパムを防ぐ。
                            let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.record_failure_backoff(
                                key_for_task.video_id,
                                now_done,
                                ctrl.failure_backoff,
                            );
                        }
                    }
                    Err(PrefetchError::RateLimited) => {
                        tracing::warn!(
                            video_id = %key_for_task.video_id,
                            cooldown_secs = ctrl.rate_limit_cooldown.as_secs(),
                            "ホバー投機的先読みで HTTP 429 を検知したためクールダウンを開始します"
                        );
                        let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.cooldown_until = now_done.checked_add(ctrl.rate_limit_cooldown);
                        st.debounce_gen = st.debounce_gen.wrapping_add(1);
                        st.pending_debounce = None;
                    }
                    Err(PrefetchError::Cancelled) => {}
                    Err(err) => {
                        tracing::debug!(
                            video_id = %key_for_task.video_id,
                            error = ?err,
                            "ホバー投機的先読みに失敗（再生時は通常 loadfile へフォールバック）"
                        );
                        let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.record_failure_backoff(
                            key_for_task.video_id,
                            now_done,
                            ctrl.failure_backoff,
                        );
                    }
                }
            });

            st.active_resolve = Some(ActiveResolve {
                key: target.key,
                abort_guard: PrefetchAbortGuard::new(resolve_handle.abort_handle()),
            });
        });

        st.pending_debounce = Some(PendingDebounce {
            video_id: vid.to_string(),
            abort_guard: PrefetchAbortGuard::new(handle.abort_handle()),
        });
    }

    /// 動画行からのホバー離脱を通知する。未発火デバウンス中なら即座にキャンセルする。
    pub(crate) fn on_hover_leave(&self, video_id: &str) {
        let vid = video_id.trim();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&st.pending_debounce, Some(p) if p.video_id == vid) {
            st.debounce_gen = st.debounce_gen.wrapping_add(1);
            st.pending_debounce = None;
        }
    }

    /// 再生開始直前に呼ばれ、対象動画のデバウンス・進行中先読みがあれば重複起動を避けるため中断する。
    pub(crate) fn cancel_for_play(&self, video_id: &str) {
        let vid = video_id.trim();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&st.pending_debounce, Some(p) if p.video_id == vid) {
            st.debounce_gen = st.debounce_gen.wrapping_add(1);
            st.pending_debounce = None;
        }
        if matches!(&st.active_resolve, Some(a) if a.key.video_id == vid) {
            st.resolve_gen = st.resolve_gen.wrapping_add(1);
            st.active_resolve = None;
        }
    }

    /// 設定変更やアプリ終了時に未発火デバウンス・進行中先読みをすべて即時中断する。
    pub(crate) fn cancel_all(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.pending_debounce.is_some() {
            st.debounce_gen = st.debounce_gen.wrapping_add(1);
            st.pending_debounce = None;
        }
        if st.active_resolve.is_some() {
            st.resolve_gen = st.resolve_gen.wrapping_add(1);
            st.active_resolve = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_in_cooldown_for_test(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.is_in_cooldown(Instant::now())
    }
}
