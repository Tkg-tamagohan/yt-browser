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
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::db::{Db, DbError, MetaResolveTarget, ResolveMetaParams};
use crate::innertube::{is_transient_or_blocked_playability, InnerTube, InnerTubeError};
use crate::model::{classify_broadcast_meta, classify_kind, FeedNewItems};
use crate::ports::{emit_event, EventSink};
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

enum ShortsStatusKind {
    Short,
    NotShort,
    Transient { rate_limited: bool },
}

fn is_shorts_only_target(t: &MetaResolveTarget) -> bool {
    !t.needs_published && !t.needs_desc && t.needs_kind && t.kind == "video"
}

fn classify_shorts_status(status: reqwest::StatusCode) -> ShortsStatusKind {
    if status == reqwest::StatusCode::OK {
        ShortsStatusKind::Short
    } else if status.is_redirection() || status == reqwest::StatusCode::NOT_FOUND {
        ShortsStatusKind::NotShort
    } else {
        ShortsStatusKind::Transient {
            rate_limited: status == reqwest::StatusCode::TOO_MANY_REQUESTS,
        }
    }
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
                    emit_event(events.as_ref(), "feed://kind_updated", &payload);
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
        Self::with_client(db, ytapi, innertube, clients.no_redirect)
    }

    #[cfg(test)]
    pub(crate) fn with_test_shorts_base_url(mut self, base: impl Into<String>) -> Self {
        self.shorts_base_url = base.into();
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
                let mut shorts_candidates: Vec<String> = Vec::new();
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
                            match self.db.videos_resolve_meta_tx(&ResolveMetaParams {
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
                            }) {
                                Ok(did_change) => {
                                    if did_change {
                                        changed += 1;
                                    }
                                    if needs_shorts {
                                        shorts_candidates.push(t.video_id.clone());
                                    } else {
                                        lock(&self.fails).remove(&t.video_id);
                                    }
                                }
                                Err(e) => {
                                    warn!(video_id = %t.video_id, error = %e, "遅延解決の DB 保存に失敗");
                                    *lock(&self.fails).entry(t.video_id.clone()).or_insert(0) += 1;
                                }
                            }
                        }
                        None => {
                            // ガード 2: HTTP 200 応答から欠落した未解決 ID は meta_checked=1 / description="" を
                            // 書き込まず、毎 tick の InnerTube フォールバックもせず fails 加算と KIND_FAILED に留める。
                            *lock(&self.fails).entry(t.video_id.clone()).or_insert(0) += 1;
                            if t.needs_kind {
                                if let Err(e2) =
                                    self.db.videos_set_kind_state(&t.video_id, KIND_FAILED)
                                {
                                    warn!(error = %e2, "kind 失敗状態の記録に失敗");
                                }
                            }
                        }
                    }
                }

                if !shorts_rate_limited {
                    changed += self
                        .probe_shorts_parallel(shorts_candidates, now_instant, cycle_started)
                        .await;
                }

                for t in &refresh_targets {
                    match map.get(&t.video_id) {
                        Some(item) => {
                            lock(&self.blocked_live_streaks).remove(&t.video_id);
                            let new_kind = item.classify_kind_for_refresh();
                            let (b_state, b_start) = classify_broadcast_meta(&item.meta);
                            match self.db.videos_apply_broadcast_refresh(
                                &t.video_id,
                                new_kind,
                                b_state,
                                b_start,
                                now_ms,
                                false,
                            ) {
                                Ok(true) => changed += 1,
                                Ok(false) => {}
                                Err(e) => {
                                    warn!(video_id = %t.video_id, error = %e, "放送状態の更新に失敗");
                                }
                            }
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
                                if let Ok(true) = self.db.videos_apply_broadcast_refresh(
                                    &t.video_id,
                                    None,
                                    None,
                                    None,
                                    now_ms,
                                    false,
                                ) {
                                    changed += 1;
                                }
                            } else {
                                let _ = self.db.videos_touch_broadcast_checked(&t.video_id, now_ms);
                            }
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
        let mut set = tokio::task::JoinSet::new();
        #[cfg(test)]
        let base = self.shorts_base_url.clone();
        #[cfg(not(test))]
        let base = SHORTS_URL.to_string();
        for id in shorts_candidates {
            let client = self.detect_client.clone();
            let base = base.clone();
            set.spawn(async move {
                let url = format!("{base}{id}");
                let res = client.head(&url).timeout(SHORTS_TIMEOUT).send().await;
                (id, res)
            });
        }
        let mut changed = 0usize;
        let mut saw_rate_limited = false;
        let mut saw_confirmed = false;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((id, Ok(resp))) => {
                    let status = resp.status();
                    match classify_shorts_status(status) {
                        ShortsStatusKind::Short => {
                            saw_confirmed = true;
                            match self.db.videos_resolve_kind(&id, "short") {
                                Ok(did_change) => {
                                    if did_change {
                                        changed += 1;
                                    }
                                    lock(&self.fails).remove(&id);
                                }
                                Err(e) => {
                                    *lock(&self.fails).entry(id.clone()).or_insert(0) += 1;
                                    warn!(video_id = %id, error = %e, "short 確定の保存に失敗");
                                }
                            }
                        }
                        ShortsStatusKind::NotShort => {
                            saw_confirmed = true;
                            match self.db.videos_set_kind_state(&id, KIND_RESOLVED) {
                                Ok(_) => {
                                    lock(&self.fails).remove(&id);
                                }
                                Err(e) => {
                                    *lock(&self.fails).entry(id.clone()).or_insert(0) += 1;
                                    warn!(video_id = %id, error = %e, "非 short 確定の保存に失敗");
                                }
                            }
                        }
                        ShortsStatusKind::Transient { rate_limited } => {
                            if rate_limited {
                                saw_rate_limited = true;
                            }
                            *lock(&self.fails).entry(id.clone()).or_insert(0) += 1;
                            if let Err(e2) = self.db.videos_set_kind_state(&id, KIND_FAILED) {
                                warn!(error = %e2, "kind 失敗状態の記録に失敗");
                            }
                            debug!(video_id = %id, status = %status, "shorts 判定が一時失敗応答を返した");
                        }
                    }
                }
                Ok((id, Err(e))) => {
                    *lock(&self.fails).entry(id.clone()).or_insert(0) += 1;
                    if let Err(e2) = self.db.videos_set_kind_state(&id, KIND_FAILED) {
                        warn!(error = %e2, "kind 失敗状態の記録に失敗");
                    }
                    debug!(video_id = %id, error = %e, "shorts 判定リクエストに失敗");
                }
                Err(e) => {
                    warn!(error = %e, "shorts 判定タスクの join に失敗");
                }
            }
        }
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
                for t in &targets {
                    match self.resolve_one(t, now_ms, &mut changed).await {
                        Ok(()) => {
                            lock(&self.fails).remove(&t.video_id);
                            self.clear_rate_limit();
                        }
                        Err(e) => {
                            let is_429 = e.is_rate_limited();
                            let is_shorts_err = matches!(&e, ResolveError::ShortsStatus(_));
                            if !is_429 || is_shorts_err {
                                *lock(&self.fails).entry(t.video_id.clone()).or_insert(0) += 1;
                                if t.needs_kind {
                                    if let Err(e2) =
                                        self.db.videos_set_kind_state(&t.video_id, KIND_FAILED)
                                    {
                                        warn!(error = %e2, "kind 失敗状態の記録に失敗");
                                    }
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

    /// 1 行分の解決。InnerTube メタ応答 1 件で published_at・kind・
    /// description・broadcast_* を単一トランザクションで埋める（仕様決定 CD・CG・DJ・EB）。
    async fn resolve_one(
        &self,
        t: &MetaResolveTarget,
        now_ms: i64,
        changed: &mut usize,
    ) -> Result<(), ResolveError> {
        if !(t.needs_published || t.needs_kind || t.needs_desc) {
            return Ok(());
        }
        let s = self.inner.meta_snapshot(&t.video_id).await?;
        if is_transient_or_blocked_playability(&s) {
            return Err(ResolveError::TransientBlocked);
        }

        let resolved_kind = if t.needs_kind {
            classify_kind(&s)
        } else {
            None
        };
        let (b_state, b_start) = classify_broadcast_meta(&s);

        if self.db.videos_resolve_meta_tx(&ResolveMetaParams {
            video_id: &t.video_id,
            needs_published: t.needs_published,
            published_at: s.published_at.as_deref(),
            needs_desc: t.needs_desc,
            description: &s.description,
            needs_kind: t.needs_kind,
            resolved_kind,
            broadcast_state: b_state,
            broadcast_start_ms: b_start,
            now_ms,
        })? {
            *changed += 1;
        }

        if t.needs_kind && resolved_kind.is_none() && t.kind == "video" {
            match self.shorts_probe(&t.video_id).await {
                Ok(true) => {
                    if self.db.videos_resolve_kind(&t.video_id, "short")? {
                        *changed += 1;
                    }
                }
                Ok(false) => {
                    self.db.videos_set_kind_state(&t.video_id, KIND_RESOLVED)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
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

        let mut consecutive_fails = 0u32;
        for t in targets {
            match self.inner.meta_snapshot(&t.video_id).await {
                Err(e) => {
                    let _ = self.db.videos_touch_broadcast_checked(&t.video_id, now_ms);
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
                        if let Ok(true) = self.db.videos_apply_broadcast_refresh(
                            &t.video_id,
                            None,
                            None,
                            None,
                            now_ms,
                            false,
                        ) {
                            changed += 1;
                        }
                    } else {
                        let _ = self.db.videos_touch_broadcast_checked(&t.video_id, now_ms);
                    }
                }
                Ok(s) => {
                    consecutive_fails = 0;
                    self.clear_rate_limit();
                    lock(&self.blocked_live_streaks).remove(&t.video_id);
                    let new_kind = classify_kind(&s);
                    let (b_state, b_start) = classify_broadcast_meta(&s);
                    match self.db.videos_apply_broadcast_refresh(
                        &t.video_id,
                        new_kind,
                        b_state,
                        b_start,
                        now_ms,
                        false,
                    ) {
                        Ok(true) => changed += 1,
                        Ok(false) => {}
                        Err(e) => {
                            warn!(video_id = %t.video_id, error = %e, "放送状態の更新に失敗");
                        }
                    }
                }
            }
            tokio::time::sleep(ITEM_SPACING).await;
        }
        changed
    }

    /// shorts 判定の再試行版（仕様決定 V・CH）。
    /// `200` は short、`3xx` / `404` のみ非 short 確定、`429` / `5xx` その他と通信失敗は
    /// Err（一時失敗として記録し、次回巡回で再試行する）。
    async fn shorts_probe(&self, video_id: &str) -> Result<bool, ResolveError> {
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
        match classify_shorts_status(status) {
            ShortsStatusKind::Short => Ok(true),
            ShortsStatusKind::NotShort => Ok(false),
            ShortsStatusKind::Transient { .. } => Err(ResolveError::ShortsStatus(status)),
        }
    }
}

#[cfg(test)]
mod tests;
