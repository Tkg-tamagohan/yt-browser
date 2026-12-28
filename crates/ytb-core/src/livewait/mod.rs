//! ライブ配信の待機（FR-44、仕様決定 BT）。
//! DB の待機リストを定期巡回し、InnerTube `player` 応答の
//! `liveBroadcastDetails` で開始・終了・自動解除を検出する。
//! 検出時の動作は設定 `live_wait.action`（`play` 既定）で
//! 新規インスタンスの自動再生またはトースト通知を行う。
//!
//! ポーリング間隔・失効・分類の純粋関数はフロント側の
//! `src/lib/livewait-logic.ts` と同一ルールで実装する（双方向で検証）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::db::Db;
use crate::innertube::{is_transient_or_blocked_playability, InnerTube};
use crate::model::{
    classify_broadcast_meta, classify_kind, BroadcastStatus, FeedNewItems, LiveWait,
    LiveWaitChanged, LiveWaitStatus, MetaSnapshot,
};
use crate::mpv::PlayerManager;
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::util::{lock, ShutdownToken};
use crate::ytapi::{QuotaBucket, YtApi, VIDEOS_BATCH_MAX};

/// DB 読み取り一時失敗時の再試行間隔。
const DB_RETRY_WAIT: Duration = Duration::from_secs(10);
/// PC サスペンド復帰対策の最大スリープ上限（Phase 2A / Issue #239: 5 分）。
pub(crate) const MAX_SLEEP: Duration = Duration::from_secs(5 * 60);
/// 予定時刻の無い項目と直前窓の外にある項目の定間隔（仕様決定 BT「60 秒程度」）。
pub const POLL_BASE_MS: i64 = 60_000;
/// 直前窓内の短間隔（暫定 15 秒。仕様決定 BT は「短間隔」のみ指定）。
pub const POLL_SHORT_MS: i64 = 15_000;
/// 直前窓の手前側。予定開始のこの時間前から短間隔へ（暫定 2 分）。
pub const NEAR_BEFORE_MS: i64 = 120_000;
/// 直前窓の後側。予定超過後も遅延開始を短間隔で追う時間（暫定 30 分）。
/// 超過後の 24 時間ずっと短間隔では取得が間延びせず負荷になるため、
/// 窓を過ぎたら定間隔へ戻しつつ自動解除期限まで追い続ける。
pub const NEAR_AFTER_MS: i64 = 30 * 60_000;
/// 開始予定からの自動解除期限（仕様決定 BT「24 時間超過」）。
/// 予定の無い項目は登録時刻を起点とする（暫定解釈。予定未公開のまま
/// 長期間開始されない項目を際限なく追い続けないため）。
pub const EXPIRY_MS: i64 = 24 * 60 * 60_000;
/// 状態確認の連続失敗で劣化通知する閾値（feed ポーラーと同じ方針）。
const FAIL_NOTIFY_THRESHOLD: u32 = 2;

/// `live_wait.action` の設定キー（仕様決定 BT(3)）。
pub(crate) const SETTING_LIVE_WAIT_ACTION: &str = "live_wait.action";

/// `player` 応答から待機対象の状態を分類する。優先順位は
/// 放送中 > 終了済み > 開始前 > 非放送。
/// `isLiveNow` 真は `endTimestamp` が混在する矛盾形でも放送中とする
/// （`BroadcastWindow::is_ended` と同じ判断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitBroadcast {
    /// 開始前（予約配信のロビー・プレミア公開予定）。
    /// `scheduled_ms` は予定開始で `scheduledStartTimestamp` を優先、
    /// 無ければ `startTimestamp`（実応答ではこちらに予定が入る）。
    Upcoming { scheduled_ms: Option<i64> },
    /// 放送中（開始検出）。
    Live,
    /// 終了済み（`endTimestamp` あり）。
    Ended,
    /// `liveBroadcastDetails` を持たない通常動画（待機対象外）。
    NotBroadcast,
}

pub fn classify_broadcast(s: &BroadcastStatus) -> WaitBroadcast {
    if s.is_live_now == Some(true) {
        return WaitBroadcast::Live;
    }
    if s.end_ms.is_some() {
        return WaitBroadcast::Ended;
    }
    if s.has_details || s.is_upcoming {
        return WaitBroadcast::Upcoming {
            scheduled_ms: s.scheduled_start_ms.or(s.start_ms),
        };
    }
    WaitBroadcast::NotBroadcast
}

/// 次回ポーリングまでの間隔（ms）。予定時刻が直前窓内なら短間隔、
/// それ以外（予定無しを含む）は定間隔（仕様決定 BT）。
pub fn next_poll_ms(now_ms: i64, scheduled_ms: Option<i64>) -> i64 {
    match scheduled_ms {
        Some(s) if (s - NEAR_BEFORE_MS..=s + NEAR_AFTER_MS).contains(&now_ms) => POLL_SHORT_MS,
        _ => POLL_BASE_MS,
    }
}

/// 開始予定から 24 時間を超えて未開始の項目の自動解除判定（仕様決定 BT）。
/// 予定の無い項目は登録時刻を起点とする（暫定解釈）。
pub fn is_expired(now_ms: i64, scheduled_ms: Option<i64>, registered_ms: i64) -> bool {
    now_ms > scheduled_ms.unwrap_or(registered_ms) + EXPIRY_MS
}

/// `live_wait.action` の動作（仕様決定 BT(3)）。未設定・その他の値は play。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitAction {
    Play,
    Notify,
}

pub fn wait_action_of(value: Option<String>) -> WaitAction {
    match value.as_deref() {
        Some("notify") => WaitAction::Notify,
        _ => WaitAction::Play,
    }
}

fn sync_feed_with_kind(
    db: &Db,
    video_id: &str,
    snap: &MetaSnapshot,
    kind_opt: Option<&'static str>,
    now_ms: i64,
) -> bool {
    if is_transient_or_blocked_playability(snap) {
        return false;
    }
    let (b_state, b_start) = classify_broadcast_meta(snap);
    match db.videos_apply_broadcast_refresh(video_id, kind_opt, b_state, b_start, now_ms, true) {
        Ok(changed) => changed,
        Err(e) => {
            tracing::warn!(error = %e, "ライブ待機からの放送状態相乗り更新に失敗");
            false
        }
    }
}

/// ライブ待機ポーラーが取得した `MetaSnapshot` を、フィード台帳（`ingested = 1` の行のみ）へ
/// 単調時刻ガード付きで相乗り反映する（FR-96、仕様決定 EB）。
/// ボット判定・一時制限応答（`LOGIN_REQUIRED` / `ERROR`）時は直前状態を保護し、変更があれば `true` を返す。
pub(crate) fn sync_feed_from_snapshot(
    db: &Db,
    video_id: &str,
    snap: &MetaSnapshot,
    now_ms: i64,
) -> bool {
    let kind_opt = classify_kind(snap);
    sync_feed_with_kind(db, video_id, snap, kind_opt, now_ms)
}

/// 現在の epoch ミリ秒。登録時刻と期限判定に使う。
pub fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `livewait://changed` の送出。コマンド側の登録・解除でも同じ
/// ペイロードで通知する。対象が分かる場合は video_id を載せる。
pub fn emit_changed(events: &dyn EventSink, video_id: Option<&str>) {
    let payload = LiveWaitChanged {
        video_id: video_id.map(|s| s.to_string()),
    };
    emit_event(events, AppEvent::LiveWaitChanged(payload));
}

/// `livewait://status` の送出。開始・終了・自動解除・劣化をトーストへ流す。
pub fn emit_status(events: &dyn EventSink, video_id: Option<&str>, level: &str, message: String) {
    let payload = LiveWaitStatus {
        video_id: video_id.map(|s| s.to_string()),
        level: level.to_string(),
        message,
    };
    emit_event(events, AppEvent::LiveWaitStatus(payload));
}

/// 項目ごとの次回予定と連続失敗数（プロセス内状態。DB には持たない）。
#[derive(Default)]
struct WaitSchedule {
    /// 次回ポーリング時刻。未設定は即時対象。
    next_at: Option<Instant>,
    consecutive_failures: u32,
    /// 劣化通知を出した状態か（復帰通知の重複抑止）。
    degraded: bool,
}

/// ライブ待機のポーラー（仕様決定 BT(4)(5)・ED）。`run` を起動時に spawn する。
/// 待機リストは DB へ write-through するため再起動でそのまま復元される。
pub struct LiveWaitPoller {
    db: Db,
    events: Option<Arc<dyn EventSink>>,
    players: Option<Arc<PlayerManager>>,
    ytapi: Arc<YtApi>,
    innertube: Arc<InnerTube>,
    twitch: std::sync::OnceLock<Arc<crate::twitch_session::TwitchHelixSession>>,
    /// video_id → 次回ポーリング予定と失敗回数。
    sched: Mutex<HashMap<String, WaitSchedule>>,
    /// 新規登録時に即時巡回を起こすための通知。
    wake: Notify,
    #[cfg(test)]
    test_skip_network: bool,
    #[cfg(test)]
    test_fail_wait_get: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_fail_wait_remove: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_wake_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    test_poll_count: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    test_wake_now_count: std::sync::atomic::AtomicUsize,
}

impl LiveWaitPoller {
    pub fn new(
        db: Db,
        events: Arc<dyn EventSink>,
        players: Arc<PlayerManager>,
        ytapi: Arc<YtApi>,
        innertube: Arc<InnerTube>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            events: Some(events),
            players: Some(players),
            ytapi,
            innertube,
            twitch: std::sync::OnceLock::new(),
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            #[cfg(test)]
            test_skip_network: false,
            #[cfg(test)]
            test_fail_wait_get: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_fail_wait_remove: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            test_wake_now_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_test(db: Db, ytapi: Arc<YtApi>, innertube: Arc<InnerTube>) -> Arc<Self> {
        Arc::new(Self {
            db,
            events: None,
            players: None,
            ytapi,
            innertube,
            twitch: std::sync::OnceLock::new(),
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            test_skip_network: false,
            test_fail_wait_get: std::sync::atomic::AtomicBool::new(false),
            test_fail_wait_remove: std::sync::atomic::AtomicBool::new(false),
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            test_wake_now_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_test_no_net(
        db: Db,
        ytapi: Arc<YtApi>,
        innertube: Arc<InnerTube>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            events: None,
            players: None,
            ytapi,
            innertube,
            twitch: std::sync::OnceLock::new(),
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            test_skip_network: true,
            test_fail_wait_get: std::sync::atomic::AtomicBool::new(false),
            test_fail_wait_remove: std::sync::atomic::AtomicBool::new(false),
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            test_wake_now_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Twitch Helix 認証セッションを注入する（`C-07` 遵守のため上位層から設定）。
    pub fn set_twitch_session(&self, session: Arc<crate::twitch_session::TwitchHelixSession>) {
        let _ = self.twitch.set(session);
    }

    fn emit_changed_opt(&self, video_id: Option<&str>) {
        if let Some(events) = &self.events {
            emit_changed(events.as_ref(), video_id);
        }
    }

    fn emit_status_opt(&self, video_id: Option<&str>, level: &str, message: String) {
        if let Some(events) = &self.events {
            emit_status(events.as_ref(), video_id, level, message);
        }
    }

    fn emit_kind_updated_opt(&self, count: usize) {
        if let Some(events) = &self.events {
            emit_event(
                events.as_ref(),
                AppEvent::FeedKindUpdated(FeedNewItems { count }),
            );
        }
    }

    /// 新規登録などでスケジュールを即時回したいときに呼ぶ。
    /// 次回予定は変えない（登録直後の項目はスケジュール未登録＝即時対象）。
    pub fn wake_now(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.test_wake_now_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.wake.notify_one();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_wake_now_count(&self) -> usize {
        self.test_wake_now_count
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// メインループ。イベント駆動で期限の来た項目を順次ポーリングする（Phase 2A / Issue #239）。
    /// ループ先頭で `Notified::enable()` を張ってから `poll_due` と次回待機時間を算出して
    /// Lost Wakeup を防止する。待機 0 件時のみ無期限待機し、対象あり時は `MAX_SLEEP`（5 分）上限で眠る。
    pub async fn run(self: Arc<Self>, mut shutdown: ShutdownToken) {
        let mut first = true;
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !first {
                crate::util::perf::log_wakeup("LiveWaitPoller");
                #[cfg(test)]
                self.test_wake_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            first = false;

            self.poll_due().await;
            let next_wait = self.next_sleep_duration(Instant::now());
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

    /// 次の巡回までの待機時間を算出する。待機対象 0 件なら `None`（無期限待機）。
    fn next_sleep_duration(&self, now: Instant) -> Option<Duration> {
        let waits = match self.db.live_wait_list() {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "次回巡回時刻の算出で待機一覧読み込みに失敗");
                return Some(DB_RETRY_WAIT);
            }
        };
        if waits.is_empty() {
            return None;
        }
        let sched = lock(&self.sched);
        let min_wait = waits
            .iter()
            .map(|w| match sched.get(&w.video_id).and_then(|s| s.next_at) {
                Some(t) => t.saturating_duration_since(now),
                None => Duration::ZERO,
            })
            .min()
            .unwrap_or(MAX_SLEEP);
        Some(min_wait.min(MAX_SLEEP))
    }

    /// DB に待機項目が残っているか確認する。
    /// `Ok(None)` のみ `sched` から除去し、一時 `Err` 時は `next_at` を `DB_RETRY_WAIT` へ
    /// 先送りしてビジーループを防止する。
    fn ensure_wait_exists(&self, video_id: &str) -> bool {
        let res = {
            #[cfg(test)]
            if self
                .test_fail_wait_get
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                Err(crate::db::DbError::Poisoned)
            } else {
                self.db.live_wait_get(video_id)
            }
            #[cfg(not(test))]
            self.db.live_wait_get(video_id)
        };
        match res {
            Ok(Some(_)) => true,
            Ok(None) => {
                lock(&self.sched).remove(video_id);
                false
            }
            Err(e) => {
                tracing::warn!(
                    video_id = %video_id,
                    error = %e,
                    "待機項目の存在確認に失敗したため再試行へ先送りします"
                );
                lock(&self.sched)
                    .entry(video_id.to_string())
                    .or_default()
                    .next_at = Some(Instant::now() + DB_RETRY_WAIT);
                false
            }
        }
    }

    /// 期限の来た項目をすべて処理する。
    pub(crate) async fn poll_due(&self) {
        let waits = match self.db.live_wait_list() {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "待機一覧の読み込みに失敗");
                return;
            }
        };
        let now = Instant::now();
        let due: Vec<LiveWait> = {
            let sched = lock(&self.sched);
            waits
                .into_iter()
                .filter(|w| {
                    sched
                        .get(&w.video_id)
                        .and_then(|s| s.next_at)
                        .is_none_or(|t| t <= now)
                })
                .collect()
        };
        let mut active_due: Vec<LiveWait> = Vec::with_capacity(due.len());
        let now_ms = epoch_ms();
        for wait in due {
            // ポーリング中に解除される場合に備えて、処理直前に存在と期限を確認する
            if !self.ensure_wait_exists(&wait.video_id) {
                continue;
            }
            if is_expired(now_ms, wait.scheduled_start_ms, wait.registered_ms) {
                self.remove_wait(
                    &wait,
                    "info",
                    format!(
                        "開始予定を 24 時間超えても開始されなかったため待機を解除しました: {}",
                        wait.title
                    ),
                );
                continue;
            }
            active_due.push(wait);
        }

        #[cfg(test)]
        if self.test_skip_network {
            for wait in &active_due {
                self.test_poll_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.reschedule(&wait.video_id, POLL_BASE_MS);
            }
            return;
        }

        let (yt_due, tw_due): (Vec<LiveWait>, Vec<LiveWait>) =
            active_due.into_iter().partition(|w| {
                crate::model::service_kind_for_media_id(&w.video_id)
                    != Some(crate::model::ServiceKind::Twitch)
            });

        if !tw_due.is_empty() {
            self.poll_twitch_due(&tw_due).await;
        }

        for chunk in yt_due.chunks(VIDEOS_BATCH_MAX) {
            if self.ytapi.can_use(QuotaBucket::Shared) {
                let ids: Vec<&str> = chunk.iter().map(|w| w.video_id.as_str()).collect();
                match self.ytapi.videos_list(&ids).await {
                    Ok(map) => {
                        for wait in chunk {
                            if !self.ensure_wait_exists(&wait.video_id) {
                                continue;
                            }
                            let item_now_ms = epoch_ms();
                            match map.get(&wait.video_id) {
                                Some(item) => {
                                    self.after_success(wait);
                                    if sync_feed_with_kind(
                                        &self.db,
                                        &wait.video_id,
                                        &item.meta,
                                        item.classify_kind_for_refresh(),
                                        item_now_ms,
                                    ) {
                                        self.emit_kind_updated_opt(1);
                                    }
                                    self.handle_broadcast_outcome(wait, &item.meta, item_now_ms)
                                        .await;
                                }
                                None => {
                                    // HTTP 200 応答からの単発欠落では live_wait 削除も
                                    // videos.broadcast_state クリアも行わず次回へ回す（ガード 3）。
                                    self.reschedule(&wait.video_id, POLL_BASE_MS);
                                }
                            }
                        }
                        continue;
                    }
                    Err(e) => {
                        let _ = e.should_fallback();
                    }
                }
            }
            self.poll_chunk_innertube(chunk).await;
        }
    }

    async fn poll_twitch_due(&self, waits: &[LiveWait]) {
        let Some(session) = self.twitch.get() else {
            for wait in waits {
                self.reschedule(&wait.video_id, POLL_BASE_MS);
            }
            return;
        };
        let mut by_uid: Vec<(&LiveWait, String)> = Vec::new();
        let mut by_login: Vec<(&LiveWait, String)> = Vec::new();
        for wait in waits {
            if let Some(crate::model::ChannelKey::TwitchUser(uid)) = wait
                .channel_id
                .as_deref()
                .and_then(crate::model::ChannelKey::parse)
            {
                by_uid.push((wait, uid));
            } else if let Some(crate::model::MediaId::TwitchLive(login)) =
                crate::model::MediaId::parse(&wait.video_id)
            {
                by_login.push((wait, login));
            } else {
                self.reschedule(&wait.video_id, POLL_BASE_MS);
            }
        }

        if !by_uid.is_empty() {
            let ids: Vec<String> = by_uid.iter().map(|(_, uid)| uid.clone()).collect();
            let res = session
                .call_with_refresh(|helix, auth| {
                    let list = ids.clone();
                    async move {
                        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
                        helix.get_streams_by_user_ids(&auth, &refs).await
                    }
                })
                .await;
            match res {
                Ok(streams) => {
                    let live_by_uid: HashMap<String, String> = streams
                        .into_iter()
                        .filter(|s| s.is_live())
                        .map(|s| (s.user_id, s.user_login))
                        .collect();
                    for (wait, uid) in &by_uid {
                        if !self.ensure_wait_exists(&wait.video_id) {
                            continue;
                        }
                        self.after_success(wait);
                        if let Some(live_login) = live_by_uid.get(uid) {
                            let play_id =
                                crate::model::MediaId::TwitchLive(live_login.clone()).to_string();
                            self.on_live_with_play_id(wait, &play_id).await;
                        } else {
                            self.reschedule(&wait.video_id, POLL_BASE_MS);
                        }
                    }
                }
                Err(err) => {
                    let remaining_login: Vec<&LiveWait> =
                        by_login.iter().map(|(w, _)| *w).collect();
                    let uid_waits: Vec<&LiveWait> = by_uid.iter().map(|(w, _)| *w).collect();
                    self.handle_twitch_wait_error(&uid_waits, &err);
                    if Self::is_global_twitch_wait_error(&err) {
                        self.handle_twitch_wait_error(&remaining_login, &err);
                        return;
                    }
                }
            }
        }

        if !by_login.is_empty() {
            let logins: Vec<String> = by_login.iter().map(|(_, l)| l.clone()).collect();
            let res = session
                .call_with_refresh(|helix, auth| {
                    let list = logins.clone();
                    async move {
                        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
                        helix.get_streams_by_user_logins(&auth, &refs).await
                    }
                })
                .await;
            match res {
                Ok(streams) => {
                    let live_logins: HashMap<String, String> = streams
                        .into_iter()
                        .filter(|s| s.is_live())
                        .map(|s| {
                            let key = s.user_login.clone();
                            (key, s.user_login)
                        })
                        .collect();
                    for (wait, login) in &by_login {
                        if !self.ensure_wait_exists(&wait.video_id) {
                            continue;
                        }
                        self.after_success(wait);
                        if let Some(live_login) = live_logins.get(login) {
                            let play_id =
                                crate::model::MediaId::TwitchLive(live_login.clone()).to_string();
                            self.on_live_with_play_id(wait, &play_id).await;
                        } else {
                            self.reschedule(&wait.video_id, POLL_BASE_MS);
                        }
                    }
                }
                Err(err) => {
                    let login_waits: Vec<&LiveWait> = by_login.iter().map(|(w, _)| *w).collect();
                    self.handle_twitch_wait_error(&login_waits, &err);
                }
            }
        }
    }

    fn is_global_twitch_wait_error(err: &crate::twitch_session::TwitchSessionError) -> bool {
        use crate::twitch::helix::HelixError;
        use crate::twitch_session::TwitchSessionError;
        err.is_auth_unavailable()
            || matches!(
                err,
                TwitchSessionError::Auth(_)
                    | TwitchSessionError::Helix(
                        HelixError::RateLimited { .. }
                            | HelixError::CircuitOpen { .. }
                            | HelixError::Unauthorized
                            | HelixError::InvalidCredential
                    )
            )
    }

    fn handle_twitch_wait_error(
        &self,
        waits: &[&LiveWait],
        err: &crate::twitch_session::TwitchSessionError,
    ) {
        use crate::twitch::helix::HelixError;
        use crate::twitch_session::TwitchSessionError;
        let delay_ms = match err {
            TwitchSessionError::Helix(
                HelixError::RateLimited { retry_after_secs }
                | HelixError::CircuitOpen { retry_after_secs },
            ) => (*retry_after_secs as i64)
                .saturating_mul(1000)
                .max(POLL_SHORT_MS),
            _ => POLL_BASE_MS,
        };
        if err.is_auth_unavailable() {
            tracing::info!(error = %err, "Twitch 未接続のためライブ待機確認を先送り");
            for wait in waits {
                self.reschedule(&wait.video_id, delay_ms);
            }
        } else {
            for wait in waits {
                self.after_failure(wait, err.to_string());
                if delay_ms > POLL_BASE_MS {
                    self.reschedule(&wait.video_id, delay_ms);
                }
            }
        }
    }

    async fn poll_chunk_innertube(&self, chunk: &[LiveWait]) {
        for wait in chunk {
            if !self.ensure_wait_exists(&wait.video_id) {
                continue;
            }
            self.poll_one_innertube(wait).await;
        }
    }

    /// 1 項目の InnerTube ポーリング。自動解除 → 放送状態の分類 → 遷移処理の順。
    async fn poll_one_innertube(&self, wait: &LiveWait) {
        let now_ms = epoch_ms();
        if is_expired(now_ms, wait.scheduled_start_ms, wait.registered_ms) {
            self.remove_wait(
                wait,
                "info",
                format!(
                    "開始予定を 24 時間超えても開始されなかったため待機を解除しました: {}",
                    wait.title
                ),
            );
            return;
        }
        match self.innertube.meta_snapshot(&wait.video_id).await {
            Err(e) => self.after_failure(wait, e.to_string()),
            Ok(snap) => {
                // `meta_snapshot` 待機中に解除された可能性があるため、状態更新・通知前に再確認する
                if !self.ensure_wait_exists(&wait.video_id) {
                    return;
                }
                self.after_success(wait);
                if sync_feed_from_snapshot(&self.db, &wait.video_id, &snap, now_ms) {
                    self.emit_kind_updated_opt(1);
                }
                self.handle_broadcast_outcome(wait, &snap, now_ms).await;
            }
        }
    }

    async fn handle_broadcast_outcome(&self, wait: &LiveWait, snap: &MetaSnapshot, now_ms: i64) {
        match classify_broadcast(&snap.broadcast) {
            WaitBroadcast::Live => self.on_live(wait).await,
            WaitBroadcast::Ended => self.remove_wait(
                wait,
                "info",
                format!("配信は終了しています（待機を解除しました）: {}", wait.title),
            ),
            WaitBroadcast::Upcoming { scheduled_ms } => {
                // 予定変更へ追随する（表示の予定時刻と直前窓の判定がずれないよう保存値を更新）
                if scheduled_ms != wait.scheduled_start_ms {
                    if let Err(e) = self
                        .db
                        .live_wait_set_scheduled(&wait.video_id, scheduled_ms)
                    {
                        tracing::warn!(error = %e, "待機の予定時刻更新に失敗");
                    } else {
                        self.emit_changed_opt(Some(&wait.video_id));
                    }
                }
                self.reschedule(&wait.video_id, next_poll_ms(now_ms, scheduled_ms));
            }
            WaitBroadcast::NotBroadcast => {
                // 放送詳細を失った異常系（中止・非公開化などの可能性）。
                // 項目は残して定間隔で追い、自動解除期限の掃除に委ねる
                self.reschedule(&wait.video_id, POLL_BASE_MS);
            }
        }
    }

    /// 開始検出（仕様決定 BT(3)）。待機を解除してから動作へ移る。
    /// `play` は新規インスタンスの自動再生、`notify` はトースト通知のみ。
    async fn on_live(&self, wait: &LiveWait) {
        self.on_live_with_play_id(wait, &wait.video_id).await;
    }

    /// 待機 DB 行は元の `wait.video_id` で解除しつつ、Twitch `login` 変更時は最新 `play_video_id` で再生する。
    async fn on_live_with_play_id(&self, wait: &LiveWait, play_video_id: &str) {
        if !matches!(self.remove_entry(&wait.video_id), Ok(true)) {
            return;
        }
        let action = wait_action_of(self.db.setting_get(SETTING_LIVE_WAIT_ACTION).ok().flatten());
        match action {
            WaitAction::Play => match self.auto_play_with_id(wait, play_video_id).await {
                Ok(()) => self.emit_status_opt(
                    Some(&wait.video_id),
                    "info",
                    format!("配信開始を検出し、自動再生を開始しました: {}", wait.title),
                ),
                Err(e) => self.emit_status_opt(
                    Some(&wait.video_id),
                    "warn",
                    format!(
                        "配信開始を検出しましたが自動再生に失敗しました: {}（{}）",
                        wait.title, e
                    ),
                ),
            },
            WaitAction::Notify => self.emit_status_opt(
                Some(&wait.video_id),
                "info",
                format!("配信が始まりました: {}", wait.title),
            ),
        }
    }

    /// 新規インスタンスでの自動再生。`play_video` と同じ解決順（`quality.format`）で起動引数を作る。
    /// レジューム位置は使わない（配信は先頭・ライブ端で開く）。
    async fn auto_play_with_id(
        &self,
        wait: &LiveWait,
        play_video_id: &str,
    ) -> Result<(), crate::mpv::MpvError> {
        let global = self
            .db
            .setting_get(crate::yt::SETTING_QUALITY_FORMAT)
            .ok()
            .flatten();
        let ytdl_format = crate::yt::resolve_launch_format(None, global);
        let Some(players) = &self.players else {
            return Ok(());
        };
        players
            .play_with_channel_hint(
                play_video_id,
                0.0,
                ytdl_format,
                Some(crate::mpv::HistoryChannelHint {
                    channel_id: wait.channel_id.as_deref(),
                    channel_title: wait.channel_title.as_deref(),
                    fallback_title: Some(&wait.title),
                }),
            )
            .await
            .map(|_| ())
    }

    /// 待機解除＋一覧変更通知。
    /// `Err` 時は `sched` を消さず `DB_RETRY_WAIT` へ先送りし、通知しない。
    /// `Ok(true)`（実際に DB から削除できた場合）のみ一覧変更通知を送出する。
    fn remove_entry(&self, video_id: &str) -> Result<bool, crate::db::DbError> {
        let res = {
            #[cfg(test)]
            if self
                .test_fail_wait_remove
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                Err(crate::db::DbError::Poisoned)
            } else {
                self.db.live_wait_remove(video_id)
            }
            #[cfg(not(test))]
            self.db.live_wait_remove(video_id)
        };
        match res {
            Ok(removed) => {
                lock(&self.sched).remove(video_id);
                if removed {
                    self.emit_changed_opt(Some(video_id));
                }
                Ok(removed)
            }
            Err(e) => {
                tracing::warn!(
                    video_id = %video_id,
                    error = %e,
                    "待機項目の削除に失敗したため再試行へ先送りします"
                );
                lock(&self.sched)
                    .entry(video_id.to_string())
                    .or_default()
                    .next_at = Some(Instant::now() + DB_RETRY_WAIT);
                Err(e)
            }
        }
    }

    /// 解除＋一覧変更通知＋状態通知のまとめ（終了・自動解除の出口）。
    fn remove_wait(&self, wait: &LiveWait, level: &str, message: String) {
        if matches!(self.remove_entry(&wait.video_id), Ok(true)) {
            self.emit_status_opt(Some(&wait.video_id), level, message);
        }
    }

    /// 次回予定の設定。
    fn reschedule(&self, video_id: &str, delay_ms: i64) {
        let mut sched = lock(&self.sched);
        sched.entry(video_id.to_string()).or_default().next_at =
            Some(Instant::now() + Duration::from_millis(u64::try_from(delay_ms).unwrap_or(0)));
    }

    /// 取得成功時の失敗カウンタ整理と復帰通知。
    fn after_success(&self, wait: &LiveWait) {
        let was_degraded = {
            let mut sched = lock(&self.sched);
            let s = sched.entry(wait.video_id.clone()).or_default();
            s.consecutive_failures = 0;
            let was = s.degraded;
            s.degraded = false;
            was
        };
        if was_degraded {
            self.emit_status_opt(
                Some(&wait.video_id),
                "info",
                format!("配信待機の状態確認が復帰しました: {}", wait.title),
            );
        }
    }

    /// 取得失敗後の再スケジュールと劣化通知。
    fn after_failure(&self, wait: &LiveWait, message: String) {
        tracing::warn!(
            video_id = %wait.video_id,
            error = %message,
            "待機中動画の放送状態確認に失敗"
        );
        self.reschedule(&wait.video_id, POLL_BASE_MS);
        let emit = {
            let mut sched = lock(&self.sched);
            let s = sched.entry(wait.video_id.clone()).or_default();
            s.consecutive_failures += 1;
            // 閾値到達時のみ通知（連続失敗ごとに送ると通知が洪水になる）
            if s.consecutive_failures == FAIL_NOTIFY_THRESHOLD {
                s.degraded = true;
                true
            } else {
                false
            }
        };
        if emit {
            self.emit_status_opt(
                Some(&wait.video_id),
                "warn",
                format!(
                    "配信待機の状態確認が連続して失敗しています: {}（{}）",
                    wait.title, message
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests;
