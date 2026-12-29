//! チャンネル RSS ポーラー（設計書 §2 の `feed` モジュール、§3.2 の feed:// イベント）。
//!
//! YouTube のチャンネル RSS（`https://www.youtube.com/feeds/videos.xml?channel_id=`）
//! を購読チャンネルごとにポーリングし、新着動画を `videos` へ未読（is_read=0）で積む。
//! 更新効率化に ETag / Last-Modified の条件付き取得を使い、更新のないチャンネルは
//! 間隔を伸ばし、失敗が続くチャンネルはバックオフする（間隔の適応化）。
//! ポーリングやパースの失敗は再生を阻害しない（warn ログ＋`feed://status` に留める）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
use tokio::time::Instant;

use crate::db::{Db, PollTarget};
use crate::model::{FeedNewItems, FeedReadUpdated, FeedStatus};
use crate::ports::{emit_event, AppEvent, EventSink, NotifierPort};
use crate::util::http::{read_bounded_text, BoundedReadError};
use crate::util::shorts_cache::{ShortsProbeCache, ShortsProbeStatus, SHORTS_PROBE_CONCURRENCY};
use crate::util::{lock, ShutdownToken};

/// 新規動画投入時にメタ遅延解決ワーカーを起こすためのコールバック型。
/// `feed` → `metaresolve` の直接依存を避けて上位層から注入する。
pub type MetaWakeHook = Arc<dyn Fn() + Send + Sync>;

/// チャンネル RSS のエンドポイント（`?channel_id=` を後置）。
const FEED_URL: &str = "https://www.youtube.com/feeds/videos.xml";
/// チャンネル RSS 応答の上限（4 MiB、CWE-400 対策）。
const MAX_FEED_BODY_BYTES: usize = 4 * 1024 * 1024;
/// 1 回の取得の上限時間。
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// DB 読み取り一時失敗時の再試行間隔。
const DB_RETRY_WAIT: Duration = Duration::from_secs(30);
/// PC サスペンド復帰対策の最大スリープ上限（Phase 2A / Issue #239: 15 分）。
pub(crate) const MAX_SLEEP: Duration = Duration::from_secs(15 * 60);
/// 新着が見つかった（または初回取得した）チャンネルの基本間隔。
const BASE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// 新着なしで伸ばしていく間隔の上限。
const IDLE_MAX: Duration = Duration::from_secs(60 * 60);
/// 新着なしのたびの伸長率（×1.5）。
const IDLE_GROW_NUM: u32 = 3;
const IDLE_GROW_DEN: u32 = 2;
/// 連続失敗時の再試行間隔の底（5 分から倍々で FAIL_MAX まで）。
const FAIL_BASE: Duration = Duration::from_secs(5 * 60);
const FAIL_MAX: Duration = Duration::from_secs(60 * 60);
/// この回数以上の連続失敗で `feed://status` へ劣化を通知する。
const FAIL_NOTIFY_THRESHOLD: u32 = 2;
/// `FeedPoller::poll_due` の有界並列上限（CORE-OPT-06: 4、最大 6）。
const POLL_CONCURRENCY: usize = 4;
/// 同一巡回内で HTTP 429/503 を初回検知した後の直列減速間隔。
const THROTTLE_SERIAL_DELAY: Duration = Duration::from_secs(1);
/// 直列減速中も HTTP 429/503 が継続してバックオフ中断した残タスクの先送り時間。
const THROTTLE_ABORT_BACKOFF: Duration = FAIL_BASE;
/// shorts 判定の URL 先頭（video_id を後置）。
const SHORTS_URL: &str = "https://www.youtube.com/shorts/";

/// 設定キー: フィード一覧に shorts 項目を含めるか（FR-23、仕様決定 AP）。
pub const SETTING_FEED_SHOW_SHORTS: &str = "feed.show_shorts";
/// 設定キー: フィード更新後の新着検出でデスクトップ通知するか（FR-58、仕様決定 CI）。
pub(crate) const SETTING_FEED_NOTIFY_NEW: &str = "feed.notify_new";
/// 設定キー: 再生済みの項目を既読にする自動既読（FR-64、仕様決定 CO）。
pub(crate) const SETTING_FEED_AUTO_READ_PLAYED: &str = "feed.auto_read_played";
/// 設定キー: N 日経過で既読にする自動既読（FR-64、仕様決定 CO）。0 は無効。
pub(crate) const SETTING_FEED_AUTO_READ_DAYS: &str = "feed.auto_read_days";

/// `feed.show_shorts` の保存値を解釈する（FR-23、仕様決定 AP）。
/// `on` / `true` / `1` / `yes`（大小文字・前後空白を許容）だけが表示（true）で、
/// それ以外と未設定は既定の非表示（false）を返す。
/// フロント側の同一解釈は `src/lib/feed-settings.ts` の `feedShowShortsEnabled`。
pub fn feed_show_shorts_enabled(value: Option<String>) -> bool {
    on_off_enabled(value)
}

/// `feed.notify_new` の保存値を解釈する（FR-58、仕様決定 CI）。
/// 受理集合は `feed.show_shorts` と同一で、未設定・その他の値は既定の off（通知しない）。
/// フロント側の同一解釈は `src/lib/feed-settings.ts` の `feedNotifyNewEnabled`。
pub(crate) fn feed_notify_new_enabled(value: Option<String>) -> bool {
    on_off_enabled(value)
}

/// `feed.auto_read_played` の保存値を解釈する（FR-64、仕様決定 CO）。
/// 受理集合は `feed.show_shorts` と同一で、未設定・その他の値は既定の off。
/// フロント側の同一解釈は `src/lib/feed-settings.ts` の `feedAutoReadPlayedEnabled`。
pub(crate) fn feed_auto_read_played_enabled(value: Option<String>) -> bool {
    on_off_enabled(value)
}

/// `feed.auto_read_days` の保存値を解釈する（FR-64、仕様決定 CO）。
/// 1 以上の整数だけを経過日数として受理し、未設定・空・非数・0 以下は
/// 既定の 0（無効）を返す。
/// フロント側の同一解釈は `src/lib/feed-settings.ts` の `feedAutoReadDays`。
pub(crate) fn feed_auto_read_days(value: Option<String>) -> i64 {
    value
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&d| d > 0)
        .unwrap_or(0)
}

/// on/off 系設定値の共有解釈。`on` / `true` / `1` / `yes`
/// （大小文字・前後空白を許容）だけが true で、それ以外と未設定は false。
fn on_off_enabled(value: Option<String>) -> bool {
    crate::util::setting_on_enabled(value)
}

#[derive(Debug, Error)]
pub enum FeedError {
    #[error("フィード取得で HTTP エラー: {0}")]
    Http(#[from] reqwest::Error),
    #[error("フィード応答サイズが上限 ({limit} バイト) を超えました")]
    ResponseTooLarge { limit: usize },
    #[error("フィード応答が異常: status {0}")]
    Status(u16),
    #[error("チャンネルが見つからないか RSS を提供していない")]
    NotFound,
    #[error("フィード XML の解析に失敗: {0}")]
    Parse(String),
    #[error("db: {0}")]
    Db(#[from] crate::db::DbError),
}

impl From<BoundedReadError> for FeedError {
    fn from(err: BoundedReadError) -> Self {
        match err {
            BoundedReadError::Http(e) => FeedError::Http(e),
            BoundedReadError::TooLarge { limit, .. } => FeedError::ResponseTooLarge { limit },
        }
    }
}

/// RSS の `<entry>` 1 件分。
#[derive(Debug, Clone)]
pub struct FeedEntry {
    pub video_id: String,
    pub title: String,
    pub published_at: Option<String>,
    pub thumbnail_url: Option<String>,
}

/// パース済みフィード（チャンネルメタ＋最新エントリ群）。
#[derive(Debug)]
pub struct ParsedFeed {
    pub channel_id: String,
    pub channel_title: String,
    pub entries: Vec<FeedEntry>,
}

/// YouTube チャンネル ID の正規化。チャンネル ID は常に `UC` + 22 文字だが、
/// フィード直下の `yt:channelId` が `UC` プレフィックスなしで返る応答を実測で確認しており
/// （そのまま `?channel_id=` に使うと 404 になる）、欠落していれば補う暫定仕様。
fn normalize_channel_id(id: &str) -> String {
    if id.starts_with("UC") {
        id.to_string()
    } else {
        format!("UC{id}")
    }
}

/// `media:thumbnail` の URL が想定ホスト（YouTube / Twitch 公式画像 CDN）かを確認する。
fn is_allowed_thumbnail(url: &str) -> bool {
    crate::model::is_allowed_thumbnail_url(url)
}

/// Atom XML をパースする。YouTube のチャンネルフィードは固定構造
/// （feed > yt:channelId, author > name, entry*）なので名前空間問わず
/// ローカル名で拾う。未知のエントリフィールドは無視する。
pub fn parse_atom(xml: &str) -> Result<ParsedFeed, FeedError> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| FeedError::Parse(e.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "feed" {
        return Err(FeedError::Parse("ルート要素が feed ではありません".into()));
    }
    let child_text = |node: &roxmltree::Node, name: &str| -> Option<String> {
        node.children()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .and_then(|n| n.text().map(|t| t.trim().to_string()))
            .filter(|t| !t.is_empty())
    };
    let root_channel_id = child_text(&root, "channelId");
    let mut entries = Vec::new();
    // entry 直下の yt:channelId は UC プレフィックス付きで安定しているため優先する
    let mut entry_channel_id: Option<String> = None;
    for e in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "entry")
    {
        let Some(video_id) = child_text(&e, "videoId") else {
            continue;
        };
        let Some(title) = child_text(&e, "title") else {
            continue;
        };
        if entry_channel_id.is_none() {
            entry_channel_id = child_text(&e, "channelId");
        }
        // media:group > media:thumbnail の url 属性（許可ホストのみ採用）
        let thumbnail_url = e
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "group")
            .and_then(|g| {
                g.children()
                    .find(|n| n.is_element() && n.tag_name().name() == "thumbnail")
                    .and_then(|t| t.attribute("url").map(|s| s.to_string()))
            })
            .filter(|u| is_allowed_thumbnail(u));
        entries.push(FeedEntry {
            video_id,
            title,
            published_at: child_text(&e, "published")
                .and_then(|raw| crate::util::iso8601_ms(&raw).map(crate::util::iso_utc)),
            thumbnail_url,
        });
    }
    let channel_id = entry_channel_id
        .or(root_channel_id)
        .map(|id| normalize_channel_id(&id))
        .ok_or_else(|| FeedError::Parse("yt:channelId がありません".into()))?;
    // <author><name> はフィード直下のものを採る（entry 内の author は無視）
    let channel_title = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "author")
        .and_then(|a| child_text(&a, "name"))
        .unwrap_or_else(|| channel_id.clone());
    Ok(ParsedFeed {
        channel_id,
        channel_title,
        entries,
    })
}

/// 条件付き取得の結果。
pub enum FetchOutcome {
    /// 304。本文なし。
    NotModified,
    /// 200。パース済み本文と新しい条件付き取得メタ。
    Parsed {
        feed: ParsedFeed,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// 1 チャンネル分の RSS を条件付き取得してパースする。
pub async fn fetch_feed(
    client: &reqwest::Client,
    channel_id: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<FetchOutcome, FeedError> {
    fetch_feed_from_url(client, FEED_URL, channel_id, etag, last_modified).await
}

async fn fetch_feed_from_url(
    client: &reqwest::Client,
    base_url: &str,
    channel_id: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<FetchOutcome, FeedError> {
    let mut req = client
        .get(base_url)
        .query(&[("channel_id", channel_id)])
        .timeout(HTTP_TIMEOUT);
    if let Some(v) = etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, v);
    }
    if let Some(v) = last_modified {
        req = req.header(reqwest::header::IF_MODIFIED_SINCE, v);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let content_len = resp.content_length();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        crate::util::perf::log_http_rx("feed_rss", status.as_u16(), content_len, 0);
        return Ok(FetchOutcome::NotModified);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(FeedError::NotFound);
    }
    if !status.is_success() {
        return Err(FeedError::Status(status.as_u16()));
    }
    let headers = resp.headers();
    let etag = headers
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = read_bounded_text(resp, MAX_FEED_BODY_BYTES).await?;
    crate::util::perf::log_http_rx("feed_rss", status.as_u16(), content_len, body.len());
    Ok(FetchOutcome::Parsed {
        feed: parse_atom(&body)?,
        etag,
        last_modified,
    })
}

/// 間隔の適応化（実装計画 Phase 4）。現在間隔・連続失敗数・新着有無から次回間隔を決める。
/// - 失敗が続く間は 5 分から倍々にバックオフ（上限 60 分）
/// - 新着があれば基本間隔（15 分）に戻す
/// - 新着なしは 1.5 倍ずつ伸ばす（上限 60 分）
pub fn next_interval(current: Duration, consecutive_failures: u32, found_new: bool) -> Duration {
    if consecutive_failures > 0 {
        let shift = consecutive_failures.saturating_sub(1).min(4);
        return (FAIL_BASE * 2u32.saturating_pow(shift)).min(FAIL_MAX);
    }
    if found_new {
        return BASE_INTERVAL;
    }
    (current * IDLE_GROW_NUM / IDLE_GROW_DEN).min(IDLE_MAX)
}

/// チャンネルごとのポーリング状態（永続化するのは etag / last_modified のみで、
/// 間隔と失敗回数はプロセス内状態とする）。
struct ChannelSchedule {
    next_at: Instant,
    interval: Duration,
    consecutive_failures: u32,
    /// 劣化通知を送った状態か（復帰通知の重複抑止）。
    degraded: bool,
}

impl Default for ChannelSchedule {
    fn default() -> Self {
        Self {
            next_at: Instant::now(),
            interval: BASE_INTERVAL,
            consecutive_failures: 0,
            degraded: false,
        }
    }
}

/// Twitch `/streams` 巡回の既定間隔（2 分）。
const TWITCH_STREAM_POLL_INTERVAL: Duration = Duration::from_secs(120);
/// Twitch `/videos`（アーカイブ VOD）巡回の既定間隔（10 分）。
const TWITCH_VOD_POLL_INTERVAL: Duration = Duration::from_secs(600);
/// Twitch 認証未接続・復号不可時の再確認間隔（5 分）。
const TWITCH_AUTH_BACKOFF: Duration = Duration::from_secs(300);
/// Twitch 1 チャンネルあたり取得する最新アーカイブ VOD 件数。
const TWITCH_VOD_FETCH_FIRST: usize = 20;

struct OwnedTwitchLive {
    video_id: String,
    channel_id: String,
    channel_title: String,
    title: String,
    thumbnail_url: Option<String>,
    published_at: Option<String>,
    broadcast_start_ms: Option<i64>,
}

struct OwnedTwitchVod {
    video_id: String,
    channel_id: String,
    channel_title: String,
    title: String,
    thumbnail_url: Option<String>,
    published_at: Option<String>,
}

fn is_global_twitch_poll_error(err: &crate::twitch_session::TwitchSessionError) -> bool {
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

#[derive(Default)]
struct TwitchPollSchedule {
    next_streams_at: Option<Instant>,
    vod_next_at: HashMap<String, Instant>,
    /// 未認証・レート制限・サーキット開放中の全体バックオフ期限（ビジーループ防止）。
    backoff_until: Option<Instant>,
    auth_warned: bool,
}

/// 購読フィードのポーラー。`run` を起動時に spawn する。
pub struct FeedPoller {
    db: Db,
    events: Option<Arc<dyn EventSink>>,
    notifier: Option<Arc<dyn NotifierPort>>,
    on_new_videos: Option<MetaWakeHook>,
    twitch: std::sync::OnceLock<Arc<crate::twitch_session::TwitchHelixSession>>,
    twitch_sched: Mutex<TwitchPollSchedule>,
    /// 購読コマンドからの初回取得にも使い回す共有クライアント。
    pub client: reqwest::Client,
    /// shorts 判定用クライアント（仕様決定 V）。非 short は /watch へ 303 で
    /// 転送されるため、リダイレクトを追跡しないクライアントで先頭応答を見る。
    detect_client: reqwest::Client,
    /// `MetaResolver` と共用する有界 TTL Shorts プローブキャッシュ（CORE-OPT-06）。
    shorts_cache: Arc<ShortsProbeCache>,
    sched: Mutex<HashMap<String, ChannelSchedule>>,
    /// subscribe 時に即座に巡回を起こすための通知。
    wake: Notify,
    #[cfg(test)]
    test_skip_http: bool,
    #[cfg(test)]
    test_feed_base_url: Option<String>,
    #[cfg(test)]
    test_shorts_base_url: Option<String>,
    #[cfg(test)]
    test_throttle_delay: Duration,
    #[cfg(test)]
    test_fail_channel_get: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_wake_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    test_poll_count: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    test_wake_twitch_count: std::sync::atomic::AtomicUsize,
}

/// shorts 判定 1 件あたりの上限時間。
const SHORTS_TIMEOUT: Duration = Duration::from_secs(8);

/// `poll_due` 巡回レベルの HTTP 429/503 スロットル状態（CORE-OPT-06）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CycleThrottle {
    /// 通常（有界並列 `POLL_CONCURRENCY`）。
    Normal,
    /// HTTP 429/503 初回検知後の直列減速モード（同時実行 1 + 間隔待機）。
    SerialSlowdown,
    /// 直列減速中も HTTP 429/503 が継続したため残タスクをバックオフ中断。
    Aborted,
}

impl FeedPoller {
    pub fn new(
        db: Db,
        events: Arc<dyn EventSink>,
        notifier: Arc<dyn NotifierPort>,
        on_new_videos: MetaWakeHook,
        http: crate::util::http::HttpClients,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            events: Some(events),
            notifier: Some(notifier),
            on_new_videos: Some(on_new_videos),
            twitch: std::sync::OnceLock::new(),
            twitch_sched: Mutex::new(TwitchPollSchedule::default()),
            client: http.standard,
            detect_client: http.no_redirect,
            shorts_cache: ShortsProbeCache::shared(),
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            #[cfg(test)]
            test_skip_http: false,
            #[cfg(test)]
            test_feed_base_url: None,
            #[cfg(test)]
            test_shorts_base_url: None,
            #[cfg(test)]
            test_throttle_delay: THROTTLE_SERIAL_DELAY,
            #[cfg(test)]
            test_fail_channel_get: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            test_wake_twitch_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_test(db: Db) -> Arc<Self> {
        Self::new_test_inner(db, None)
    }

    #[cfg(test)]
    pub(crate) fn new_test_with_events(db: Db, events: Arc<dyn EventSink>) -> Arc<Self> {
        Self::new_test_inner(db, Some(events))
    }

    #[cfg(test)]
    fn new_test_inner(db: Db, events: Option<Arc<dyn EventSink>>) -> Arc<Self> {
        let http = crate::util::http::HttpClients::new().expect("test HttpClients");
        Arc::new(Self {
            db,
            events,
            notifier: None,
            on_new_videos: None,
            twitch: std::sync::OnceLock::new(),
            twitch_sched: Mutex::new(TwitchPollSchedule::default()),
            client: http.standard,
            detect_client: http.no_redirect,
            shorts_cache: Arc::new(ShortsProbeCache::new()),
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            test_skip_http: true,
            test_feed_base_url: None,
            test_shorts_base_url: None,
            test_throttle_delay: Duration::from_millis(20),
            test_fail_channel_get: std::sync::atomic::AtomicBool::new(false),
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            test_wake_twitch_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Twitch Helix 認証セッションを注入する（`C-07` 遵守のため上位層から設定）。
    pub fn set_twitch_session(&self, session: Arc<crate::twitch_session::TwitchHelixSession>) {
        let _ = self.twitch.set(session);
    }

    /// 新規投入アイテムの shorts 判定をバックグラウンドで起こす（仕様決定 V）。
    /// 購読の初回投入・ポーリング投入の両方から呼び、非同期で `videos.kind` を更新する。
    /// 併せてメタの遅延解決ワーカーを起こし、新規行の投稿日時・放送系 kind を
    /// InnerTube で即座に解決させる（仕様決定 CD・CG）。
    pub fn spawn_kind_detection(&self, video_ids: Vec<String>) {
        let video_ids: Vec<String> = video_ids
            .into_iter()
            .filter(|id| {
                crate::model::service_kind_for_media_id(id)
                    == Some(crate::model::ServiceKind::YouTube)
            })
            .collect();
        if video_ids.is_empty() {
            return;
        }
        // M2 ベンチマーク実行時は RSS 取得と並列の shorts 判定・メタ解決を抑止し、
        // Wire バイト数への非決定的混入を防ぐ。
        if crate::util::perf::enabled()
            && std::env::var_os("YB_PERF_M2_REFRESH").is_some_and(|v| v == "1")
        {
            return;
        }
        let Some(events) = &self.events else {
            return;
        };
        if let Some(wake) = &self.on_new_videos {
            wake();
        }
        let db = self.db.clone();
        let client = self.detect_client.clone();
        let events = Arc::clone(events);
        let shorts_cache = Arc::clone(&self.shorts_cache);
        #[cfg(test)]
        let shorts_base = self
            .test_shorts_base_url
            .clone()
            .unwrap_or_else(|| SHORTS_URL.to_string());
        #[cfg(not(test))]
        let shorts_base = SHORTS_URL.to_string();
        tokio::spawn(async move {
            detect_shorts(
                &client,
                &db,
                events.as_ref(),
                &shorts_cache,
                &shorts_base,
                video_ids,
            )
            .await;
        });
    }

    /// 新規購読などでスケジュールを即時回したいときに呼ぶ。
    /// 次回予定は変えない（初回取得直後のターゲットはスケジュール未登録＝即時対象）。
    pub fn wake_now(&self) {
        self.wake.notify_one();
    }

    /// Twitch 購読一覧の変更直後に YouTube RSS 予定を崩さず Helix `/streams` 巡回だけ即時起床する。
    pub fn wake_twitch_now(&self) {
        let mut tw = lock(&self.twitch_sched);
        tw.next_streams_at = None;
        tw.backoff_until = None;
        #[cfg(any(test, feature = "test-support"))]
        self.test_wake_twitch_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.wake.notify_one();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_wake_twitch_count(&self) -> usize {
        self.test_wake_twitch_count
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 初回購読等で `/videos` を取得済みの Twitch チャンネルの VOD 次回予定を設定し、直後の重複取得を抑止する。
    pub fn mark_twitch_vod_polled(&self, channel_id: &str) {
        lock(&self.twitch_sched).vod_next_at.insert(
            channel_id.to_string(),
            Instant::now() + TWITCH_VOD_POLL_INTERVAL,
        );
    }

    /// データインポート後のランタイム同期（FR-94、仕様決定 DX）。
    /// DB 上の現 `channels` に存在しなくなったスケジュール項目を除去し、
    /// 新しい自動既読設定で `apply_auto_read()` を実行した上で巡回を起こす。
    pub fn sync_after_import(&self) {
        match self.db.channel_poll_targets() {
            Ok(targets) => {
                let live: std::collections::HashSet<String> =
                    targets.into_iter().map(|t| t.channel_id).collect();
                lock(&self.sched).retain(|id, _| live.contains(id));
            }
            Err(e) => {
                tracing::warn!(error = %e, "インポート後の購読一覧取得に失敗");
            }
        }
        match self.db.twitch_channel_poll_targets() {
            Ok(targets) => {
                let live: std::collections::HashSet<String> =
                    targets.into_iter().map(|t| t.channel_id).collect();
                let mut tw = lock(&self.twitch_sched);
                tw.vod_next_at.retain(|id, _| live.contains(id));
                tw.next_streams_at = None;
                tw.backoff_until = None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "インポート後の Twitch 購読一覧取得に失敗");
            }
        }
        self.apply_auto_read();
        self.wake_now();
    }

    /// 手動更新: 対象（全チャンネルまたは指定 1 件）の次回予定を現在に戻し巡回を起こす。
    /// 失敗カウンタは保持する（手動更新でも連続失敗として数える）。
    pub fn force_refresh(&self, channel_id: Option<&str>) {
        let now = Instant::now();
        let mut sched = lock(&self.sched);
        match channel_id {
            Some(id) => {
                sched.entry(id.to_string()).or_default().next_at = now;
            }
            None => {
                for s in sched.values_mut() {
                    s.next_at = now;
                }
            }
        }
        drop(sched);
        {
            let mut tw = lock(&self.twitch_sched);
            tw.auth_warned = false;
            match channel_id {
                Some(id) if id.starts_with("tw:") => {
                    tw.next_streams_at = Some(now);
                    tw.backoff_until = None;
                    tw.vod_next_at.insert(id.to_string(), now);
                }
                None => {
                    tw.next_streams_at = Some(now);
                    tw.backoff_until = None;
                    for next in tw.vod_next_at.values_mut() {
                        *next = now;
                    }
                }
                Some(_) => {}
            }
        }
        self.wake.notify_one();
    }

    /// メインループ。イベント駆動で期限の来たチャンネルを順次ポーリングする（Phase 2A / Issue #239）。
    /// ループ先頭で `Notified::enable()` を張ってから `poll_due` と次回待機時間を算出することで
    /// Lost Wakeup を防止する。対象 0 件時のみ無期限待機し、対象あり時は `MAX_SLEEP`（15 分）上限で眠る。
    pub async fn run(self: Arc<Self>, mut shutdown: ShutdownToken) {
        let mut first = true;
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !first {
                crate::util::perf::log_wakeup("FeedPoller");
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

    /// 次の巡回までの待機時間を算出する。購読 0 件なら `None`（無期限待機）。
    fn next_sleep_duration(&self, now: Instant) -> Option<Duration> {
        let targets = match self.db.channel_poll_targets() {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "次回巡回時刻の算出で購読一覧読み込みに失敗");
                return Some(DB_RETRY_WAIT);
            }
        };
        let tw_targets = match self.db.twitch_channel_poll_targets() {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "次回巡回時刻の算出で Twitch 購読一覧読み込みに失敗");
                Vec::new()
            }
        };
        if targets.is_empty() && tw_targets.is_empty() {
            return None;
        }
        let mut min_wait: Option<Duration> = None;
        if !targets.is_empty() {
            let sched = lock(&self.sched);
            min_wait = targets
                .iter()
                .map(|t| match sched.get(&t.channel_id) {
                    Some(s) => s.next_at.saturating_duration_since(now),
                    None => Duration::ZERO,
                })
                .min();
        }
        if !tw_targets.is_empty() && self.twitch.get().is_some() {
            let tw = lock(&self.twitch_sched);
            let tw_wait = if let Some(backoff) = tw.backoff_until.filter(|u| *u > now) {
                backoff.saturating_duration_since(now)
            } else {
                let s_wait = match tw.next_streams_at {
                    Some(t) => t.saturating_duration_since(now),
                    None => Duration::ZERO,
                };
                let v_wait = tw_targets
                    .iter()
                    .map(|t| match tw.vod_next_at.get(&t.channel_id) {
                        Some(at) => at.saturating_duration_since(now),
                        None => Duration::ZERO,
                    })
                    .min()
                    .unwrap_or(MAX_SLEEP);
                s_wait.min(v_wait)
            };
            min_wait = Some(min_wait.map_or(tw_wait, |m| m.min(tw_wait)));
        }
        min_wait.map(|w| w.min(MAX_SLEEP))
    }

    fn get_channel_for_poll(
        &self,
        channel_id: &str,
    ) -> Result<Option<crate::model::Channel>, crate::db::DbError> {
        #[cfg(test)]
        if self
            .test_fail_channel_get
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(crate::db::DbError::Poisoned);
        }
        self.db.channel_get(channel_id)
    }

    /// 期限の来たチャンネルを有界並列（上限 4）で処理する（CORE-OPT-05 / CORE-OPT-06）。
    /// HTTP 429/503 検知時は同一巡回内の残タスクを直列減速し、継続時はバックオフ中断する。
    /// HTTP 304 応答は `channels_mark_polled_batch` で一括コミットし、0 行だった購読解除済み
    /// チャンネルを `self.sched` から確実に除去する。
    pub async fn poll_due(&self) {
        let targets = match self.db.channel_poll_targets() {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "購読一覧の読み込みに失敗");
                return;
            }
        };
        let now = Instant::now();
        let due: Vec<PollTarget> = {
            let sched = lock(&self.sched);
            targets
                .into_iter()
                .filter(|t| sched.get(&t.channel_id).is_none_or(|s| s.next_at <= now))
                .collect()
        };

        #[cfg(test)]
        if self.test_skip_http {
            for t in due {
                match self.get_channel_for_poll(&t.channel_id) {
                    Ok(Some(_)) => {
                        self.test_poll_count
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        self.after_success(&t.channel_id, false);
                    }
                    Ok(None) => {
                        lock(&self.sched).remove(&t.channel_id);
                    }
                    Err(e) => {
                        tracing::warn!(
                            channel_id = %t.channel_id,
                            error = %e,
                            "購読チャンネルの存在確認に失敗したため再試行へ先送りします"
                        );
                        lock(&self.sched)
                            .entry(t.channel_id.clone())
                            .or_default()
                            .next_at = Instant::now() + DB_RETRY_WAIT;
                    }
                }
            }
            if self.twitch.get().is_some() {
                self.poll_twitch_due().await;
            }
            self.apply_auto_read();
            return;
        }

        #[cfg(test)]
        let base_url = self
            .test_feed_base_url
            .clone()
            .unwrap_or_else(|| FEED_URL.to_string());
        #[cfg(not(test))]
        let base_url = FEED_URL.to_string();

        #[cfg(test)]
        let throttle_delay = self.test_throttle_delay;
        #[cfg(not(test))]
        let throttle_delay = THROTTLE_SERIAL_DELAY;

        let mut pending: VecDeque<PollTarget> = due.into();
        let mut in_flight: tokio::task::JoinSet<(
            PollTarget,
            bool,
            Result<FetchOutcome, FeedError>,
        )> = tokio::task::JoinSet::new();
        let mut throttle = CycleThrottle::Normal;
        let mut not_modified_ids: Vec<String> = Vec::new();
        let mut new_video_ids: Vec<String> = Vec::new();
        let mut new_total = 0usize;

        while (!pending.is_empty() && throttle != CycleThrottle::Aborted) || !in_flight.is_empty() {
            let target_cap = match throttle {
                CycleThrottle::Normal => POLL_CONCURRENCY,
                CycleThrottle::SerialSlowdown => 1,
                CycleThrottle::Aborted => 0,
            };

            // 直列減速モードでは進行中の並列バーストが掃けきってから待機して 1 件ずつ投入する
            if throttle == CycleThrottle::SerialSlowdown
                && in_flight.is_empty()
                && !pending.is_empty()
            {
                tokio::time::sleep(throttle_delay).await;
            }

            while in_flight.len() < target_cap {
                let Some(t) = pending.pop_front() else {
                    break;
                };
                // ポーリング中に購読解除される場合に備えて、取得直前に存在を確認する
                match self.get_channel_for_poll(&t.channel_id) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        lock(&self.sched).remove(&t.channel_id);
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            channel_id = %t.channel_id,
                            error = %e,
                            "購読チャンネルの存在確認に失敗したため再試行へ先送りします"
                        );
                        lock(&self.sched)
                            .entry(t.channel_id.clone())
                            .or_default()
                            .next_at = Instant::now() + DB_RETRY_WAIT;
                        continue;
                    }
                }
                let client = self.client.clone();
                let url = base_url.clone();
                let dispatched_serial = throttle == CycleThrottle::SerialSlowdown;
                in_flight.spawn(async move {
                    let outcome = fetch_feed_from_url(
                        &client,
                        &url,
                        &t.channel_id,
                        t.rss_etag.as_deref(),
                        t.rss_last_modified.as_deref(),
                    )
                    .await;
                    (t, dispatched_serial, outcome)
                });
            }

            let Some(joined) = in_flight.join_next().await else {
                break;
            };
            match joined {
                Ok((target, dispatched_serial, outcome)) => match outcome {
                    Ok(FetchOutcome::NotModified) => {
                        not_modified_ids.push(target.channel_id);
                    }
                    Ok(FetchOutcome::Parsed {
                        feed,
                        etag,
                        last_modified,
                    }) => {
                        let items: Vec<crate::db::NewVideo> = feed
                            .entries
                            .iter()
                            .map(|entry| crate::db::NewVideo {
                                video_id: &entry.video_id,
                                channel_id: &feed.channel_id,
                                channel_title: &feed.channel_title,
                                title: &entry.title,
                                thumbnail_url: entry.thumbnail_url.as_deref(),
                                published_at: entry.published_at.as_deref(),
                                kind: "video",
                            })
                            .collect();
                        // 存在確認〜挿入〜取得メタ更新を一トランザクションで行い、
                        // ポーリング中の購読解除との競合を防ぐ
                        match self.db.feed_ingest(
                            &target.channel_id,
                            &items,
                            etag.as_deref(),
                            last_modified.as_deref(),
                        ) {
                            Ok(Some(out)) => {
                                self.after_success(&target.channel_id, out.inserted > 0);
                                new_total += out.inserted;
                                new_video_ids.extend(out.new_video_ids);
                            }
                            // 応答到着までに購読解除された: 挿入せずスケジュールも除去
                            Ok(None) => {
                                lock(&self.sched).remove(&target.channel_id);
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "フィード投入に失敗");
                                self.after_failure(&target.channel_id, e.to_string());
                            }
                        }
                    }
                    Err(e) => {
                        let is_throttle_status = matches!(e, FeedError::Status(429 | 503));
                        tracing::warn!(
                            channel_id = %target.channel_id,
                            channel = %target.title,
                            error = %e,
                            "チャンネル RSS の取得に失敗"
                        );
                        self.after_failure(&target.channel_id, e.to_string());
                        if is_throttle_status {
                            if dispatched_serial {
                                throttle = CycleThrottle::Aborted;
                                tracing::warn!(
                                    channel_id = %target.channel_id,
                                    remaining = pending.len(),
                                    "直列減速中も HTTP 429/503 が継続したため残タスクをバックオフ中断します"
                                );
                            } else if throttle == CycleThrottle::Normal {
                                throttle = CycleThrottle::SerialSlowdown;
                                tracing::warn!(
                                    channel_id = %target.channel_id,
                                    remaining = pending.len(),
                                    "HTTP 429/503 を検知したため同一巡回内の残タスクを直列減速します"
                                );
                            }
                        }
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "チャンネル RSS ポーリングタスクの join に失敗");
                }
            }
        }

        // バックオフ中断された未投入タスクは失敗カウンタを増やさずに次回時刻だけ先送りする
        if throttle == CycleThrottle::Aborted && !pending.is_empty() {
            let defer_at = Instant::now() + THROTTLE_ABORT_BACKOFF;
            let mut sched = lock(&self.sched);
            for t in pending {
                sched.entry(t.channel_id).or_default().next_at = defer_at;
            }
        }

        // 304 応答群を単一トランザクションで一括更新し、更新行数 0（購読解除済み）を sched から除去する
        if !not_modified_ids.is_empty() {
            match self.db.channels_mark_polled_batch(&not_modified_ids) {
                Ok(results) => {
                    for (channel_id, updated) in results {
                        if updated {
                            self.after_success(&channel_id, false);
                        } else {
                            lock(&self.sched).remove(&channel_id);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "last_polled_at の一括更新に失敗");
                    for channel_id in not_modified_ids {
                        self.after_success(&channel_id, false);
                    }
                }
            }
        }

        if !new_video_ids.is_empty() {
            self.spawn_kind_detection(new_video_ids);
        }

        if new_total > 0 {
            if let Some(events) = &self.events {
                let payload = FeedNewItems { count: new_total };
                emit_event(events.as_ref(), AppEvent::FeedNewItems(payload));
            }
            self.notify_new_items(new_total);
        }
        self.poll_twitch_due().await;
        // 自動既読（FR-64、仕様決定 CO）はフィード更新後に適用する。
        // 新着なしの巡回でも適用する（投稿日の経過判定は新着の有無に依らない）
        self.apply_auto_read();
    }

    /// Twitch 購読チャンネルを公式 Helix API（`/streams`・`/videos`）で巡回する（Issue #675）。
    /// 未接続・`Unreadable`・Client ID 未設定時は未認証 `yt-dlp` へフォールバックせず静かにバックオフする。
    pub(crate) async fn poll_twitch_due(&self) {
        let Some(session) = self.twitch.get() else {
            return;
        };
        let targets = match self.db.twitch_channel_poll_targets() {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "Twitch 購読一覧の読み込みに失敗");
                return;
            }
        };
        if targets.is_empty() {
            let mut tw = lock(&self.twitch_sched);
            tw.vod_next_at.clear();
            tw.next_streams_at = None;
            tw.backoff_until = None;
            return;
        }
        let now = Instant::now();
        {
            let mut tw = lock(&self.twitch_sched);
            if let Some(backoff) = tw.backoff_until {
                if backoff > now {
                    return;
                }
                tw.backoff_until = None;
            }
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let (run_streams, mut due_vod_targets) = {
            let live_ids: std::collections::HashSet<&str> =
                targets.iter().map(|t| t.channel_id.as_str()).collect();
            let mut tw = lock(&self.twitch_sched);
            tw.vod_next_at
                .retain(|id, _| live_ids.contains(id.as_str()));
            let run_streams = tw.next_streams_at.is_none_or(|t| t <= now);
            let due_vod: Vec<crate::db::TwitchPollTarget> = targets
                .iter()
                .filter(|t| {
                    tw.vod_next_at
                        .get(&t.channel_id)
                        .is_none_or(|at| *at <= now)
                })
                .cloned()
                .collect();
            (run_streams, due_vod)
        };

        let mut total_new_items = 0usize;
        let mut total_state_changed = 0usize;

        if run_streams {
            let broadcaster_ids: Vec<String> =
                targets.iter().map(|t| t.broadcaster_id.clone()).collect();
            let polled_channel_ids: Vec<String> =
                targets.iter().map(|t| t.channel_id.clone()).collect();
            let stream_res = session
                .call_with_refresh(|helix, auth| {
                    let ids = broadcaster_ids.clone();
                    async move {
                        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                        helix.get_streams_by_user_ids(&auth, &refs).await
                    }
                })
                .await;
            match stream_res {
                Ok(streams) => {
                    let owned_entries: Vec<OwnedTwitchLive> = streams
                        .into_iter()
                        .filter(|s| s.is_live())
                        .map(|s| {
                            let video_id = s.media_id().to_string();
                            let channel_id = s.channel_key().to_string();
                            let title = if s.title.is_empty() {
                                s.user_name.clone()
                            } else {
                                s.title
                            };
                            OwnedTwitchLive {
                                video_id,
                                channel_id,
                                channel_title: s.user_name,
                                title,
                                thumbnail_url: s.thumbnail_url,
                                published_at: s.started_at,
                                broadcast_start_ms: s.started_at_ms,
                            }
                        })
                        .collect();
                    let entries: Vec<crate::db::TwitchLiveEntry<'_>> = owned_entries
                        .iter()
                        .map(|e| crate::db::TwitchLiveEntry {
                            video_id: &e.video_id,
                            channel_id: &e.channel_id,
                            channel_title: &e.channel_title,
                            title: &e.title,
                            thumbnail_url: e.thumbnail_url.as_deref(),
                            published_at: e.published_at.as_deref(),
                            broadcast_start_ms: e.broadcast_start_ms,
                        })
                        .collect();
                    match self
                        .db
                        .twitch_sync_streams(&polled_channel_ids, &entries, now_ms)
                    {
                        Ok(out) => {
                            total_new_items += out.new_live_video_ids.len();
                            total_state_changed += out.state_changed;
                            let mut tw = lock(&self.twitch_sched);
                            tw.auth_warned = false;
                            tw.next_streams_at = Some(Instant::now() + TWITCH_STREAM_POLL_INTERVAL);
                            // 配信終了したチャネルはアーカイブ VOD を即時取得する
                            for ended_cid in out.ended_channel_ids {
                                tw.vod_next_at.insert(ended_cid.clone(), now);
                                if !due_vod_targets.iter().any(|t| t.channel_id == ended_cid) {
                                    if let Some(target) =
                                        targets.iter().find(|t| t.channel_id == ended_cid)
                                    {
                                        due_vod_targets.push(target.clone());
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Twitch 配信状態の DB 反映に失敗");
                            lock(&self.twitch_sched).next_streams_at =
                                Some(Instant::now() + DB_RETRY_WAIT);
                        }
                    }
                }
                Err(err) => {
                    self.handle_twitch_poll_error(&err, true);
                    if is_global_twitch_poll_error(&err) {
                        return;
                    }
                }
            }
        }

        for target in due_vod_targets {
            if matches!(self.db.channel_get(&target.channel_id), Ok(None)) {
                lock(&self.twitch_sched)
                    .vod_next_at
                    .remove(&target.channel_id);
                continue;
            }
            let bid = target.broadcaster_id.clone();
            let vod_res = session
                .call_with_refresh(|helix, auth| {
                    let uid = bid.clone();
                    async move {
                        helix
                            .get_archive_videos(&auth, &uid, TWITCH_VOD_FETCH_FIRST)
                            .await
                    }
                })
                .await;
            match vod_res {
                Ok(videos) => {
                    let owned: Vec<OwnedTwitchVod> = videos
                        .into_iter()
                        .map(|v| {
                            let video_id = v.media_id().to_string();
                            let channel_id = v.channel_key().to_string();
                            let channel_title = if v.user_name.is_empty() {
                                target.title.clone()
                            } else {
                                v.user_name
                            };
                            let title = if v.title.is_empty() { v.id } else { v.title };
                            let published_at = v.published_at.or(v.created_at);
                            OwnedTwitchVod {
                                video_id,
                                channel_id,
                                channel_title,
                                title,
                                thumbnail_url: v.thumbnail_url,
                                published_at,
                            }
                        })
                        .collect();
                    let entries: Vec<crate::db::NewVideo<'_>> = owned
                        .iter()
                        .map(|v| crate::db::NewVideo {
                            video_id: &v.video_id,
                            channel_id: &v.channel_id,
                            channel_title: &v.channel_title,
                            title: &v.title,
                            thumbnail_url: v.thumbnail_url.as_deref(),
                            published_at: v.published_at.as_deref(),
                            kind: "video",
                        })
                        .collect();
                    match self
                        .db
                        .feed_ingest(&target.channel_id, &entries, None, None)
                    {
                        Ok(Some(out)) => {
                            total_new_items += out.inserted;
                            let mut tw = lock(&self.twitch_sched);
                            tw.auth_warned = false;
                            tw.vod_next_at.insert(
                                target.channel_id,
                                Instant::now() + TWITCH_VOD_POLL_INTERVAL,
                            );
                        }
                        Ok(None) => {
                            lock(&self.twitch_sched)
                                .vod_next_at
                                .remove(&target.channel_id);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Twitch VOD 投入に失敗");
                            lock(&self.twitch_sched)
                                .vod_next_at
                                .insert(target.channel_id, Instant::now() + DB_RETRY_WAIT);
                        }
                    }
                }
                Err(err) => {
                    self.handle_twitch_poll_error(&err, false);
                    if is_global_twitch_poll_error(&err) {
                        break;
                    }
                    lock(&self.twitch_sched)
                        .vod_next_at
                        .insert(target.channel_id, Instant::now() + TWITCH_AUTH_BACKOFF);
                }
            }
        }

        if total_new_items > 0 {
            if let Some(events) = &self.events {
                emit_event(
                    events.as_ref(),
                    AppEvent::FeedNewItems(FeedNewItems {
                        count: total_new_items,
                    }),
                );
            }
            self.notify_new_items(total_new_items);
        } else if total_state_changed > 0 {
            if let Some(events) = &self.events {
                emit_event(
                    events.as_ref(),
                    AppEvent::FeedKindUpdated(FeedNewItems {
                        count: total_state_changed,
                    }),
                );
            }
        }
    }

    fn handle_twitch_poll_error(
        &self,
        err: &crate::twitch_session::TwitchSessionError,
        is_streams: bool,
    ) {
        use crate::twitch::helix::HelixError;
        use crate::twitch_session::TwitchSessionError;
        let wait = match err {
            TwitchSessionError::Helix(
                HelixError::RateLimited { retry_after_secs }
                | HelixError::CircuitOpen { retry_after_secs },
            ) => Duration::from_secs((*retry_after_secs).max(5)),
            TwitchSessionError::Helix(HelixError::Unauthorized | HelixError::InvalidCredential) => {
                TWITCH_AUTH_BACKOFF
            }
            _ if err.is_auth_unavailable() => TWITCH_AUTH_BACKOFF,
            _ => TWITCH_STREAM_POLL_INTERVAL,
        };
        let is_global_backoff = is_global_twitch_poll_error(err);
        let until = Instant::now() + wait;
        let mut tw = lock(&self.twitch_sched);
        if is_streams {
            tw.next_streams_at = Some(until);
        }
        if is_global_backoff {
            tw.backoff_until = Some(until);
        }
        if err.is_auth_unavailable() {
            if !tw.auth_warned {
                tw.auth_warned = true;
                tracing::info!(error = %err, "Twitch 認証未接続のため Helix 巡回を待機中");
            }
        } else {
            tracing::warn!(error = %err, "Twitch Helix 巡回に失敗");
        }
    }

    /// 成功後のスケジュール更新と復帰通知。
    fn after_success(&self, channel_id: &str, found_new: bool) {
        let mut sched = lock(&self.sched);
        let s = sched.entry(channel_id.to_string()).or_default();
        let was_degraded = s.degraded;
        s.consecutive_failures = 0;
        s.interval = next_interval(s.interval, 0, found_new);
        s.next_at = Instant::now() + s.interval;
        s.degraded = false;
        drop(sched);
        if was_degraded {
            self.emit_status(
                Some(channel_id),
                "info",
                "フィード取得が復帰しました".to_string(),
            );
        }
    }

    /// 失敗後のスケジュール更新と劣化通知。
    fn after_failure(&self, channel_id: &str, message: String) {
        let emit = {
            let mut sched = lock(&self.sched);
            let s = sched.entry(channel_id.to_string()).or_default();
            s.consecutive_failures += 1;
            s.interval = next_interval(s.interval, s.consecutive_failures, false);
            s.next_at = Instant::now() + s.interval;
            // 閾値到達時のみ通知（連続失敗ごとに送ると通知が洪水になる）
            if s.consecutive_failures == FAIL_NOTIFY_THRESHOLD {
                s.degraded = true;
                true
            } else {
                false
            }
        };
        if emit {
            self.emit_status(
                Some(channel_id),
                "warn",
                format!("フィード取得が連続して失敗しています: {message}"),
            );
        }
    }

    /// `feed://status` の送出。ポーラー外の取得経路（バックフィル等）も
    /// 同じペイロード契約で状態を通知できるよう公開する（仕様決定 AN）
    pub fn emit_status(&self, channel_id: Option<&str>, level: &str, message: String) {
        let Some(events) = &self.events else {
            return;
        };
        let payload = FeedStatus {
            channel_id: channel_id.map(|s| s.to_string()),
            level: level.to_string(),
            message,
        };
        emit_event(events.as_ref(), AppEvent::FeedStatus(payload));
    }

    /// 新着検出時のデスクトップ通知（FR-58、仕様決定 CI）。
    /// 設定 `feed.notify_new` が on のときだけ出す（未設定・その他の値は off）。
    /// 通知は件数だけの 1 件まとめとし、項目別やチャンネル別の通知は出さない
    /// （暫定解釈。新規購読の初回投入はポーラーの新着検出ではないため対象外）。
    /// 通知の失敗は取得処理を阻害しない（warn ログに留める）。
    fn notify_new_items(&self, count: usize) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        let enabled = match self.db.setting_get(SETTING_FEED_NOTIFY_NEW) {
            Ok(v) => feed_notify_new_enabled(v),
            Err(e) => {
                tracing::warn!(error = %e, "feed.notify_new の読み取りに失敗");
                return;
            }
        };
        if !enabled {
            return;
        }
        notifier.notify("yt-browser", &format!("{count} 件の新着を受信"));
    }

    /// 自動既読の適用（FR-64、仕様決定 CO）。設定 `feed.auto_read_played` と
    /// `feed.auto_read_days` を読んで `Db::feed_auto_read` へ渡す。
    /// 起動時とフィード更新後（ポーラーの巡回・新規購読の初回投入）に呼ぶ。
    /// 既読化があれば一覧の既読状態再同期を促す専用の `feed://read_updated` を出す
    /// （`feed://new_items` は新着専用のため流用しない）。
    pub fn apply_auto_read(&self) {
        let played = match self.db.setting_get(SETTING_FEED_AUTO_READ_PLAYED) {
            Ok(v) => feed_auto_read_played_enabled(v),
            Err(e) => {
                tracing::warn!(error = %e, "feed.auto_read_played の読み取りに失敗");
                false
            }
        };
        let days = match self.db.setting_get(SETTING_FEED_AUTO_READ_DAYS) {
            Ok(v) => feed_auto_read_days(v),
            Err(e) => {
                tracing::warn!(error = %e, "feed.auto_read_days の読み取りに失敗");
                0
            }
        };
        if !played && days <= 0 {
            return;
        }
        match self.db.feed_auto_read(played, days) {
            Ok(0) => {}
            Ok(n) => {
                tracing::debug!(count = n, "自動既読を適用");
                if let Some(events) = &self.events {
                    let payload = FeedReadUpdated { count: n as usize };
                    emit_event(events.as_ref(), AppEvent::FeedReadUpdated(payload));
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "自動既読の適用に失敗");
            }
        }
    }
}

/// `youtube.com/shorts/<id>` への先頭応答が 200 の項目を `kind='short'` に更新する
/// （仕様決定 V、CORE-OPT-06）。`client` はリダイレクト非追跡（`redirect::Policy::none()`）で
/// 作ること — 非 short は 303 で `/watch?v=` へ転送され、転送先の 200 は
/// 判定に使わない（実測、2026-10）。
/// 確定応答（`200` / `3xx` / `404`）のみ `shorts_cache` に記録し、`429`/`5xx`/タイムアウトは
/// キャッシュしない（ADR EY B-6）。同時実行は `SHORTS_PROBE_CONCURRENCY` で上限化する。
async fn detect_shorts(
    client: &reqwest::Client,
    db: &Db,
    events: &dyn EventSink,
    shorts_cache: &Arc<ShortsProbeCache>,
    base_url: &str,
    video_ids: Vec<String>,
) {
    let mut seen = HashSet::with_capacity(video_ids.len());
    let mut shorts = Vec::new();
    let mut to_probe = Vec::new();
    for id in video_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        match shorts_cache.get(&id) {
            Some(true) => shorts.push(id),
            Some(false) => {}
            None => to_probe.push(id),
        }
    }

    if !to_probe.is_empty() {
        let sem = Arc::new(Semaphore::new(SHORTS_PROBE_CONCURRENCY));
        let mut set = tokio::task::JoinSet::new();
        for id in to_probe {
            let client = client.clone();
            let cache = Arc::clone(shorts_cache);
            let sem = Arc::clone(&sem);
            let url = format!("{base_url}{id}");
            set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return None;
                };
                match client.head(&url).timeout(SHORTS_TIMEOUT).send().await {
                    Ok(resp) => match cache.record_status(&id, resp.status()) {
                        ShortsProbeStatus::Short => Some(id),
                        ShortsProbeStatus::NotShort => None,
                        ShortsProbeStatus::Transient { .. } => {
                            tracing::debug!(
                                video_id = %id,
                                status = %resp.status(),
                                "shorts 判定が一時失敗応答を返した"
                            );
                            None
                        }
                    },
                    Err(e) => {
                        tracing::debug!(video_id = %id, error = %e, "shorts 判定リクエストに失敗");
                        None
                    }
                }
            });
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Some(id)) => shorts.push(id),
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(error = %e, "shorts 判定タスクの join に失敗");
                }
            }
        }
    }

    if !shorts.is_empty() {
        tracing::debug!(count = shorts.len(), "shorts と判定");
        match db.videos_set_kind(&shorts, "short") {
            Ok(()) => {
                // kind が確定してから一覧の再読込を促す（保存前に出すと反映が間に合わない）
                let payload = FeedNewItems {
                    count: shorts.len(),
                };
                emit_event(events, AppEvent::FeedKindUpdated(payload));
            }
            Err(e) => {
                tracing::warn!(error = %e, "kind=short の保存に失敗");
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod w2a_feed_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct NoopEvents;
    impl EventSink for NoopEvents {
        fn emit(&self, _event: Arc<AppEvent>) {}
    }

    fn test_poller_with_urls(
        db: Db,
        feed_base_url: String,
        shorts_base_url: Option<String>,
        shorts_cache: Arc<ShortsProbeCache>,
    ) -> Arc<FeedPoller> {
        let http = crate::util::http::HttpClients::new().expect("test HttpClients");
        Arc::new(FeedPoller {
            db,
            events: Some(Arc::new(NoopEvents)),
            notifier: None,
            on_new_videos: None,
            twitch: std::sync::OnceLock::new(),
            twitch_sched: Mutex::new(TwitchPollSchedule::default()),
            client: http.standard,
            detect_client: http.no_redirect,
            shorts_cache,
            sched: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            test_skip_http: false,
            test_feed_base_url: Some(feed_base_url),
            test_shorts_base_url: shorts_base_url,
            test_throttle_delay: Duration::from_millis(15),
            test_fail_channel_get: std::sync::atomic::AtomicBool::new(false),
            test_wake_count: std::sync::atomic::AtomicUsize::new(0),
            test_poll_count: std::sync::atomic::AtomicUsize::new(0),
            test_wake_twitch_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// CORE-OPT-05 / CORE-OPT-06: `poll_due` が有界並列（上限 4）で実行され、
    /// HTTP 304 応答到着までに購読解除されたチャンネル（更新行数 0）が `sched` から
    /// 確実に除去されることを検証する。
    #[tokio::test]
    async fn poll_due_bounded_parallel_and_304_unsubscribed_removed_from_sched() {
        let db = Db::connect_in_memory().unwrap();
        let channels: Vec<String> = (0..6)
            .map(|i| format!("UCw2aparallel000000000{i}"))
            .collect();
        for ch in &channels {
            db.feed_subscribe(&crate::db::SubscribeArgs {
                channel_id: ch,
                title: ch,
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            })
            .unwrap();
        }
        let unsub_ch = channels[2].clone();
        let db_for_srv = db.clone();
        let unsub_for_srv = unsub_ch.clone();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_srv = Arc::clone(&in_flight);
        let peak_srv = Arc::clone(&peak_in_flight);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let db_c = db_for_srv.clone();
                let unsub_c = unsub_for_srv.clone();
                let cur = Arc::clone(&in_flight_srv);
                let peak = Arc::clone(&peak_srv);
                tokio::spawn(async move {
                    let now_active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now_active, Ordering::SeqCst);

                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    // 304 応答の直前に 1 チャンネルを購読解除し、競合窓を再現する
                    if req.contains(&unsub_c) {
                        let _ = db_c.channel_delete(&unsub_c);
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    cur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        let poller = test_poller_with_urls(
            db.clone(),
            format!("http://{addr}/feeds/videos.xml"),
            None,
            Arc::new(ShortsProbeCache::new()),
        );
        // 事前に unsub_ch を sched へ登録しておき、304 更新 0 行で除去されることを検証する
        lock(&poller.sched).insert(
            unsub_ch.clone(),
            ChannelSchedule {
                next_at: Instant::now() - Duration::from_secs(1),
                ..ChannelSchedule::default()
            },
        );

        poller.poll_due().await;
        srv.abort();

        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=POLL_CONCURRENCY).contains(&peak),
            "expected bounded concurrency in 2..={POLL_CONCURRENCY}, got {peak}"
        );
        let sched = lock(&poller.sched);
        assert!(
            !sched.contains_key(&unsub_ch),
            "unsubscribed 304 channel must be removed from sched"
        );
        for ch in &channels {
            if ch != &unsub_ch {
                assert!(
                    sched.contains_key(ch),
                    "subscribed channel {ch} should stay in sched"
                );
                assert!(db
                    .channel_get(ch)
                    .unwrap()
                    .unwrap()
                    .last_polled_at
                    .is_some());
            }
        }
    }

    /// CORE-OPT-06: HTTP 429/503 検知時の直列減速と継続時のバックオフ中断を検証する。
    #[tokio::test]
    async fn poll_due_429_and_503_triggers_serial_slowdown_and_backoff_abort() {
        let db = Db::connect_in_memory().unwrap();
        let channels: Vec<String> = (0..8)
            .map(|i| format!("UCw2athrottle00000000{i}"))
            .collect();
        for ch in &channels {
            db.feed_subscribe(&crate::db::SubscribeArgs {
                channel_id: ch,
                title: ch,
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            })
            .unwrap();
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let idx = h.fetch_add(1, Ordering::SeqCst);
                    let resp = if idx.is_multiple_of(2) {
                        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
                    } else {
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
                    };
                    let _ = stream.write_all(resp).await;
                });
            }
        });

        let poller = test_poller_with_urls(
            db,
            format!("http://{addr}/feeds/videos.xml"),
            None,
            Arc::new(ShortsProbeCache::new()),
        );
        let before = Instant::now();
        poller.poll_due().await;
        srv.abort();

        // 初期バースト（最大 4 件）+ 直列減速プローブ 1 件 = 最大 5 件でバックオフ中断し、残り 3 件以上は未送信
        let total_hits = hits.load(Ordering::SeqCst);
        assert!(
            total_hits <= POLL_CONCURRENCY + 1,
            "expected backoff abort after serial 429/503, got {total_hits} hits out of {}",
            channels.len()
        );
        // バックオフ中断された未送信チャンネルも next_at が先送りされ、連続失敗カウントは 0 のまま
        let sched = lock(&poller.sched);
        let deferred_zero_fail = sched
            .values()
            .filter(|s| s.consecutive_failures == 0 && s.next_at > before)
            .count();
        assert!(
            deferred_zero_fail >= channels.len() - total_hits,
            "expected deferred undispatched channels with 0 failures, got {deferred_zero_fail}"
        );
    }

    /// CORE-OPT-06 / ADR EY B-6: `detect_shorts` が `Semaphore` 上限を守りつつ
    /// `200`/`3xx`/`404` のみ `ShortsProbeCache` へ記録し、`429`/`5xx` はキャッシュせず、
    /// キャッシュ済み動画への 2 回目呼出では HTTP 送信が 0 件になることを検証する。
    #[tokio::test]
    async fn detect_shorts_uses_semaphore_and_caches_only_confirmed_ey_b6() {
        let db = Db::connect_in_memory().unwrap();
        let ch = "UCw2ashorts00000000001";
        let vids = [
            "ds_200_a", "ds_200_b", "ds_303_a", "ds_404_a", "ds_429_a", "ds_500_a",
        ];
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
        let total_reqs = Arc::new(AtomicUsize::new(0));
        let in_flight_srv = Arc::clone(&in_flight);
        let peak_srv = Arc::clone(&peak_in_flight);
        let total_srv = Arc::clone(&total_reqs);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cur = Arc::clone(&in_flight_srv);
                let peak = Arc::clone(&peak_srv);
                let tot = Arc::clone(&total_srv);
                tokio::spawn(async move {
                    let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(active, Ordering::SeqCst);
                    tot.fetch_add(1, Ordering::SeqCst);

                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let status = if req.contains("ds_200") {
                        "200 OK"
                    } else if req.contains("ds_303") {
                        "303 See Other"
                    } else if req.contains("ds_404") {
                        "404 Not Found"
                    } else if req.contains("ds_429") {
                        "429 Too Many Requests"
                    } else {
                        "500 Internal Server Error"
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    cur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        let http = crate::util::http::HttpClients::new().unwrap();
        let cache = Arc::new(ShortsProbeCache::new());
        let base = format!("http://{addr}/shorts/");
        detect_shorts(
            &http.no_redirect,
            &db,
            &NoopEvents,
            &cache,
            &base,
            vids.iter().map(|s| s.to_string()).collect(),
        )
        .await;

        assert_eq!(total_reqs.load(Ordering::SeqCst), 6);
        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=SHORTS_PROBE_CONCURRENCY).contains(&peak),
            "expected detect_shorts concurrency in 2..={SHORTS_PROBE_CONCURRENCY}, got {peak}"
        );
        // ADR EY B-6: 200 / 303 / 404 のみキャッシュ、429 / 500 は未キャッシュ
        assert_eq!(cache.get("ds_200_a"), Some(true));
        assert_eq!(cache.get("ds_200_b"), Some(true));
        assert_eq!(cache.get("ds_303_a"), Some(false));
        assert_eq!(cache.get("ds_404_a"), Some(false));
        assert_eq!(cache.get("ds_429_a"), None);
        assert_eq!(cache.get("ds_500_a"), None);

        // 確定済み動画のみの再呼出は HTTP 0 件で完了する
        detect_shorts(
            &http.no_redirect,
            &db,
            &NoopEvents,
            &cache,
            &base,
            vec![
                "ds_200_a".to_string(),
                "ds_303_a".to_string(),
                "ds_404_a".to_string(),
            ],
        )
        .await;
        assert_eq!(total_reqs.load(Ordering::SeqCst), 6);

        srv.abort();
    }

    /// CD-04: `is_allowed_thumbnail` が userinfo・非既定ポート・クエリ/フラグメント偽装・
    /// 接尾辞偽装・非 HTTPS を拒否し、正当ホストとクエリ文字列・既定ポートを許可する。
    #[test]
    fn cd04_is_allowed_thumbnail_rejects_userinfo_port_query_fragment_spoof() {
        // 許可される正当 URL
        assert!(is_allowed_thumbnail(
            "https://ytimg.com/vi/abc/hqdefault.jpg"
        ));
        assert!(is_allowed_thumbnail(
            "https://i.ytimg.com/vi/abc/hqdefault.jpg?sqp=abc&rs=def"
        ));
        assert!(is_allowed_thumbnail(
            "https://i.ytimg.com:443/vi/abc/hqdefault.jpg"
        ));
        assert!(is_allowed_thumbnail("https://i.ytimg.com?sqp=abc"));
        assert!(is_allowed_thumbnail("https://ggpht.com/avatar.jpg"));
        assert!(is_allowed_thumbnail(
            "https://yt3.ggpht.com/ytc/abc=s88-c-k-c0x00ffffff-no-rj"
        ));

        // 拒否される偽装・不正 URL
        for rejected in [
            "http://i.ytimg.com/vi/abc/hqdefault.jpg",
            "https://i.ytimg.com@evil.example/a.jpg",
            "https://user:pass@i.ytimg.com/a.jpg",
            "https://:@i.ytimg.com/a.jpg",
            "https://i.ytimg.com:8443/a.jpg",
            "https://i.ytimg.com:80/a.jpg",
            "https://evil.example?https://i.ytimg.com/a.jpg",
            "https://evil.example#i.ytimg.com",
            "https://i.ytimg.com.evil.example/a.jpg",
            "https://evilytimg.com/a.jpg",
            "https://evilggpht.com/a.jpg",
            "https://.ytimg.com/a.jpg",
            "https://i.ytimg.com./a.jpg",
            "https://evil.example\\@i.ytimg.com/a.jpg",
            "not a url",
        ] {
            assert!(
                !is_allowed_thumbnail(rejected),
                "expected thumbnail URL to be rejected: {rejected}"
            );
        }
    }

    #[test]
    fn is_allowed_thumbnail_accepts_twitch_cdns_and_rejects_invalid() {
        for allowed in [
            "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-320x180.jpg",
            "https://clips-media-assets2.twitch.tv/clip-preview.jpg",
            "https://vod-secure.twitch.tv/thumb.jpg",
        ] {
            assert!(is_allowed_thumbnail(allowed), "expected allowed: {allowed}");
        }
        for rejected in [
            "http://static-cdn.jtvnw.net/a.jpg",
            "https://user:pass@clips-media-assets2.twitch.tv/a.jpg",
            "https://:@vod-secure.twitch.tv/a.jpg",
            "https://static-cdn.jtvnw.net:8443/a.jpg",
            "https://static-cdn.jtvnw.net.evil.example/a.jpg",
        ] {
            assert!(
                !is_allowed_thumbnail(rejected),
                "expected rejected: {rejected}"
            );
        }
    }

    fn build_tw_test_session(
        db: Db,
        helix_base: &str,
    ) -> Arc<crate::twitch_session::TwitchHelixSession> {
        crate::util::http::ensure_rustls_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth = crate::twitch::auth::TwitchAuthClient::with_endpoints(
            client.clone(),
            crate::twitch::auth::TwitchEndpoints {
                device_url: format!("{helix_base}/oauth2/device"),
                token_url: format!("{helix_base}/oauth2/token"),
                validate_url: format!("{helix_base}/oauth2/validate"),
                revoke_url: format!("{helix_base}/oauth2/revoke"),
                allow_test_verification_uri: true,
            },
            Duration::from_secs(3),
            Duration::from_millis(20),
            Duration::from_millis(10),
        );
        let helix = crate::twitch::helix::TwitchHelixClient::with_base_url_and_config(
            client,
            helix_base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        crate::twitch_session::TwitchHelixSession::new(db, auth, helix, Arc::new(NoopEvents))
    }

    async fn spawn_tw_mock<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(1024);
                    let mut tmp = [0u8; 1024];
                    let end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, headers, body) = h(path);
                    let mut wire = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
                        body.len()
                    );
                    for (k, v) in headers {
                        wire.push_str(&format!("{k}: {v}\r\n"));
                    }
                    wire.push_str("Connection: close\r\n\r\n");
                    wire.push_str(&body);
                    let _ = stream.write_all(wire.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    fn seed_tw_session(db: &Db) {
        let cid = format!("{}{}", "cid_", "twfeed");
        let tok = format!("{}{}", "at_", "twfeed");
        let rt = format!("{}{}", "rt_", "twfeed");
        let exp = (crate::twitch::auth::now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (crate::twitch::auth::SETTING_TWITCH_CLIENT_ID, &cid),
            (crate::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (crate::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (crate::twitch::auth::SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (crate::twitch::auth::SETTING_TWITCH_USER_ID, "100"),
            (crate::twitch::auth::SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .unwrap();
    }

    /// TWFEED-01: 未接続・`/streams` 429・`/videos` 429 のいずれでも `next_sleep_duration` が
    /// 0ms ビジーループにならずバックオフ待機を返す。
    #[tokio::test]
    async fn twfeed_01_backoff_prevents_zero_ms_spin_on_unauth_and_rate_limit() {
        let db = Db::connect_in_memory().unwrap();
        db.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:37402112",
                title: "Shroud",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("shroud"),
        )
        .unwrap();

        let (base_unauth, srv1) =
            spawn_tw_mock(|_| (200, vec![], serde_json::json!({ "data": [] }).to_string())).await;
        let poller = FeedPoller::new_test(db.clone());
        poller.set_twitch_session(build_tw_test_session(db.clone(), &base_unauth));
        poller.poll_twitch_due().await;
        let wait_unauth = poller
            .next_sleep_duration(Instant::now())
            .expect("must schedule backoff sleep");
        assert!(
            wait_unauth >= Duration::from_secs(60),
            "expected backoff >= 60s on NotConnected, got {wait_unauth:?}"
        );
        srv1.abort();

        // /streams が 429 を返した場合も 0ms にならない
        let db2 = Db::connect_in_memory().unwrap();
        seed_tw_session(&db2);
        db2.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:37402112",
                title: "Shroud",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("shroud"),
        )
        .unwrap();
        let reset_ts = (crate::twitch::auth::now_utc_epoch_sec() + 30).to_string();
        let (base_429_s, srv2) = spawn_tw_mock(move |_| {
            (
                429,
                vec![("Ratelimit-Reset", reset_ts.clone())],
                serde_json::json!({ "error": "Too Many Requests" }).to_string(),
            )
        })
        .await;
        let poller2 = FeedPoller::new_test(db2.clone());
        poller2.set_twitch_session(build_tw_test_session(db2, &base_429_s));
        poller2.poll_twitch_due().await;
        let wait_429_s = poller2
            .next_sleep_duration(Instant::now())
            .expect("must sleep on /streams 429");
        assert!(
            wait_429_s >= Duration::from_secs(5),
            "expected backoff >= 5s on /streams 429, got {wait_429_s:?}"
        );
        srv2.abort();

        // /streams は 200 成功、/videos のみ 429 の場合も 0ms にならない
        let db3 = Db::connect_in_memory().unwrap();
        seed_tw_session(&db3);
        db3.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:37402112",
                title: "Shroud",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("shroud"),
        )
        .unwrap();
        let reset_ts3 = (crate::twitch::auth::now_utc_epoch_sec() + 25).to_string();
        let (base_429_v, srv3) = spawn_tw_mock(move |path| {
            if path.starts_with("/videos") {
                (
                    429,
                    vec![("Ratelimit-Reset", reset_ts3.clone())],
                    serde_json::json!({ "error": "Too Many Requests" }).to_string(),
                )
            } else {
                (200, vec![], serde_json::json!({ "data": [] }).to_string())
            }
        })
        .await;
        let poller3 = FeedPoller::new_test(db3.clone());
        poller3.set_twitch_session(build_tw_test_session(db3, &base_429_v));
        poller3.poll_twitch_due().await;
        let wait_429_v = poller3
            .next_sleep_duration(Instant::now())
            .expect("must sleep on /videos 429");
        assert!(
            wait_429_v >= Duration::from_secs(5),
            "expected backoff >= 5s on /videos 429, got {wait_429_v:?}"
        );
        srv3.abort();
    }

    /// TWFEED-02: `/streams` 配信検知で `live` 最上部投入、終了遷移時に即時 `/videos` を取得して VOD を投入し、
    /// 次回の通常 `/streams` 巡回では `/videos` を重複取得しない。
    #[tokio::test]
    async fn twfeed_02_live_to_ended_fetches_vod_immediately_without_duplicate_vod_poll() {
        let db = Db::connect_in_memory().unwrap();
        seed_tw_session(&db);
        db.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:37402112",
                title: "Shroud",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("shroud"),
        )
        .unwrap();

        let is_live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let vod_hits = Arc::new(AtomicUsize::new(0));
        let is_live_bg = Arc::clone(&is_live);
        let vod_hits_bg = Arc::clone(&vod_hits);
        let (base, srv) = spawn_tw_mock(move |path| {
            if path.starts_with("/streams") {
                if is_live_bg.load(Ordering::SeqCst) {
                    (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": [{
                                "id": "9001",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "type": "live",
                                "title": "Live Now",
                                "started_at": "2026-12-27T01:00:00Z",
                                "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-{width}x{height}.jpg"
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (200, vec![], serde_json::json!({ "data": [] }).to_string())
                }
            } else {
                let hit = vod_hits_bg.fetch_add(1, Ordering::SeqCst);
                if hit >= 1 {
                    (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": [{
                                "id": "555222",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "title": "Archived VOD",
                                "published_at": "2026-12-27T02:00:00Z",
                                "type": "archive",
                                "thumbnail_url": "https://static-cdn.jtvnw.net/cf_vods/a-%{width}x%{height}.jpg"
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (200, vec![], serde_json::json!({ "data": [] }).to_string())
                }
            }
        })
        .await;

        let poller = FeedPoller::new_test(db.clone());
        poller.set_twitch_session(build_tw_test_session(db.clone(), &base));

        // 1 回目: ライブ投入 + 初回 VOD 取得
        poller.poll_twitch_due().await;
        assert_eq!(vod_hits.load(Ordering::SeqCst), 1);
        let feed1 = db
            .feed_list_filtered_for_ui(
                &crate::model::FeedFilter::default(),
                true,
                crate::db::FEED_LIST_LIMIT,
                false,
                |_, _| true,
            )
            .unwrap();
        assert_eq!(feed1[0].video_id, "tw:live:shroud");
        assert_eq!(feed1[0].broadcast_state.as_deref(), Some("live"));

        // 2 回目: 配信終了 -> ended 遷移と同時に /videos を即時取得して VOD 投入
        is_live.store(false, Ordering::SeqCst);
        poller.wake_twitch_now();
        poller.poll_twitch_due().await;
        assert_eq!(vod_hits.load(Ordering::SeqCst), 2);
        let feed2 = db
            .feed_list_filtered_for_ui(
                &crate::model::FeedFilter {
                    service: Some("twitch".to_string()),
                    ..crate::model::FeedFilter::default()
                },
                true,
                crate::db::FEED_LIST_LIMIT,
                false,
                |_, _| true,
            )
            .unwrap();
        assert_eq!(
            feed2
                .iter()
                .map(|i| (i.video_id.as_str(), i.broadcast_state.as_deref()))
                .collect::<Vec<_>>(),
            vec![("tw:vod:555222", None), ("tw:live:shroud", Some("ended"))]
        );

        // 3 回目: /streams のみ再起床しても /videos は再取得しない
        poller.wake_twitch_now();
        poller.poll_twitch_due().await;
        assert_eq!(vod_hits.load(Ordering::SeqCst), 2);
        srv.abort();
    }

    /// TWFEED-04: 同一 Twitch チャンネルの `ended -> live` 再配信開始でも
    /// `new_live_video_ids` 経由で `FeedNewItems` が送出され、旧 `published_at` が残らない。
    #[tokio::test]
    async fn twfeed_04_restart_live_emits_new_items_and_clears_stale_published_at() {
        struct RecordSink(Mutex<Vec<Arc<AppEvent>>>);
        impl EventSink for RecordSink {
            fn emit(&self, event: Arc<AppEvent>) {
                lock(&self.0).push(event);
            }
        }

        let db = Db::connect_in_memory().unwrap();
        seed_tw_session(&db);
        db.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:37402112",
                title: "Shroud",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("shroud"),
        )
        .unwrap();

        let phase = Arc::new(AtomicUsize::new(0));
        let phase_bg = Arc::clone(&phase);
        let (base, srv) = spawn_tw_mock(move |path| {
            if path.starts_with("/streams") {
                match phase_bg.load(Ordering::SeqCst) {
                    0 => (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": [{
                                "id": "101",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "type": "live",
                                "title": "First stream",
                                "started_at": "2026-12-26T00:00:00Z"
                            }]
                        })
                        .to_string(),
                    ),
                    1 => (200, vec![], serde_json::json!({ "data": [] }).to_string()),
                    _ => (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": [{
                                "id": "102",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "type": "live",
                                "title": "Second stream",
                                "started_at": ""
                            }]
                        })
                        .to_string(),
                    ),
                }
            } else {
                (200, vec![], serde_json::json!({ "data": [] }).to_string())
            }
        })
        .await;

        let sink = Arc::new(RecordSink(Mutex::new(Vec::new())));
        let sink_dyn: Arc<dyn EventSink> = sink.clone();
        let poller = FeedPoller::new_test_with_events(db.clone(), sink_dyn);
        poller.set_twitch_session(build_tw_test_session(db.clone(), &base));

        // 1 回目: 初回配信開始 -> FeedNewItems(1)
        poller.poll_twitch_due().await;
        assert!(lock(&sink.0)
            .iter()
            .any(|e| matches!(e.as_ref(), AppEvent::FeedNewItems(n) if n.count == 1)));
        lock(&sink.0).clear();

        // 2 回目: 終了 -> ended 化（FeedNewItems ではなく FeedKindUpdated）
        phase.store(1, Ordering::SeqCst);
        poller.wake_twitch_now();
        poller.poll_twitch_due().await;
        assert!(!lock(&sink.0)
            .iter()
            .any(|e| matches!(e.as_ref(), AppEvent::FeedNewItems(_))));
        assert!(lock(&sink.0)
            .iter()
            .any(|e| matches!(e.as_ref(), AppEvent::FeedKindUpdated(_))));
        lock(&sink.0).clear();

        // 3 回目: 再配信開始（started_at 欠落）-> FeedNewItems(1) かつ旧 published_at クリア
        phase.store(2, Ordering::SeqCst);
        poller.wake_twitch_now();
        poller.poll_twitch_due().await;
        assert!(lock(&sink.0)
            .iter()
            .any(|e| matches!(e.as_ref(), AppEvent::FeedNewItems(n) if n.count == 1)));
        let rows = db
            .feed_list_filtered_for_ui(
                &crate::model::FeedFilter {
                    service: Some("twitch".to_string()),
                    ..crate::model::FeedFilter::default()
                },
                true,
                crate::db::FEED_LIST_LIMIT,
                false,
                |_, _| true,
            )
            .unwrap();
        let live_row = rows
            .iter()
            .find(|r| r.video_id == "tw:live:shroud")
            .unwrap();
        assert_eq!(live_row.broadcast_state.as_deref(), Some("live"));
        assert_eq!(live_row.published_at, None);
        srv.abort();
    }

    /// TWFEED-03: 単発リフレッシュ後も継続する HTTP 401（または OAuth 更新障害）では
    /// 同一巡回ティック内で後続チャンネルへ再試行を連鎖させず全体バックオフへ入る。
    #[tokio::test]
    async fn twfeed_03_persistent_401_aborts_tick_with_global_backoff() {
        let seed_three = |db: &Db| {
            seed_tw_session(db);
            for (id, login) in [("1", "one"), ("2", "two"), ("3", "three")] {
                db.feed_subscribe_with_handle(
                    &crate::db::SubscribeArgs {
                        channel_id: &format!("tw:u:{id}"),
                        title: login,
                        thumbnail_url: None,
                        category_id: None,
                        entries: &[],
                        etag: None,
                        last_modified: None,
                    },
                    Some(login),
                )
                .unwrap();
            }
        };

        // 1. /streams が常時 401: リフレッシュ 1 回・/streams 2 回・/videos 0 回で打ち切り
        let db1 = Db::connect_in_memory().unwrap();
        seed_three(&db1);
        let s_hits1 = Arc::new(AtomicUsize::new(0));
        let v_hits1 = Arc::new(AtomicUsize::new(0));
        let t_hits1 = Arc::new(AtomicUsize::new(0));
        let (sh1, vh1, th1) = (
            Arc::clone(&s_hits1),
            Arc::clone(&v_hits1),
            Arc::clone(&t_hits1),
        );
        let (base1, srv1) = spawn_tw_mock(move |path| {
            if path.starts_with("/oauth2/token") {
                let n = th1.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "access_token": format!("at_new_{n}"),
                        "refresh_token": format!("rt_new_{n}"),
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if path.starts_with("/oauth2/validate") {
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "client_id": format!("{}{}", "cid_", "twfeed"),
                        "login": "viewer",
                        "user_id": "100",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if path.starts_with("/streams") {
                sh1.fetch_add(1, Ordering::SeqCst);
                (
                    401,
                    vec![],
                    serde_json::json!({ "error": "Unauthorized" }).to_string(),
                )
            } else {
                vh1.fetch_add(1, Ordering::SeqCst);
                (
                    401,
                    vec![],
                    serde_json::json!({ "error": "Unauthorized" }).to_string(),
                )
            }
        })
        .await;
        let poller1 = FeedPoller::new_test(db1.clone());
        poller1.set_twitch_session(build_tw_test_session(db1, &base1));
        poller1.poll_twitch_due().await;
        assert_eq!(t_hits1.load(Ordering::SeqCst), 1);
        assert_eq!(s_hits1.load(Ordering::SeqCst), 2);
        assert_eq!(v_hits1.load(Ordering::SeqCst), 0);
        assert!(
            poller1
                .next_sleep_duration(Instant::now())
                .expect("backoff scheduled")
                >= Duration::from_secs(60)
        );
        srv1.abort();

        // 2. /streams 成功後に /videos が常時 401: 先頭 1 チャンネルのみで打ち切り
        let db2 = Db::connect_in_memory().unwrap();
        seed_three(&db2);
        let s_hits2 = Arc::new(AtomicUsize::new(0));
        let v_hits2 = Arc::new(AtomicUsize::new(0));
        let t_hits2 = Arc::new(AtomicUsize::new(0));
        let (sh2, vh2, th2) = (
            Arc::clone(&s_hits2),
            Arc::clone(&v_hits2),
            Arc::clone(&t_hits2),
        );
        let (base2, srv2) = spawn_tw_mock(move |path| {
            if path.starts_with("/oauth2/token") {
                let n = th2.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "access_token": format!("at_vod_{n}"),
                        "refresh_token": format!("rt_vod_{n}"),
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if path.starts_with("/oauth2/validate") {
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "client_id": format!("{}{}", "cid_", "twfeed"),
                        "login": "viewer",
                        "user_id": "100",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if path.starts_with("/streams") {
                sh2.fetch_add(1, Ordering::SeqCst);
                (200, vec![], serde_json::json!({ "data": [] }).to_string())
            } else {
                vh2.fetch_add(1, Ordering::SeqCst);
                (
                    401,
                    vec![],
                    serde_json::json!({ "error": "Unauthorized" }).to_string(),
                )
            }
        })
        .await;
        let poller2 = FeedPoller::new_test(db2.clone());
        poller2.set_twitch_session(build_tw_test_session(db2, &base2));
        poller2.poll_twitch_due().await;
        assert_eq!(s_hits2.load(Ordering::SeqCst), 1);
        assert_eq!(t_hits2.load(Ordering::SeqCst), 1);
        assert_eq!(v_hits2.load(Ordering::SeqCst), 2);
        assert!(
            poller2
                .next_sleep_duration(Instant::now())
                .expect("backoff scheduled")
                >= Duration::from_secs(60)
        );
        srv2.abort();

        // 3. /streams 時の OAuth refresh 一時障害 (500): /videos へ連鎖させず全体バックオフ
        let db3 = Db::connect_in_memory().unwrap();
        seed_three(&db3);
        let s_hits3 = Arc::new(AtomicUsize::new(0));
        let v_hits3 = Arc::new(AtomicUsize::new(0));
        let t_hits3 = Arc::new(AtomicUsize::new(0));
        let (sh3, vh3, th3) = (
            Arc::clone(&s_hits3),
            Arc::clone(&v_hits3),
            Arc::clone(&t_hits3),
        );
        let (base3, srv3) = spawn_tw_mock(move |path| {
            if path.starts_with("/oauth2/token") {
                th3.fetch_add(1, Ordering::SeqCst);
                (
                    500,
                    vec![],
                    serde_json::json!({ "error": "server_error" }).to_string(),
                )
            } else if path.starts_with("/streams") {
                sh3.fetch_add(1, Ordering::SeqCst);
                (
                    401,
                    vec![],
                    serde_json::json!({ "error": "Unauthorized" }).to_string(),
                )
            } else {
                vh3.fetch_add(1, Ordering::SeqCst);
                (200, vec![], serde_json::json!({ "data": [] }).to_string())
            }
        })
        .await;
        let poller3 = FeedPoller::new_test(db3.clone());
        poller3.set_twitch_session(build_tw_test_session(db3, &base3));
        poller3.poll_twitch_due().await;
        assert_eq!(s_hits3.load(Ordering::SeqCst), 1);
        assert_eq!(t_hits3.load(Ordering::SeqCst), 1);
        assert_eq!(v_hits3.load(Ordering::SeqCst), 0);
        assert!(
            poller3
                .next_sleep_duration(Instant::now())
                .expect("backoff scheduled")
                >= Duration::from_secs(60)
        );
        srv3.abort();
    }
}
