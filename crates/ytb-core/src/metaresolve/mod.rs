//! メタの遅延解決基盤（FR-53・FR-56・FR-57・FR-85、仕様決定 CD・CG・CH・DJ、
//! 設計書 §4.18）。
//!
//! RSS・バックフィル・ライブラリ登録で欠けた `videos` の投稿日時（`published_at`）・
//! 種別（`kind`）・説明文（`description`）を、InnerTube `player` 応答で後から
//! 埋める常駐ワーカー。`video_meta_resolve` と同じ `player` 経路を使い、
//! 投稿日時・放送状態・再生状態・説明文を 1 応答から取る（仕様決定 CD・CG の
//! 共用方針。説明文の遅延保存は FR-85・仕様決定 DJ で追加）。kind の試行失敗は
//! 定期的に再試行する（仕様決定 CH）。処理量はバッチ件数と巡回間隔で上限化する（CD）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::db::{Db, DbError, MetaResolveTarget, ResolveMetaParams};
use crate::innertube::{is_transient_or_blocked_playability, InnerTube, InnerTubeError};
use crate::model::{classify_broadcast_meta, classify_kind, FeedNewItems};
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::util::shorts_cache::{ShortsProbeCache, ShortsProbeStatus, SHORTS_PROBE_CONCURRENCY};
use crate::util::{lock, ShutdownToken};
use crate::ytapi::{QuotaBucket, YtApi, VIDEOS_BATCH_MAX};

/// 未解決残余や DB 一時失敗時の再巡回間隔。フィードの新着投入時には `wake_now` で即時起こされる。
const TICK: Duration = Duration::from_secs(60);
/// PC サスペンド復帰対策の最大スリープ上限（Phase 2A / Issue #239: 15 分）。
pub(crate) const MAX_SLEEP: Duration = Duration::from_secs(15 * 60);
/// 1 サイクルで処理する未解決行数の上限（仕様決定 CD の処理量の上限化）。
const BATCH_MAX: usize = 20;
/// 1 サイクルで再確認するアクティブ放送行数の上限（FR-96、仕様決定 EB）。
const REFRESH_BATCH_MAX: usize = 10;
/// 手動「今すぐ更新」に伴う強制再確認のグローバルクールダウン（FR-96）。
const MANUAL_COOLDOWN: Duration = Duration::from_secs(60);
/// 1 サイクル内の連続通信失敗によるサーキットブレーカー閾値（FR-96）。
const CONSECUTIVE_FAIL_BREAKER: u32 = 3;
/// `live` 行に対する連続 `LOGIN_REQUIRED` / `ERROR` による個別解除閾値（FR-96）。
const BLOCKED_LIVE_THRESHOLD: u32 = 6;
/// Data API `videos.list` HTTP 200 応答での `live` / `upcoming` 連続欠落解除閾値（FR-98、ガード 3）。
const YTAPI_MISSING_BROADCAST_THRESHOLD: u32 = 3;
/// HTTP 429 検知時の指数バックオフ秒数（5 分 → 10 分 → 15 分上限、FR-96）。
const RATE_LIMIT_STEPS_SECS: &[u64] = &[300, 600, 900];
/// DB から一度に取る候補数。起動内失敗上限 `FAIL_MAX` に達した行を
/// 飛ばしてもバッチが埋まるよう多めに取る。
const CANDIDATES: usize = BATCH_MAX * 5;
/// 1 起動内で同一行が連続失敗する上限。超えた行はその起動中は再試行
/// しない（DB 上は失敗（2）のまま残り、次回起動で再び対象になる。
/// 恒久に失敗し続ける行が選出順を占有しないための抑止）。
const FAIL_MAX: u32 = 5;
/// 行ごとの処理間隔。直列に捌きつつリクエスト流量を抑える。
const ITEM_SPACING: Duration = Duration::from_millis(200);
/// shorts 判定 1 件の上限時間（feed の detect_shorts と同値、仕様決定 V）。
const SHORTS_TIMEOUT: Duration = Duration::from_secs(8);
/// shorts 判定の URL 先頭（video_id を後置）。
const SHORTS_URL: &str = "https://www.youtube.com/shorts/";

/// `videos_apply_broadcast_refresh_batch` へ渡す 1 行分の更新タプル。
type BroadcastRefreshRow<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<i64>);

/// `videos.kind_state` の値（仕様決定 CG・CH）。
/// 0=未確定（スキーマ既定、コードでは参照しない）/ 1=確定 / 2=直近の試行が失敗。
pub const KIND_RESOLVED: i64 = 1;
pub const KIND_FAILED: i64 = 2;

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Error)]
enum ResolveError {
    #[error("InnerTube メタ取得に失敗: {0}")]
    Tube(#[from] InnerTubeError),
    #[error("InnerTube が一時制限・ボット判定応答を返した")]
    TransientBlocked,
    #[error("DB 更新に失敗: {0}")]
    Db(#[from] DbError),
    #[error("shorts 判定リクエストに失敗: {0}")]
    Shorts(reqwest::Error),
    #[error("shorts 判定が一時失敗応答を返した: HTTP {0}")]
    ShortsStatus(reqwest::StatusCode),
}

impl ResolveError {
    fn is_rate_limited(&self) -> bool {
        matches!(self, ResolveError::Tube(te) if te.is_rate_limited())
            || matches!(
                self,
                ResolveError::ShortsStatus(s) if *s == reqwest::StatusCode::TOO_MANY_REQUESTS
            )
    }
}

fn is_shorts_only_target(t: &MetaResolveTarget) -> bool {
    !t.needs_published && !t.needs_desc && t.needs_kind && t.kind == "video"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BroadcastStreakKind {
    YtApiMissing,
    InnerTubeBlocked,
}

/// メタの遅延解決およびアクティブ放送再確認の中核状態（`AppHandle` 非依存で単体テスト可能）。
pub(crate) struct ResolverCore {
    db: Db,
    ytapi: Arc<YtApi>,
    inner: Arc<InnerTube>,
    /// shorts 判定用クライアント（仕様決定 V）。feed の detect_client と同じく
    /// 非 short は /watch へ 303 で転送されるためリダイレクトを追跡しない。
    detect_client: reqwest::Client,
    /// `FeedPoller::detect_shorts` と共用する有界 TTL Shorts プローブキャッシュ（CORE-OPT-06）。
    shorts_cache: Arc<ShortsProbeCache>,
    #[cfg(test)]
    shorts_base_url: String,
    /// 新規投入などで即時回したいときの通知（feed の shorts 判定起動と併せて鳴らす）。
    wake: Notify,
    /// この起動内での video_id → 連続失敗回数。`FAIL_MAX` 以上は選出から外す
    /// （失敗行が選出順を占有して新しい行へ届かなくなるのを防ぐ）。
    fails: Mutex<HashMap<String, u32>>,
    /// HTTP 429 検知時のクールダウン終了時刻と連続検知回数（初回・再確認で共有）。
    rate_limit_until: Mutex<Option<Instant>>,
    rate_limit_streak: Mutex<u32>,
    /// 手動「今すぐ更新」からの即時再確認要求と前回強制実行時刻。
    manual_pending: Mutex<bool>,
    last_manual_at: Mutex<Option<Instant>>,
    /// `live` / `upcoming` 行に対する連続制限・欠落の種別と回数。
    blocked_live_streaks: Mutex<HashMap<String, (BroadcastStreakKind, u32)>>,
}

/// メタの遅延解決およびアクティブ放送再確認ワーカー（仕様決定 CD・CG・CH・DJ・EB・ED）。
/// `run` を起動時に spawn する。
pub struct MetaResolver {
    core: ResolverCore,
    events: Option<Arc<dyn EventSink>>,
    #[cfg(test)]
    test_skip_resolve: bool,
    #[cfg(test)]
    test_wake_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    test_cycle_count: std::sync::atomic::AtomicUsize,
}

impl MetaResolver {
    pub fn new(
        db: Db,
        events: Arc<dyn EventSink>,
        ytapi: Arc<YtApi>,
        innertube: Arc<InnerTube>,
        no_redirect: reqwest::Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            core: ResolverCore::with_client(db, ytapi, innertube, no_redirect),
            events: Some(events),
            #[cfg(test)]
            test_skip_resolve: false,
            #[cfg(test)]
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_cycle_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_test_no_net(
        db: Db,
        ytapi: Arc<YtApi>,
        innertube: Arc<InnerTube>,
    ) -> Arc<Self> {
        Arc::new(Self {
            core: ResolverCore::new(db, ytapi, innertube),
            events: None,
            test_skip_resolve: true,
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            test_cycle_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// 新規投入などでワーカーを即時回したいときに呼ぶ。
    pub fn wake_now(&self) {
        self.core.wake_now();
    }

    /// 手動「今すぐ更新」から呼ぶ（60 秒のグローバルクールダウンを満たす場合のみ
    /// アクティブ放送の間隔ガードをバイパスして即時再確認する。FR-96、仕様決定 EB）。
    pub fn wake_manual(&self) {
        self.core.wake_manual();
    }

    /// メインループ。イベント駆動で対象行を処理する（Phase 2A / Issue #239）。
    /// ループ先頭で `Notified::enable()` を張ってから `resolve_once` と次回待機時間を算出し
    /// Lost Wakeup を防止する。対象 0 件時のみ無期限待機し、対象あり時は `MAX_SLEEP`（15 分）上限で眠る。
    pub async fn run(self: Arc<Self>, mut shutdown: ShutdownToken) {
        let mut first = true;
        loop {
            let notified = self.core.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !first {
                crate::util::perf::log_wakeup("MetaResolver");
                #[cfg(test)]
                self.test_wake_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            first = false;

            #[cfg(test)]
            let skip_resolve = self.test_skip_resolve;
            #[cfg(not(test))]
            let skip_resolve = false;

            let changed = if skip_resolve {
                #[cfg(test)]
                self.test_cycle_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                0
            } else {
                self.core.resolve_once(Instant::now(), epoch_ms()).await
            };
            if changed > 0 {
                if let Some(events) = &self.events {
                    let payload = FeedNewItems { count: changed };
                    emit_event(events.as_ref(), AppEvent::FeedKindUpdated(payload));
                }
            }

            let next_wait = self.core.next_sleep_duration(Instant::now(), epoch_ms());
            match next_wait {
                Some(wait) => {
                    let capped = wait.min(MAX_SLEEP);
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = &mut notified => {},
                        _ = tokio::time::sleep(capped) => {},
                    }
                }
                None => {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = &mut notified => {},
                    }
                }
            }
        }
    }
}

impl ResolverCore {
    pub(crate) fn with_client(
        db: Db,
        ytapi: Arc<YtApi>,
        innertube: Arc<InnerTube>,
        detect_client: reqwest::Client,
    ) -> Self {
        Self {
            db,
            ytapi,
            inner: innertube,
            detect_client,
            shorts_cache: ShortsProbeCache::shared(),
            #[cfg(test)]
            shorts_base_url: SHORTS_URL.to_string(),
            wake: Notify::new(),
            fails: Mutex::new(HashMap::new()),
            rate_limit_until: Mutex::new(None),
            rate_limit_streak: Mutex::new(0),
            manual_pending: Mutex::new(false),
            last_manual_at: Mutex::new(None),
            blocked_live_streaks: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(db: Db, ytapi: Arc<YtApi>, innertube: Arc<InnerTube>) -> Self {
        let clients = crate::util::http::HttpClients::new()
            .expect("テスト用リダイレクト非追跡クライアントの生成に失敗");
        let mut core = Self::with_client(db, ytapi, innertube, clients.no_redirect);
        // 並列実行される単体テスト間で video_id 衝突を避けるため、テスト既定は独立キャッシュを使う
        core.shorts_cache = Arc::new(ShortsProbeCache::new());
        core
    }

    #[cfg(test)]
    pub(crate) fn with_test_shorts_base_url(mut self, base: impl Into<String>) -> Self {
        self.shorts_base_url = base.into();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_shorts_cache(mut self, cache: Arc<ShortsProbeCache>) -> Self {
        self.shorts_cache = cache;
        self
    }

    pub(crate) fn wake_now(&self) {
        self.wake.notify_one();
    }

    pub(crate) fn wake_manual(&self) {
        *lock(&self.manual_pending) = true;
        self.wake.notify_one();
    }

    fn is_rate_limited_at(&self, now: Instant) -> bool {
        lock(&self.rate_limit_until).is_some_and(|until| now < until)
    }

    fn record_rate_limit_at(&self, now: Instant) {
        let mut streak = lock(&self.rate_limit_streak);
        let idx = (*streak as usize).min(RATE_LIMIT_STEPS_SECS.len() - 1);
        let wait = Duration::from_secs(RATE_LIMIT_STEPS_SECS[idx]);
        *streak = streak.saturating_add(1);
        *lock(&self.rate_limit_until) = Some(now + wait);
        warn!(
            backoff_secs = wait.as_secs(),
            streak = *streak,
            "InnerTube 429 を検知したため遅延解決を一時停止します"
        );
    }

    fn clear_rate_limit(&self) {
        *lock(&self.rate_limit_streak) = 0;
        *lock(&self.rate_limit_until) = None;
    }

    /// 次の巡回までの待機時間を算出する（Phase 2A / Issue #239）。
    /// 未解決行・アクティブ放送行がともに 0 件なら `None`（無期限待機）。
    pub(crate) fn next_sleep_duration(
        &self,
        now_instant: Instant,
        now_ms: i64,
    ) -> Option<Duration> {
        let (has_non_shorts_only_unresolved, has_shorts_only_unresolved) =
            match self.db.meta_resolve_targets(CANDIDATES) {
                Ok(targets) => {
                    let fails = lock(&self.fails);
                    let mut non_shorts_only = false;
                    let mut shorts_only = false;
                    for t in &targets {
                        if fails.get(&t.video_id).copied().unwrap_or(0) < FAIL_MAX {
                            if is_shorts_only_target(t) {
                                shorts_only = true;
                            } else {
                                non_shorts_only = true;
                            }
                        }
                    }
                    (non_shorts_only, shorts_only)
                }
                Err(e) => {
                    warn!(error = %e, "次回巡回時刻の算出で遅延解決対象の選出に失敗");
                    return Some(TICK);
                }
            };
        let broadcast_delay_ms = match self.db.next_broadcast_refresh_delay_ms(now_ms) {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "次回巡回時刻の算出で放送再確認対象の選出に失敗");
                return Some(TICK);
            }
        };
        if !has_non_shorts_only_unresolved
            && !has_shorts_only_unresolved
            && broadcast_delay_ms.is_none()
        {
            return None;
        }
        // 429 バックオフ中は、Data API 不可なら全体停止、Data API 可でも shorts 判定のみの残行は解除時刻まで眠る
        let rate_limit_remaining = (*lock(&self.rate_limit_until))
            .filter(|until| now_instant < *until)
            .map(|until| until.saturating_duration_since(now_instant));
        if !self.ytapi.can_use(QuotaBucket::Shared) {
            if let Some(remaining) = rate_limit_remaining {
                return Some(remaining.min(MAX_SLEEP));
            }
        }
        let mut wait: Option<Duration> = None;
        if has_non_shorts_only_unresolved {
            wait = Some(TICK);
        } else if has_shorts_only_unresolved {
            wait = Some(rate_limit_remaining.unwrap_or(TICK));
        }
        if let Some(delay_ms) = broadcast_delay_ms {
            let b_wait = if delay_ms <= 0 {
                TICK
            } else {
                Duration::from_millis(delay_ms as u64)
            };
            wait = Some(match wait {
                Some(prev) => prev.min(b_wait),
                None => b_wait,
            });
        }
        wait.map(|w| w.min(MAX_SLEEP))
    }

    fn take_manual_force_at(&self, now: Instant) -> bool {
        let mut pending = lock(&self.manual_pending);
        if !*pending {
            return false;
        }
        *pending = false;
        let mut last = lock(&self.last_manual_at);
        if last.is_none_or(|t| now.duration_since(t) >= MANUAL_COOLDOWN) {
            *last = Some(now);
            true
        } else {
            false
        }
    }

    fn record_blocked_or_missing(
        &self,
        video_id: &str,
        kind: BroadcastStreakKind,
        threshold: u32,
    ) -> bool {
        let mut map = lock(&self.blocked_live_streaks);
        let next = match map.get_mut(video_id) {
            Some((prev_kind, count)) if *prev_kind == kind => {
                *count += 1;
                *count
            }
            _ => {
                map.insert(video_id.to_string(), (kind, 1));
                1
            }
        };
        if next >= threshold {
            map.remove(video_id);
            true
        } else {
            false
        }
    }

    /// 1 サイクル分の解決およびアクティブ放送の再確認。
    /// UI 更新を要する変更件数を返す。
    pub(crate) async fn resolve_once(&self, now_instant: Instant, now_ms: i64) -> usize {
        let cycle_started = Instant::now();
        if self.ytapi.can_use(QuotaBucket::Shared) {
            return self
                .resolve_once_ytapi(now_instant, cycle_started, now_ms)
                .await;
        }
        if self.is_rate_limited_at(now_instant) {
            return 0;
        }
        self.resolve_innertube_cycle(now_instant, cycle_started, now_ms, true, None)
            .await
    }

    async fn resolve_once_ytapi(
        &self,
        now_instant: Instant,
        cycle_started: Instant,
        now_ms: i64,
    ) -> usize {
        let mut changed = match self.db.videos_expire_stale_upcoming(now_ms) {
            Ok(n) => n,
            Err(e) => {
                warn!(error = %e, "期限切れ配信予定の解除に失敗");
                0
            }
        };
        let force_manual = self.take_manual_force_at(now_instant);
        let refresh_targets =
            match self
                .db
                .broadcast_refresh_targets(now_ms, force_manual, REFRESH_BATCH_MAX)
            {
                Ok(t) => t,
                Err(e) => {
                    warn!(error = %e, "再確認対象の選出に失敗");
                    Vec::new()
                }
            };
        let all_unresolved = match self.db.meta_resolve_targets(CANDIDATES) {
            Ok(t) => t,
            Err(e) => {
                warn!(error = %e, "遅延解決対象の選出に失敗");
                Vec::new()
            }
        };

        let shorts_rate_limited = self.is_rate_limited_at(now_instant);
        let mut batch_ids: Vec<String> = Vec::with_capacity(VIDEOS_BATCH_MAX);
        let mut seen: HashSet<String> = HashSet::with_capacity(VIDEOS_BATCH_MAX);
        for t in &refresh_targets {
            if seen.insert(t.video_id.clone()) {
                batch_ids.push(t.video_id.clone());
            }
        }
        let mut unresolved_targets: Vec<MetaResolveTarget> = Vec::new();
        {
            let fails = lock(&self.fails);
            for t in all_unresolved {
                if fails.get(&t.video_id).copied().unwrap_or(0) >= FAIL_MAX {
                    continue;
                }
                if shorts_rate_limited && is_shorts_only_target(&t) {
                    continue;
                }
                if seen.contains(&t.video_id) {
                    unresolved_targets.push(t);
                } else if batch_ids.len() < VIDEOS_BATCH_MAX {
                    seen.insert(t.video_id.clone());
                    batch_ids.push(t.video_id.clone());
                    unresolved_targets.push(t);
                } else {
                    break;
                }
            }
        }

        if batch_ids.is_empty() {
            return changed;
        }

        match self.ytapi.videos_list(&batch_ids).await {
            Ok(map) => {
                let mut resolve_params: Vec<ResolveMetaParams<'_>> =
                    Vec::with_capacity(unresolved_targets.len());
                let mut resolved_non_shorts_ids: Vec<String> = Vec::new();
                let mut pending_shorts_candidates: Vec<String> = Vec::new();
                let mut missing_kind_failed_ids: Vec<String> = Vec::new();

                for t in &unresolved_targets {
                    if !(t.needs_published || t.needs_kind || t.needs_desc) {
                        continue;
                    }
                    match map.get(&t.video_id) {
                        Some(item) => {
                            let resolved_kind = if t.needs_kind {
                                item.classify_kind_for_initial(&t.kind)
                            } else {
                                None
                            };
                            let (b_state, b_start) = classify_broadcast_meta(&item.meta);
                            let needs_shorts =
                                t.needs_kind && resolved_kind.is_none() && t.kind == "video";
                            resolve_params.push(ResolveMetaParams {
                                video_id: &t.video_id,
                                needs_published: t.needs_published,
                                published_at: item.meta.published_at.as_deref(),
                                needs_desc: t.needs_desc,
                                description: &item.meta.description,
                                needs_kind: t.needs_kind,
                                resolved_kind,
                                broadcast_state: b_state,
                                broadcast_start_ms: b_start,
                                now_ms,
                            });
                            if needs_shorts {
                                pending_shorts_candidates.push(t.video_id.clone());
                            } else {
                                resolved_non_shorts_ids.push(t.video_id.clone());
                            }
                        }
                        None => {
                            // ガード 2: HTTP 200 応答から欠落した未解決 ID は meta_checked=1 / description="" を
                            // 書き込まず、毎 tick の InnerTube フォールバックもせず fails 加算と KIND_FAILED に留める。
                            *lock(&self.fails).entry(t.video_id.clone()).or_insert(0) += 1;
                            if t.needs_kind {
                                missing_kind_failed_ids.push(t.video_id.clone());
                            }
                        }
                    }
                }

                let mut shorts_candidates: Vec<String> = Vec::new();
                if !resolve_params.is_empty() {
                    match self.db.videos_resolve_meta_batch(&resolve_params) {
                        Ok(batch_changed) => {
                            changed += batch_changed;
                            if !resolved_non_shorts_ids.is_empty() {
                                let mut fails = lock(&self.fails);
                                for id in &resolved_non_shorts_ids {
                                    fails.remove(id);
                                }
                            }
                            shorts_candidates = pending_shorts_candidates;
                        }
                        Err(e) => {
                            warn!(
                                count = resolve_params.len(),
                                error = %e,
                                "遅延解決の一括 DB 保存に失敗"
                            );
                            let mut fails = lock(&self.fails);
                            for p in &resolve_params {
                                *fails.entry(p.video_id.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                }
                if !missing_kind_failed_ids.is_empty() {
                    if let Err(e2) =
                        self.db
                            .videos_apply_shorts_batch(&[], &[], &missing_kind_failed_ids)
                    {
                        warn!(error = %e2, "kind 失敗状態の一括記録に失敗");
                    }
                }

                if !shorts_rate_limited {
                    changed += self
                        .probe_shorts_parallel(shorts_candidates, now_instant, cycle_started)
                        .await;
                }

                let mut refresh_updates: Vec<BroadcastRefreshRow<'_>> =
                    Vec::with_capacity(refresh_targets.len());
                let mut touch_ids: Vec<&str> = Vec::new();
                for t in &refresh_targets {
                    match map.get(&t.video_id) {
                        Some(item) => {
                            lock(&self.blocked_live_streaks).remove(&t.video_id);
                            let new_kind = item.classify_kind_for_refresh();
                            let (b_state, b_start) = classify_broadcast_meta(&item.meta);
                            refresh_updates.push((&t.video_id, new_kind, b_state, b_start));
                        }
                        None => {
                            // ガード 3: `live` / `upcoming` 双方の連続欠落をカウントし、閾値到達で解除する。
                            let is_active =
                                t.broadcast_state == "live" || t.broadcast_state == "upcoming";
                            if is_active
                                && self.record_blocked_or_missing(
                                    &t.video_id,
                                    BroadcastStreakKind::YtApiMissing,
                                    YTAPI_MISSING_BROADCAST_THRESHOLD,
                                )
                            {
                                refresh_updates.push((&t.video_id, None, None, None));
                            } else {
                                touch_ids.push(&t.video_id);
                            }
                        }
                    }
                }
                if !refresh_updates.is_empty() || !touch_ids.is_empty() {
                    match self.db.videos_apply_broadcast_refresh_batch(
                        &refresh_updates,
                        &touch_ids,
                        now_ms,
                        false,
                    ) {
                        Ok(batch_changed) => changed += batch_changed,
                        Err(e) => {
                            warn!(error = %e, "放送状態の一括更新に失敗");
                        }
                    }
                }

                changed
            }
            Err(e) => {
                let _ = e.should_fallback();
                debug!(error = %e, "YouTube Data API videos.list に失敗したため InnerTube へフォールバック");
                if self.is_rate_limited_at(now_instant) {
                    return changed;
                }
                changed
                    + self
                        .resolve_innertube_cycle(
                            now_instant,
                            cycle_started,
                            now_ms,
                            false,
                            Some(force_manual),
                        )
                        .await
            }
        }
    }

    async fn probe_shorts_parallel(
        &self,
        shorts_candidates: Vec<String>,
        now_instant: Instant,
        cycle_started: Instant,
    ) -> usize {
        if shorts_candidates.is_empty() {
            return 0;
        }
        let mut short_ids: Vec<String> = Vec::new();
        let mut not_short_ids: Vec<String> = Vec::new();
        let mut failed_ids: Vec<String> = Vec::new();
        let mut to_probe: Vec<String> = Vec::new();

        for id in shorts_candidates {
            match self.shorts_cache.get(&id) {
                Some(true) => short_ids.push(id),
                Some(false) => not_short_ids.push(id),
                None => to_probe.push(id),
            }
        }

        let mut saw_rate_limited = false;
        let mut saw_confirmed = false;

        if !to_probe.is_empty() {
            let sem = Arc::new(Semaphore::new(SHORTS_PROBE_CONCURRENCY));
            let mut set = tokio::task::JoinSet::new();
            #[cfg(test)]
            let base = self.shorts_base_url.clone();
            #[cfg(not(test))]
            let base = SHORTS_URL.to_string();
            for id in to_probe {
                let client = self.detect_client.clone();
                let base = base.clone();
                let sem = Arc::clone(&sem);
                set.spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return (id, None);
                    };
                    let url = format!("{base}{id}");
                    let res = client.head(&url).timeout(SHORTS_TIMEOUT).send().await;
                    (id, Some(res))
                });
            }
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((id, Some(Ok(resp)))) => {
                        let status = resp.status();
                        match self.shorts_cache.record_status(&id, status) {
                            ShortsProbeStatus::Short => {
                                saw_confirmed = true;
                                short_ids.push(id);
                            }
                            ShortsProbeStatus::NotShort => {
                                saw_confirmed = true;
                                not_short_ids.push(id);
                            }
                            ShortsProbeStatus::Transient { rate_limited } => {
                                if rate_limited {
                                    saw_rate_limited = true;
                                }
                                failed_ids.push(id.clone());
                                debug!(video_id = %id, status = %status, "shorts 判定が一時失敗応答を返した");
                            }
                        }
                    }
                    Ok((id, Some(Err(e)))) => {
                        // ADR EY B-6: 通信失敗・タイムアウトはキャッシュしない
                        failed_ids.push(id.clone());
                        debug!(video_id = %id, error = %e, "shorts 判定リクエストに失敗");
                    }
                    Ok((id, None)) => {
                        failed_ids.push(id);
                    }
                    Err(e) => {
                        warn!(error = %e, "shorts 判定タスクの join に失敗");
                    }
                }
            }
        }

        let changed =
            match self
                .db
                .videos_apply_shorts_batch(&short_ids, &not_short_ids, &failed_ids)
            {
                Ok(batch_changed) => {
                    let mut fails = lock(&self.fails);
                    for id in &short_ids {
                        fails.remove(id);
                    }
                    for id in &not_short_ids {
                        fails.remove(id);
                    }
                    for id in &failed_ids {
                        *fails.entry(id.clone()).or_insert(0) += 1;
                    }
                    batch_changed
                }
                Err(e) => {
                    warn!(error = %e, "shorts 判定結果の一括保存に失敗");
                    let mut fails = lock(&self.fails);
                    for id in short_ids.iter().chain(&not_short_ids).chain(&failed_ids) {
                        *fails.entry(id.clone()).or_insert(0) += 1;
                    }
                    0
                }
            };

        if saw_rate_limited {
            self.record_rate_limit_at(now_instant + cycle_started.elapsed());
        } else if saw_confirmed {
            self.clear_rate_limit();
        }
        changed
    }

    async fn resolve_innertube_cycle(
        &self,
        now_instant: Instant,
        cycle_started: Instant,
        now_ms: i64,
        expire_upcoming: bool,
        force_manual_override: Option<bool>,
    ) -> usize {
        let mut changed = 0usize;
        let mut rate_limited = false;

        match self.db.meta_resolve_targets(CANDIDATES) {
            Ok(all_targets) => {
                let targets: Vec<MetaResolveTarget> = {
                    let fails = lock(&self.fails);
                    all_targets
                        .into_iter()
                        .filter(|t| fails.get(&t.video_id).copied().unwrap_or(0) < FAIL_MAX)
                        .take(BATCH_MAX)
                        .collect()
                };
                struct PendingMeta {
                    target_idx: usize,
                    published_at: Option<String>,
                    description: String,
                    resolved_kind: Option<&'static str>,
                    broadcast_state: Option<&'static str>,
                    broadcast_start_ms: Option<i64>,
                }
                let mut pending_meta: Vec<PendingMeta> = Vec::new();
                let mut short_ids: Vec<String> = Vec::new();
                let mut not_short_ids: Vec<String> = Vec::new();
                let mut failed_kind_ids: Vec<String> = Vec::new();
                let mut ok_ids: Vec<String> = Vec::new();
                let mut fail_inc_ids: Vec<String> = Vec::new();

                for (idx, t) in targets.iter().enumerate() {
                    if !(t.needs_published || t.needs_kind || t.needs_desc) {
                        ok_ids.push(t.video_id.clone());
                        continue;
                    }
                    let snap_res = match self.inner.meta_snapshot(&t.video_id).await {
                        Ok(s) if is_transient_or_blocked_playability(&s) => {
                            Err(ResolveError::TransientBlocked)
                        }
                        Ok(s) => Ok(s),
                        Err(e) => Err(ResolveError::Tube(e)),
                    };
                    match snap_res {
                        Ok(s) => {
                            let resolved_kind = if t.needs_kind {
                                classify_kind(&s)
                            } else {
                                None
                            };
                            let (b_state, b_start) = classify_broadcast_meta(&s);
                            pending_meta.push(PendingMeta {
                                target_idx: idx,
                                published_at: s.published_at,
                                description: s.description,
                                resolved_kind,
                                broadcast_state: b_state,
                                broadcast_start_ms: b_start,
                            });
                            if t.needs_kind && resolved_kind.is_none() && t.kind == "video" {
                                match self.shorts_probe(&t.video_id).await {
                                    Ok(true) => {
                                        short_ids.push(t.video_id.clone());
                                        ok_ids.push(t.video_id.clone());
                                        self.clear_rate_limit();
                                    }
                                    Ok(false) => {
                                        not_short_ids.push(t.video_id.clone());
                                        ok_ids.push(t.video_id.clone());
                                        self.clear_rate_limit();
                                    }
                                    Err(e) => {
                                        let is_429 = e.is_rate_limited();
                                        fail_inc_ids.push(t.video_id.clone());
                                        failed_kind_ids.push(t.video_id.clone());
                                        if is_429 {
                                            self.record_rate_limit_at(
                                                now_instant + cycle_started.elapsed(),
                                            );
                                            rate_limited = true;
                                            break;
                                        }
                                        debug!(
                                            video_id = %t.video_id,
                                            error = %e,
                                            "遅延解決の shorts 判定に失敗"
                                        );
                                    }
                                }
                            } else {
                                ok_ids.push(t.video_id.clone());
                                self.clear_rate_limit();
                            }
                        }
                        Err(e) => {
                            let is_429 = e.is_rate_limited();
                            if !is_429 {
                                fail_inc_ids.push(t.video_id.clone());
                                if t.needs_kind {
                                    failed_kind_ids.push(t.video_id.clone());
                                }
                            }
                            if is_429 {
                                self.record_rate_limit_at(now_instant + cycle_started.elapsed());
                                rate_limited = true;
                                break;
                            }
                            debug!(video_id = %t.video_id, error = %e, "遅延解決の試行に失敗");
                        }
                    }
                    tokio::time::sleep(ITEM_SPACING).await;
                }

                // サイクル内メタ書き戻しを単一トランザクションで一括コミット（CORE-OPT-05）
                if !pending_meta.is_empty() {
                    let params: Vec<ResolveMetaParams<'_>> = pending_meta
                        .iter()
                        .map(|pm| {
                            let t = &targets[pm.target_idx];
                            ResolveMetaParams {
                                video_id: &t.video_id,
                                needs_published: t.needs_published,
                                published_at: pm.published_at.as_deref(),
                                needs_desc: t.needs_desc,
                                description: &pm.description,
                                needs_kind: t.needs_kind,
                                resolved_kind: pm.resolved_kind,
                                broadcast_state: pm.broadcast_state,
                                broadcast_start_ms: pm.broadcast_start_ms,
                                now_ms,
                            }
                        })
                        .collect();
                    match self.db.videos_resolve_meta_batch(&params) {
                        Ok(batch_changed) => changed += batch_changed,
                        Err(e) => {
                            warn!(error = %e, "InnerTube 遅延解決の一括 DB 保存に失敗");
                            for p in &params {
                                fail_inc_ids.push(p.video_id.to_string());
                            }
                        }
                    }
                }
                if !short_ids.is_empty() || !not_short_ids.is_empty() || !failed_kind_ids.is_empty()
                {
                    match self.db.videos_apply_shorts_batch(
                        &short_ids,
                        &not_short_ids,
                        &failed_kind_ids,
                    ) {
                        Ok(batch_changed) => changed += batch_changed,
                        Err(e) => {
                            warn!(error = %e, "InnerTube shorts 判定の一括 DB 保存に失敗");
                            for id in short_ids.iter().chain(&not_short_ids) {
                                fail_inc_ids.push(id.clone());
                            }
                        }
                    }
                }
                {
                    let mut fails = lock(&self.fails);
                    for id in &ok_ids {
                        fails.remove(id);
                    }
                    for id in &fail_inc_ids {
                        *fails.entry(id.clone()).or_insert(0) += 1;
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "遅延解決対象の選出に失敗");
            }
        }

        if !rate_limited {
            changed += self
                .refresh_broadcasts_once(
                    now_instant,
                    cycle_started,
                    now_ms,
                    expire_upcoming,
                    force_manual_override,
                )
                .await;
        }
        changed
    }

    /// アクティブな放送行（`live` / `upcoming`）の 7 日超過打ち切りと定期再確認（FR-96、仕様決定 EB）。
    async fn refresh_broadcasts_once(
        &self,
        now_instant: Instant,
        cycle_started: Instant,
        now_ms: i64,
        expire_upcoming: bool,
        force_manual_override: Option<bool>,
    ) -> usize {
        let mut changed = if expire_upcoming {
            match self.db.videos_expire_stale_upcoming(now_ms) {
                Ok(n) => n,
                Err(e) => {
                    warn!(error = %e, "期限切れ配信予定の解除に失敗");
                    0
                }
            }
        } else {
            0
        };
        let force_manual =
            force_manual_override.unwrap_or_else(|| self.take_manual_force_at(now_instant));
        let targets =
            match self
                .db
                .broadcast_refresh_targets(now_ms, force_manual, REFRESH_BATCH_MAX)
            {
                Ok(t) => t,
                Err(e) => {
                    warn!(error = %e, "再確認対象の選出に失敗");
                    return changed;
                }
            };
        if targets.is_empty() {
            return changed;
        }

        let mut updates: Vec<BroadcastRefreshRow<'_>> = Vec::with_capacity(targets.len());
        let mut touch_ids: Vec<&str> = Vec::new();
        let mut consecutive_fails = 0u32;
        for t in &targets {
            match self.inner.meta_snapshot(&t.video_id).await {
                Err(e) => {
                    touch_ids.push(&t.video_id);
                    if e.is_rate_limited() {
                        self.record_rate_limit_at(now_instant + cycle_started.elapsed());
                        break;
                    }
                    consecutive_fails += 1;
                    debug!(video_id = %t.video_id, error = %e, "放送状態の再確認に失敗");
                    if consecutive_fails >= CONSECUTIVE_FAIL_BREAKER {
                        warn!("放送再確認の連続失敗上限に達したためサイクルを中断します");
                        break;
                    }
                }
                Ok(s) if is_transient_or_blocked_playability(&s) => {
                    consecutive_fails = 0;
                    if t.broadcast_state == "live"
                        && self.record_blocked_or_missing(
                            &t.video_id,
                            BroadcastStreakKind::InnerTubeBlocked,
                            BLOCKED_LIVE_THRESHOLD,
                        )
                    {
                        updates.push((&t.video_id, None, None, None));
                    } else {
                        touch_ids.push(&t.video_id);
                    }
                }
                Ok(s) => {
                    consecutive_fails = 0;
                    self.clear_rate_limit();
                    lock(&self.blocked_live_streaks).remove(&t.video_id);
                    let new_kind = classify_kind(&s);
                    let (b_state, b_start) = classify_broadcast_meta(&s);
                    updates.push((&t.video_id, new_kind, b_state, b_start));
                }
            }
            tokio::time::sleep(ITEM_SPACING).await;
        }
        if !updates.is_empty() || !touch_ids.is_empty() {
            match self
                .db
                .videos_apply_broadcast_refresh_batch(&updates, &touch_ids, now_ms, false)
            {
                Ok(batch_changed) => changed += batch_changed,
                Err(e) => {
                    warn!(error = %e, "放送状態の一括更新に失敗");
                }
            }
        }
        changed
    }

    /// shorts 判定の再試行版（仕様決定 V・CH・ADR EY B-6）。
    /// `ShortsProbeCache` に確定結果があれば HTTP 送信せず即時返却する。
    /// `200` は short、`3xx` / `404` のみ非 short 確定としてキャッシュし、
    /// `429` / `5xx` その他と通信失敗はキャッシュせず Err を返す。
    async fn shorts_probe(&self, video_id: &str) -> Result<bool, ResolveError> {
        if let Some(is_short) = self.shorts_cache.get(video_id) {
            return Ok(is_short);
        }
        #[cfg(test)]
        let url = format!("{}{video_id}", self.shorts_base_url);
        #[cfg(not(test))]
        let url = format!("{SHORTS_URL}{video_id}");
        let resp = self
            .detect_client
            .head(&url)
            .timeout(SHORTS_TIMEOUT)
            .send()
            .await
            .map_err(ResolveError::Shorts)?;
        let status = resp.status();
        match self.shorts_cache.record_status(video_id, status) {
            ShortsProbeStatus::Short => Ok(true),
            ShortsProbeStatus::NotShort => Ok(false),
            ShortsProbeStatus::Transient { .. } => Err(ResolveError::ShortsStatus(status)),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod w2a_metaresolve_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// CORE-OPT-06 / ADR EY B-6: `ShortsProbeCache` に確定結果がある動画は
    /// `probe_shorts_parallel`（ytapi 経路）および `shorts_probe`（InnerTube 経路）の双方で
    /// 重複 HEAD リクエストを発行せず DB を確定し、未キャッシュ動画（429 等）のみ HEAD 送信する。
    #[tokio::test]
    async fn shorts_probe_cache_eliminates_duplicate_head_in_ytapi_and_innertube() {
        let shared = Arc::new(ShortsProbeCache::new());
        // feed::detect_shorts 相当の確定キャッシュを事前投入（200 -> true, 303 -> false, 429 -> 未記録）
        shared.record_status("w2a_c_short", reqwest::StatusCode::OK);
        shared.record_status("w2a_c_vid", reqwest::StatusCode::SEE_OTHER);
        shared.record_status("w2a_c_uncached", reqwest::StatusCode::TOO_MANY_REQUESTS);

        // 1) ytapi (probe_shorts_parallel) 経路
        let db = Db::connect_in_memory().unwrap();
        let ch = "UCw2amrcache0000000001";
        let now_ms = 1_795_767_000_000i64;
        let entries = [
            crate::db::NewVideo {
                video_id: "w2a_c_short",
                channel_id: ch,
                channel_title: "CH",
                title: "Cached Short",
                thumbnail_url: None,
                published_at: None,
                kind: "video",
            },
            crate::db::NewVideo {
                video_id: "w2a_c_vid",
                channel_id: ch,
                channel_title: "CH",
                title: "Cached Vid",
                thumbnail_url: None,
                published_at: None,
                kind: "video",
            },
            crate::db::NewVideo {
                video_id: "w2a_c_uncached",
                channel_id: ch,
                channel_title: "CH",
                title: "Uncached",
                thumbnail_url: None,
                published_at: None,
                kind: "video",
            },
        ];
        db.feed_subscribe(&crate::db::SubscribeArgs {
            channel_id: ch,
            title: "CH",
            thumbnail_url: None,
            category_id: None,
            entries: &entries,
            etag: None,
            last_modified: None,
        })
        .unwrap();

        let yt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let yt_addr = yt_listener.local_addr().unwrap();
        let yt_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = yt_listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"items":[
                    {"id":"w2a_c_short","snippet":{"title":"Cached Short","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT30S"}},
                    {"id":"w2a_c_vid","snippet":{"title":"Cached Vid","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT30S"}},
                    {"id":"w2a_c_uncached","snippet":{"title":"Uncached","publishedAt":"2026-11-27T10:00:00Z","description":"ok","liveBroadcastContent":"none"},"contentDetails":{"duration":"PT30S"}}
                ]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let probed_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let probed_srv = Arc::clone(&probed_paths);
        let sh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sh_addr = sh_listener.local_addr().unwrap();
        let sh_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = sh_listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                lock(&probed_srv).push(line);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });

        let ytapi = Arc::new(YtApi::with_test_base_url(
            Some("AIzaSyW2A_CACHE".to_string()),
            format!("http://{yt_addr}/youtube/v3"),
        ));
        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        let core = ResolverCore::new(db.clone(), ytapi, tube)
            .with_test_shorts_base_url(format!("http://{sh_addr}/shorts/"))
            .with_test_shorts_cache(Arc::clone(&shared));

        let changed = core.resolve_once(Instant::now(), now_ms).await;
        assert!(changed >= 3);

        // キャッシュ済みの w2a_c_short / w2a_c_vid には一切 HEAD を投げず、w2a_c_uncached のみ 1 回送信
        {
            let reqs = lock(&probed_paths);
            assert_eq!(reqs.len(), 1, "expected only 1 HEAD request, got {reqs:?}");
            assert!(reqs[0].contains("w2a_c_uncached"));
        }
        assert_eq!(shared.get("w2a_c_uncached"), Some(false));
        assert_eq!(
            db.videos_test_meta_state("w2a_c_short").unwrap().2,
            KIND_RESOLVED
        );
        assert_eq!(
            db.videos_test_meta_state("w2a_c_vid").unwrap().2,
            KIND_RESOLVED
        );
        assert_eq!(
            db.videos_test_meta_state("w2a_c_uncached").unwrap().2,
            KIND_RESOLVED
        );

        let items = db
            .feed_list_filtered(&crate::model::FeedFilter::default(), true, 10, |_| true)
            .unwrap();
        assert_eq!(
            items
                .iter()
                .find(|i| i.video_id == "w2a_c_short")
                .unwrap()
                .kind,
            "short"
        );
        assert_eq!(
            items
                .iter()
                .find(|i| i.video_id == "w2a_c_vid")
                .unwrap()
                .kind,
            "video"
        );

        // 2) InnerTube (shorts_probe) 経路でもキャッシュヒットなら HTTP 0 件
        let core_it = ResolverCore::new(
            Db::connect_in_memory().unwrap(),
            Arc::new(YtApi::new(None)),
            Arc::new(InnerTube::with_test_urls(
                "http://127.0.0.1:9/watch".to_string(),
                "http://127.0.0.1:9/api".to_string(),
                Duration::from_millis(100),
            )),
        )
        .with_test_shorts_base_url(format!("http://{sh_addr}/shorts/"))
        .with_test_shorts_cache(Arc::clone(&shared));
        assert!(core_it.shorts_probe("w2a_c_short").await.unwrap());
        assert!(!core_it.shorts_probe("w2a_c_vid").await.unwrap());
        assert_eq!(lock(&probed_paths).len(), 1);

        yt_srv.abort();
        sh_srv.abort();
    }

    /// CORE-OPT-06: `probe_shorts_parallel` が `Semaphore`（上限 4）で同時 HEAD 数を制限することを検証する。
    #[tokio::test]
    async fn probe_shorts_parallel_respects_semaphore_concurrency_cap() {
        let db = Db::connect_in_memory().unwrap();
        let ch = "UCw2asem00000000000001";
        let vids: Vec<String> = (0..8).map(|i| format!("w2a_sem_{i:02}")).collect();
        let entries: Vec<crate::db::NewVideo<'_>> = vids
            .iter()
            .map(|id| crate::db::NewVideo {
                video_id: id,
                channel_id: ch,
                channel_title: "CH",
                title: id,
                thumbnail_url: None,
                published_at: None,
                kind: "video",
            })
            .collect();
        db.feed_subscribe(&crate::db::SubscribeArgs {
            channel_id: ch,
            title: "CH",
            thumbnail_url: None,
            category_id: None,
            entries: &entries,
            etag: None,
            last_modified: None,
        })
        .unwrap();

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_srv = Arc::clone(&in_flight);
        let peak_srv = Arc::clone(&peak_in_flight);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cur = Arc::clone(&in_flight_srv);
                let peak = Arc::clone(&peak_srv);
                tokio::spawn(async move {
                    let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(active, Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 303 See Other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    cur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        let core = ResolverCore::new(db.clone(), Arc::new(YtApi::new(None)), tube)
            .with_test_shorts_base_url(format!("http://{addr}/shorts/"));
        let now = Instant::now();
        let changed = core.probe_shorts_parallel(vids.clone(), now, now).await;
        srv.abort();

        assert_eq!(changed, 0);
        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=SHORTS_PROBE_CONCURRENCY).contains(&peak),
            "expected probe_shorts_parallel concurrency in 2..={SHORTS_PROBE_CONCURRENCY}, got {peak}"
        );
        for id in &vids {
            assert_eq!(db.videos_test_meta_state(id).unwrap().2, KIND_RESOLVED);
        }
    }
}
