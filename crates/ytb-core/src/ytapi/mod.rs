//! YouTube Data API v3 クライアント基盤（FR-97、仕様決定 EC）。
//!
//! 3 層一方向依存（`model` / `util` のみに依存する純粋リーフドメインモジュール）を守り、
//! 任意設定 `youtube.api_key` が有効な間だけ公式 API を利用するための認証ヘッダ付与、
//! 独立 2 系統（共通枠 / `search.list` 枠）サーキットブレーカー、`key_invalid` ラッチ、
//! 指数バックオフ型クールダウン、および接続テストを提供する。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::de::{DeserializeOwned, IgnoredAny};
#[cfg(test)]
use serde_json::Value;
use thiserror::Error;
use tracing::warn;

use crate::model::{
    classify_kind, is_channel_id, is_video_id, MetaSnapshot, SearchResult, VideoRef,
    YtApiAvailability, YtApiStatus, YtApiTestOutcome,
};
use crate::util::http::{read_bounded_bytes, BoundedReadError};
use crate::util::lock;

/// YouTube Data API v3 応答 JSON の最大バイト数（8 MiB、CWE-400 対策）。
const MAX_JSON_BODY_BYTES: usize = 8 * 1024 * 1024;

mod parse;
pub(crate) use parse::next_la_midnight_plus_60s;
use parse::{
    describe_test_error, parse_error_reasons, parse_playlist_item, parse_video_item, LossyRoot,
    RawChannelsResponse, RawPlaylistItemsResponse, RawPlaylistsResponse, RawSearchResponse,
    RawVideosResponse,
};

/// `/videos` 用の部分応答 `fields` 指定。
/// `liveStreamingDetails` は空オブジェクト `{}` を含むオブジェクト存在自体で
/// `has_details` を判定するため、サブ展開せずオブジェクト丸ごと取得する。
const VIDEOS_FIELDS: &str = "items(id,snippet(title,channelId,channelTitle,description,publishedAt,liveBroadcastContent,thumbnails(maxres/url,standard/url,high/url,medium/url,default/url)),contentDetails/duration,liveStreamingDetails,statistics/viewCount)";
/// `/channels` 用の部分応答 `fields` 指定。
const CHANNELS_FIELDS: &str = "items(id)";
/// `/playlists` 用の部分応答 `fields` 指定。
const PLAYLISTS_FIELDS: &str = "items(snippet/title)";
/// `/playlistItems` 用の部分応答 `fields` 指定。
const PLAYLIST_ITEMS_FIELDS: &str = "nextPageToken,items(status/privacyStatus,snippet(title,videoOwnerChannelId,videoOwnerChannelTitle,resourceId/videoId,thumbnails(maxres/url,standard/url,high/url,medium/url,default/url)),contentDetails(videoId,videoPublishedAt))";
/// `/search` 用の部分応答 `fields` 指定。
const SEARCH_FIELDS: &str = "nextPageToken,items(id/videoId)";

/// YouTube Data API v3 キーの設定キー名（38 個目の設定キー、FR-97）。
pub const SETTING_YOUTUBE_API_KEY: &str = "youtube.api_key";

/// `videos.list` 1 リクエストあたりの最大 ID 件数（FR-98、仕様決定 ED）。
pub const VIDEOS_BATCH_MAX: usize = 50;

/// `playlistItems.list` 1 ページあたりの最大取得件数（FR-99）。
pub const PLAYLIST_ITEMS_PAGE_SIZE: usize = 50;

/// `playlistItems.list` の最大取得ページ数（50 * 100 = 最大 5,000 件）。
pub const PLAYLIST_ITEMS_MAX_PAGES: usize = 100;

/// `search.list` 1 ページあたりの最大取得件数（FR-100、仕様決定 EF）。
pub const SEARCH_LIST_PAGE_SIZE: usize = 50;

/// 1 回の検索コマンド呼び出しで `search.list` を進める最大ページ数（FR-100、仕様決定 EF）。
pub const SEARCH_MAX_PAGES_PER_CALL: usize = 2;

/// `SearchSession` のキャッシュ有効期間（10 分 = 600 秒、FR-100、仕様決定 EF）。
const SEARCH_SESSION_TTL_SECS: i64 = 600;

/// 本番 API のベース URL。ダンプインポート経由のキー流出を防ぐため定数固定とし、
/// 設定キーや環境変数での上書きは行わない（`#[cfg(test)]` のみモック注入可）。
const API_BASE: &str = "https://www.googleapis.com/youtube/v3";

#[cfg(any(test, feature = "test-support"))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const TRANSIENT_COOLDOWN_STEPS_SECS: [i64; 3] = [30, 60, 300];
const HEADER_API_KEY: HeaderName = HeaderName::from_static("x-goog-api-key");

/// YouTube Data API v3 のクォータバケット区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaBucket {
    /// 共通日次枠（10,000 units / 日、`videos.list` 等）。
    Shared,
    /// 検索専用枠（100 回 / 日、`search.list`）。
    Search,
}

#[derive(Debug, Error)]
pub enum YtApiError {
    #[error("YouTube Data API キーが設定されていません")]
    Unset,
    #[error("YouTube Data API キーが無効または利用不可としてラッチされています")]
    KeyInvalid,
    #[error("YouTube Data API の日次クォータ上限に達しています")]
    QuotaExhausted(QuotaBucket),
    #[error("YouTube Data API が一時クールダウン中です")]
    Cooldown,
    #[error("YouTube Data API キーの形式が不正です")]
    MalformedKey,
    #[error("YouTube Data API リクエスト対象が見つかりません (HTTP 404)")]
    NotFound,
    #[error("YouTube Data API が HTTP {0} を返しました")]
    Status(u16),
    #[error("YouTube Data API への通信に失敗しました: {0}")]
    Http(reqwest::Error),
    #[error("YouTube Data API の応答サイズが上限 ({limit} バイト) を超えました")]
    ResponseTooLarge { limit: usize },
    #[error("YouTube Data API の JSON 応答の解析に失敗しました: {0}")]
    Json(#[from] serde_json::Error),
}

impl YtApiError {
    /// ハイブリッド原則により、公式 API の未設定・無効キー・クォータ上限・
    /// 一時クールダウン・404・通信失敗はいずれも既存経路へのフォールバック対象とする。
    pub fn should_fallback(&self) -> bool {
        true
    }
}

/// `videos.list` 1 件分の統合パース結果（FR-98、仕様決定 ED）。
#[derive(Debug, Clone)]
pub struct YtVideoItem {
    pub video_id: String,
    pub video_ref: VideoRef,
    pub meta: MetaSnapshot,
    pub duration_sec: Option<i64>,
    pub view_count: Option<i64>,
}

/// `playlistItems.list` 1 件分のパース結果（FR-99、仕様決定 EE）。
#[derive(Debug, Clone)]
pub struct YtPlaylistItem {
    pub video_ref: VideoRef,
    pub published_at: Option<String>,
}

/// `playlists.list` + `playlistItems.list` の取得結果（FR-99、仕様決定 EE）。
#[derive(Debug, Clone)]
pub struct YtPlaylist {
    pub title: Option<String>,
    pub items: Vec<YtPlaylistItem>,
}

impl YtVideoItem {
    /// 初回解決向けの `kind` 判定（ガード 4）。
    /// 終了後（`actualEndTime` あり かつ 非配信中）の項目は `is_live_content = None` となり、
    /// 既に `current_kind == "premiere"` なら上書きせず `None`、新規解決時は `Some("live")` を返す。
    pub fn classify_kind_for_initial(&self, current_kind: &str) -> Option<&'static str> {
        let b = &self.meta.broadcast;
        if b.end_ms.is_some() && b.is_live_now != Some(true) && self.meta.is_live_content.is_none()
        {
            return if current_kind == "premiere" {
                None
            } else {
                Some("live")
            };
        }
        classify_kind(&self.meta)
    }

    /// 定期再確認・ライブ待機相乗り向けの `kind` 判定（ガード 4）。
    /// 終了後（`actualEndTime` あり かつ 非配信中）で `is_live_content = None` のときは
    /// `None` を返し、DB 側の既存 `kind`（特に `premiere`）を保持させる。
    pub fn classify_kind_for_refresh(&self) -> Option<&'static str> {
        let b = &self.meta.broadcast;
        if b.end_ms.is_some() && b.is_live_now != Some(true) && self.meta.is_live_content.is_none()
        {
            return None;
        }
        classify_kind(&self.meta)
    }

    /// `YtVideoItem` を検索画面向けの `SearchResult` へ変換する（FR-100、仕様決定 EF）。
    /// `channel_id` は正規 `UC...`（24 文字）を満たす値だけを採用する。
    pub fn to_search_result(&self) -> SearchResult {
        SearchResult {
            video_id: self.video_id.clone(),
            title: self.video_ref.title.clone(),
            channel_id: self
                .video_ref
                .channel_id
                .as_deref()
                .filter(|s| is_channel_id(s))
                .map(str::to_string),
            uploader_id: None,
            channel_title: self.video_ref.channel_title.clone(),
            duration_sec: self.duration_sec,
            view_count: self.view_count,
            thumbnail_url: self.video_ref.thumbnail_url.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct YtSearchOutcome {
    pub items: Vec<YtVideoItem>,
    pub has_more: bool,
}

#[derive(Clone)]
struct SearchSession {
    query: String,
    epoch: u64,
    created_at_sec: i64,
    items: Vec<YtVideoItem>,
    seen_ids: HashSet<String>,
    next_page_token: Option<String>,
    seen_tokens: HashSet<String>,
    exhausted: bool,
}

struct YtApiState {
    api_key: Option<String>,
    key_invalid: bool,
    shared_quota_until_sec: Option<i64>,
    search_quota_until_sec: Option<i64>,
    transient_cooldown_until_sec: Option<i64>,
    transient_streak: u32,
    session_epoch: u64,
    search_session: Option<SearchSession>,
}

/// YouTube Data API v3 クライアントとサーキットブレーカー状態。
pub struct YtApi {
    client: Client,
    timeout: Duration,
    api_base: String,
    state: Mutex<YtApiState>,
}

impl fmt::Debug for YtApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = lock(&self.state);
        f.debug_struct("YtApi")
            .field("configured", &st.api_key.is_some())
            .field("api_key", &st.api_key.as_ref().map(|_| "<redacted>"))
            .field("key_invalid", &st.key_invalid)
            .field("shared_quota_until_sec", &st.shared_quota_until_sec)
            .field("search_quota_until_sec", &st.search_quota_until_sec)
            .field(
                "transient_cooldown_until_sec",
                &st.transient_cooldown_until_sec,
            )
            .field("transient_streak", &st.transient_streak)
            .field("session_epoch", &st.session_epoch)
            .field("has_search_session", &st.search_session.is_some())
            .finish()
    }
}

fn normalize_key(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn now_utc_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(any(test, feature = "test-support"))]
fn build_client(connect_timeout: Duration, timeout: Duration) -> Client {
    crate::util::http::ensure_rustls_provider();
    Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .build()
        .expect("ytapi reqwest client")
}

impl YtApi {
    /// 設定済みの初期キーと共有 `reqwest::Client` を受け取って `YtApi` を構築する。
    /// 個別リクエストのタイムアウトは `HTTP_TIMEOUT` を `RequestBuilder::timeout` で維持する。
    pub fn with_client(initial_key: Option<String>, client: Client) -> Self {
        Self {
            client,
            timeout: HTTP_TIMEOUT,
            api_base: API_BASE.to_string(),
            state: Mutex::new(YtApiState {
                api_key: normalize_key(initial_key.as_deref()),
                key_invalid: false,
                shared_quota_until_sec: None,
                search_quota_until_sec: None,
                transient_cooldown_until_sec: None,
                transient_streak: 0,
                session_epoch: 0,
                search_session: None,
            }),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new(initial_key: Option<String>) -> Self {
        Self::with_client(initial_key, build_client(CONNECT_TIMEOUT, HTTP_TIMEOUT))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_base_url(initial_key: Option<String>, api_base: impl Into<String>) -> Self {
        let mut api = Self::new(initial_key);
        api.api_base = api_base.into();
        api
    }

    #[cfg(test)]
    pub(crate) fn with_test_timeouts(
        mut self,
        connect_timeout: Duration,
        timeout: Duration,
    ) -> Self {
        self.client = build_client(connect_timeout, timeout);
        self.timeout = timeout;
        self
    }

    /// `settings_set` によるキー変更通知。トリム後の文字列が実際に変化した場合のみ
    /// すべての遮断器・ラッチ・クールダウン・`session_epoch` をリセットする。
    pub fn on_key_changed(&self, raw: Option<&str>) {
        let next = normalize_key(raw);
        let mut st = lock(&self.state);
        if st.api_key == next {
            return;
        }
        st.api_key = next;
        st.key_invalid = false;
        st.shared_quota_until_sec = None;
        st.search_quota_until_sec = None;
        st.transient_cooldown_until_sec = None;
        st.transient_streak = 0;
        st.session_epoch = st.session_epoch.wrapping_add(1);
        st.search_session = None;
    }

    /// 現在の利用可否状態と次回リセット時刻（UTC epoch ms）を返す。
    pub fn status(&self) -> YtApiStatus {
        self.status_at(now_utc_sec())
    }

    pub(crate) fn status_at(&self, now_sec: i64) -> YtApiStatus {
        let mut st = lock(&self.state);
        clear_expired_breakers(&mut st, now_sec);
        let configured = st.api_key.is_some();
        let key_invalid = configured && st.key_invalid;
        let shared_quota_exhausted = configured && st.shared_quota_until_sec.is_some();
        let search_quota_exhausted = configured && st.search_quota_until_sec.is_some();
        let shared_reset_ms = if shared_quota_exhausted {
            st.shared_quota_until_sec.map(|s| s * 1_000)
        } else {
            None
        };
        let search_reset_ms = if search_quota_exhausted {
            st.search_quota_until_sec.map(|s| s * 1_000)
        } else {
            None
        };
        let state = if !configured {
            YtApiAvailability::Unset
        } else if key_invalid {
            YtApiAvailability::KeyInvalid
        } else if shared_quota_exhausted {
            YtApiAvailability::SharedQuota
        } else if search_quota_exhausted {
            YtApiAvailability::SearchQuota
        } else {
            YtApiAvailability::Active
        };
        YtApiStatus {
            state,
            configured,
            key_invalid,
            shared_quota_exhausted,
            search_quota_exhausted,
            shared_reset_ms,
            search_reset_ms,
        }
    }

    /// 指定バケットが現在利用可能か判定する（期限切れ遮断器は遅延クリアする）。
    pub fn can_use(&self, bucket: QuotaBucket) -> bool {
        self.can_use_at(bucket, now_utc_sec())
    }

    pub(crate) fn can_use_at(&self, bucket: QuotaBucket, now_sec: i64) -> bool {
        let mut st = lock(&self.state);
        clear_expired_breakers(&mut st, now_sec);
        if st.api_key.is_none() || st.key_invalid {
            return false;
        }
        if st.transient_cooldown_until_sec.is_some() {
            return false;
        }
        match bucket {
            QuotaBucket::Shared => st.shared_quota_until_sec.is_none(),
            QuotaBucket::Search => st.search_quota_until_sec.is_none(),
        }
    }

    /// 1 unit の `videos.list` 呼び出しで接続テストを行う。
    /// `candidate_key` がトリム後非空で保存済みキーと異なる場合は、保存済みキーの
    /// 遮断器・ラッチを書き換えずに候補キー単体をテストする。
    /// `None`（または空白のみ）や保存済みキーと一致する場合は保存済みキーをテストし、
    /// 成功時はラッチ・クールダウンを解除、拒否時は遮断器・ラッチへ記録する。
    pub async fn test_connection(&self, candidate_key: Option<&str>) -> YtApiTestOutcome {
        let candidate = normalize_key(candidate_key);
        let (key_to_test, is_saved_key) = {
            let st = lock(&self.state);
            match candidate {
                Some(c) => {
                    let is_saved = st.api_key.as_deref() == Some(c.as_str());
                    (c, is_saved)
                }
                None => match &st.api_key {
                    Some(saved) => (saved.clone(), true),
                    None => {
                        return YtApiTestOutcome {
                            ok: false,
                            reason: Some("API キーが設定されていません".to_string()),
                        };
                    }
                },
            }
        };

        match self
            .send_get_with_key::<IgnoredAny>(
                QuotaBucket::Shared,
                "/videos",
                &[("part", "id"), ("id", "dQw4w9WgXcQ")],
                &key_to_test,
                is_saved_key,
            )
            .await
        {
            Ok(_) => YtApiTestOutcome {
                ok: true,
                reason: None,
            },
            Err(err) => YtApiTestOutcome {
                ok: false,
                reason: Some(describe_test_error(&err)),
            },
        }
    }

    /// `videos.list` で最大 50 件チャンクごとに動画メタ・尺・放送状態を一括取得する（1 unit / 回）。
    /// 空白と重複 ID は除去し、空入力時は通信せず空マップを返す。
    pub async fn videos_list<S: AsRef<str>>(
        &self,
        video_ids: &[S],
    ) -> Result<HashMap<String, YtVideoItem>, YtApiError> {
        let mut unique: Vec<&str> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for id in video_ids {
            let s = id.as_ref().trim();
            if !s.is_empty() && seen.insert(s) {
                unique.push(s);
            }
        }
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let chunks: Vec<String> = unique
            .chunks(VIDEOS_BATCH_MAX)
            .map(|c| c.join(","))
            .collect();
        let mut out = HashMap::with_capacity(unique.len());
        if chunks.len() == 1 {
            let LossyRoot(resp) = self
                .get_typed::<LossyRoot<RawVideosResponse>>(
                    QuotaBucket::Shared,
                    "/videos",
                    &[
                        (
                            "part",
                            "snippet,contentDetails,liveStreamingDetails,statistics",
                        ),
                        ("fields", VIDEOS_FIELDS),
                        ("prettyPrint", "false"),
                        // `id=` をクエリ末尾に維持し、既存テストの `split("id=")` 抽出契約を保つ。
                        ("id", &chunks[0]),
                    ],
                )
                .await?;
            for item in &resp.items {
                if let Some(parsed) = parse_video_item(item) {
                    out.insert(parsed.video_id.clone(), parsed);
                }
            }
            return Ok(out);
        }

        let batch_key = self.check_usable_key(QuotaBucket::Shared)?;

        // チャンク数 > 1 のときのみ最大 3 並列で取得し、エラー（特に QuotaExhausted / KeyInvalid）時は
        // 残チャンクと実行中リクエストを即時キャンセルする。状態更新はバッチ集約時に 1 回だけ行う。
        let next_idx = AtomicUsize::new(0);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let run_worker = || async {
            let mut rx = cancel_rx.clone();
            let mut local_items = Vec::new();
            loop {
                if *rx.borrow() {
                    return Ok(local_items);
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                let Some(joined) = chunks.get(idx) else {
                    return Ok(local_items);
                };
                let params = [
                    (
                        "part",
                        "snippet,contentDetails,liveStreamingDetails,statistics",
                    ),
                    ("fields", VIDEOS_FIELDS),
                    ("prettyPrint", "false"),
                    ("id", joined.as_str()),
                ];
                let req = self.send_get_with_key::<LossyRoot<RawVideosResponse>>(
                    QuotaBucket::Shared,
                    "/videos",
                    &params,
                    &batch_key,
                    false,
                );
                let res = tokio::select! {
                    biased;
                    _ = rx.changed() => return Ok(local_items),
                    res = req => res,
                };
                match res {
                    Ok(LossyRoot(resp)) => {
                        for item in &resp.items {
                            if let Some(parsed) = parse_video_item(item) {
                                local_items.push(parsed);
                            }
                        }
                    }
                    Err(e) => {
                        let _ = cancel_tx.send(true);
                        return Err(e);
                    }
                }
            }
        };

        let results: Vec<Result<Vec<YtVideoItem>, YtApiError>> = if chunks.len() == 2 {
            let (a, b) = tokio::join!(run_worker(), run_worker());
            vec![a, b]
        } else {
            let (a, b, c) = tokio::join!(run_worker(), run_worker(), run_worker());
            vec![a, b, c]
        };

        let mut saw_key_invalid = false;
        let mut saw_quota_exhausted = false;
        let mut saw_transient = false;
        let mut saw_any_err = false;
        let mut fatal_err: Option<YtApiError> = None;
        let mut first_err: Option<YtApiError> = None;
        for res in results {
            match res {
                Ok(items) => {
                    for parsed in items {
                        out.insert(parsed.video_id.clone(), parsed);
                    }
                }
                Err(e) => {
                    saw_any_err = true;
                    match &e {
                        YtApiError::KeyInvalid | YtApiError::MalformedKey => {
                            saw_key_invalid = true;
                        }
                        YtApiError::QuotaExhausted(_) => {
                            saw_quota_exhausted = true;
                        }
                        YtApiError::Http(_) | YtApiError::ResponseTooLarge { .. } => {
                            saw_transient = true;
                        }
                        YtApiError::Status(code) if *code == 429 || *code >= 500 => {
                            saw_transient = true;
                        }
                        _ => {}
                    }
                    if matches!(e, YtApiError::QuotaExhausted(_) | YtApiError::KeyInvalid)
                        && fatal_err.is_none()
                    {
                        fatal_err = Some(e);
                    } else if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if !saw_any_err {
            self.record_success(&batch_key, QuotaBucket::Shared);
        } else if saw_key_invalid || saw_quota_exhausted {
            let now_sec = now_utc_sec();
            let mut st = lock(&self.state);
            if st.api_key.as_deref() == Some(batch_key.as_str()) {
                if saw_key_invalid {
                    st.key_invalid = true;
                }
                if saw_quota_exhausted {
                    st.shared_quota_until_sec = Some(next_la_midnight_plus_60s(now_sec));
                }
            }
        } else if saw_transient {
            self.record_transient_failure(&batch_key, now_utc_sec());
        }
        if let Some(e) = fatal_err.or(first_err) {
            return Err(e);
        }
        Ok(out)
    }

    /// `channels.list(part=id, forHandle)` で `@handle` から `UC...` チャンネル ID を解決する（1 unit、FR-99・仕様決定 EE）。
    /// 空ハンドルや該当なし（空 `items`）は `Ok(None)`、HTTP 404 は `Err(YtApiError::NotFound)` を返す。
    pub async fn resolve_channel_handle(&self, handle: &str) -> Result<Option<String>, YtApiError> {
        let clean = handle.trim().trim_start_matches('@').trim();
        if clean.is_empty() {
            return Ok(None);
        }
        let for_handle = format!("@{clean}");
        let LossyRoot(resp) = self
            .get_typed::<LossyRoot<RawChannelsResponse>>(
                QuotaBucket::Shared,
                "/channels",
                &[
                    ("part", "id"),
                    ("forHandle", &for_handle),
                    ("fields", CHANNELS_FIELDS),
                    ("prettyPrint", "false"),
                ],
            )
            .await?;
        let id = resp
            .items
            .first()
            .and_then(|item| item.id.as_deref())
            .map(str::trim)
            .filter(|s| is_channel_id(s))
            .map(str::to_string);
        Ok(id)
    }

    /// `playlists.list`（`fetch_title == true` 時のみ）と `playlistItems.list` でプレイリスト項目を一括取得する（FR-99、仕様決定 EE）。
    /// `fetch_title == true` かつ `playlists.list` の `items` が空または欠落している場合は `playlistItems.list` を呼ばず `Err(YtApiError::NotFound)` を返す。
    /// `status.privacyStatus` が `"public"` または `"unlisted"` の項目のみを採用し、最大 100 ページ（5,000 件）までページネーションする。
    pub async fn playlist_items(
        &self,
        playlist_id: &str,
        fetch_title: bool,
    ) -> Result<YtPlaylist, YtApiError> {
        let id = playlist_id.trim();
        if id.is_empty() {
            return Err(YtApiError::NotFound);
        }

        let title = if fetch_title {
            let LossyRoot(resp) = self
                .get_typed::<LossyRoot<RawPlaylistsResponse>>(
                    QuotaBucket::Shared,
                    "/playlists",
                    &[
                        ("part", "snippet"),
                        ("id", id),
                        ("fields", PLAYLISTS_FIELDS),
                        ("prettyPrint", "false"),
                    ],
                )
                .await?;
            let first = resp.items.first().ok_or(YtApiError::NotFound)?;
            first
                .snippet
                .as_ref()
                .and_then(|s| s.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };

        let max_results = PLAYLIST_ITEMS_PAGE_SIZE.to_string();
        let mut items = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();

        for _ in 0..PLAYLIST_ITEMS_MAX_PAGES {
            let mut query = vec![
                ("part", "snippet,contentDetails,status"),
                ("playlistId", id),
                ("maxResults", max_results.as_str()),
                ("fields", PLAYLIST_ITEMS_FIELDS),
                ("prettyPrint", "false"),
            ];
            if let Some(ref tok) = page_token {
                query.push(("pageToken", tok.as_str()));
            }
            let LossyRoot(resp) = self
                .get_typed::<LossyRoot<RawPlaylistItemsResponse>>(
                    QuotaBucket::Shared,
                    "/playlistItems",
                    &query,
                )
                .await?;
            for item in &resp.items {
                if let Some(parsed) = parse_playlist_item(item) {
                    items.push(parsed);
                }
            }
            let next = resp
                .next_page_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match next {
                Some(tok) if seen_tokens.insert(tok.clone()) => {
                    page_token = Some(tok);
                }
                _ => break,
            }
        }

        Ok(YtPlaylist { title, items })
    }

    /// `search.list(part=id, type=video, maxResults=50)` と `videos.list` を併用して
    /// 検索結果を取得・補完し、`SearchSession`（10 分 TTL）で段階ページネーションをキャッシュする
    /// （FR-100、仕様決定 EF）。
    /// 1 回の呼び出しで最大 `max_pages` ページ（既定 2 ページ）まで進め、`enough(&items)` が
    /// `true` になった時点で早期打ち切りする。`search.list` へ `relatedToVideoId` は絶対に含めない。
    pub async fn search_videos<F>(
        &self,
        query: &str,
        max_pages: usize,
        enough: F,
    ) -> Result<YtSearchOutcome, YtApiError>
    where
        F: Fn(&[YtVideoItem]) -> bool,
    {
        self.search_videos_at(query, max_pages, now_utc_sec(), enough)
            .await
    }

    pub(crate) async fn search_videos_at<F>(
        &self,
        query: &str,
        max_pages: usize,
        now_sec: i64,
        enough: F,
    ) -> Result<YtSearchOutcome, YtApiError>
    where
        F: Fn(&[YtVideoItem]) -> bool,
    {
        let q = query.trim();
        if q.is_empty() {
            return Ok(YtSearchOutcome {
                items: Vec::new(),
                has_more: false,
            });
        }

        let (start_epoch, has_cached_session, mut sess) = {
            let mut st = lock(&self.state);
            clear_expired_breakers(&mut st, now_sec);
            if st.api_key.is_none() {
                return Err(YtApiError::Unset);
            }
            if st.key_invalid {
                return Err(YtApiError::KeyInvalid);
            }
            let epoch = st.session_epoch;
            let cached = st.search_session.as_ref().filter(|s| {
                s.query == q
                    && s.epoch == epoch
                    && now_sec.saturating_sub(s.created_at_sec) < SEARCH_SESSION_TTL_SECS
            });
            match cached {
                Some(s) => (epoch, true, s.clone()),
                None => (
                    epoch,
                    false,
                    SearchSession {
                        query: q.to_string(),
                        epoch,
                        created_at_sec: now_sec,
                        items: Vec::new(),
                        seen_ids: HashSet::new(),
                        next_page_token: None,
                        seen_tokens: HashSet::new(),
                        exhausted: false,
                    },
                ),
            }
        };

        if has_cached_session && (enough(&sess.items) || sess.exhausted) {
            return Ok(YtSearchOutcome {
                has_more: !sess.exhausted,
                items: sess.items,
            });
        }

        let max_results = SEARCH_LIST_PAGE_SIZE.to_string();
        let mut fetched_any_page = has_cached_session;

        for _ in 0..max_pages {
            if sess.exhausted || (fetched_any_page && sess.next_page_token.is_none()) {
                sess.exhausted = true;
                break;
            }

            {
                let mut st = lock(&self.state);
                clear_expired_breakers(&mut st, now_sec);
                if st.api_key.is_none() {
                    return Err(YtApiError::Unset);
                }
                if st.key_invalid {
                    return Err(YtApiError::KeyInvalid);
                }
                if st.transient_cooldown_until_sec.is_some() {
                    return Err(YtApiError::Cooldown);
                }
                if st.search_quota_until_sec.is_some() {
                    return Err(YtApiError::QuotaExhausted(QuotaBucket::Search));
                }
                if st.shared_quota_until_sec.is_some() {
                    return Err(YtApiError::QuotaExhausted(QuotaBucket::Shared));
                }
            }

            let mut params = vec![
                ("part", "id"),
                ("type", "video"),
                ("maxResults", max_results.as_str()),
                ("q", q),
                ("fields", SEARCH_FIELDS),
                ("prettyPrint", "false"),
            ];
            let page_tok_holder = sess.next_page_token.clone();
            if let Some(ref tok) = page_tok_holder {
                params.push(("pageToken", tok.as_str()));
            }

            let LossyRoot(resp) = self
                .get_typed::<LossyRoot<RawSearchResponse>>(QuotaBucket::Search, "/search", &params)
                .await?;
            fetched_any_page = true;

            let mut new_ids: Vec<String> = Vec::new();
            for item in &resp.items {
                let Some(vid) = item
                    .id
                    .as_ref()
                    .and_then(|id| id.video_id.as_deref())
                    .map(str::trim)
                    .filter(|s| is_video_id(s))
                else {
                    continue;
                };
                if sess.seen_ids.insert(vid.to_string()) {
                    new_ids.push(vid.to_string());
                }
            }

            let next_tok = resp
                .next_page_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match next_tok {
                Some(tok) if sess.seen_tokens.insert(tok.clone()) => {
                    sess.next_page_token = Some(tok);
                    sess.exhausted = false;
                }
                _ => {
                    sess.next_page_token = None;
                    sess.exhausted = true;
                }
            }

            if !new_ids.is_empty() {
                let mut map = self.videos_list(&new_ids).await?;
                for vid in &new_ids {
                    if let Some(item) = map.remove(vid) {
                        sess.items.push(item);
                    }
                }
            }

            {
                let mut st = lock(&self.state);
                if st.session_epoch != start_epoch {
                    return Ok(YtSearchOutcome {
                        has_more: false,
                        items: sess.items,
                    });
                }
                st.search_session = Some(sess.clone());
            }

            if enough(&sess.items) || sess.exhausted {
                break;
            }
        }

        Ok(YtSearchOutcome {
            has_more: !sess.exhausted,
            items: sess.items,
        })
    }

    fn check_usable_key(&self, bucket: QuotaBucket) -> Result<String, YtApiError> {
        let now_sec = now_utc_sec();
        let mut st = lock(&self.state);
        clear_expired_breakers(&mut st, now_sec);
        let Some(k) = st.api_key.clone() else {
            return Err(YtApiError::Unset);
        };
        if st.key_invalid {
            return Err(YtApiError::KeyInvalid);
        }
        if st.transient_cooldown_until_sec.is_some() {
            return Err(YtApiError::Cooldown);
        }
        let quota_blocked = match bucket {
            QuotaBucket::Shared => st.shared_quota_until_sec.is_some(),
            QuotaBucket::Search => st.search_quota_until_sec.is_some(),
        };
        if quota_blocked {
            return Err(YtApiError::QuotaExhausted(bucket));
        }
        Ok(k)
    }

    /// 保存済みキーと指定バケットを使って GET リクエストを送り、型付き JSON 応答を得る（遮断器チェック込み）。
    async fn get_typed<T: DeserializeOwned>(
        &self,
        bucket: QuotaBucket,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, YtApiError> {
        let key = self.check_usable_key(bucket)?;
        self.send_get_with_key::<T>(bucket, path, query, &key, true)
            .await
    }

    /// 保存済みキーと指定バケットを使って GET リクエストを送る（遮断器チェック込み、テスト互換用）。
    #[cfg(test)]
    pub(crate) async fn get_json(
        &self,
        bucket: QuotaBucket,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, YtApiError> {
        self.get_typed::<Value>(bucket, path, query).await
    }

    async fn send_get_with_key<T: DeserializeOwned>(
        &self,
        bucket: QuotaBucket,
        path: &str,
        query: &[(&str, &str)],
        api_key: &str,
        mutate_saved_state: bool,
    ) -> Result<T, YtApiError> {
        let mut header_val = match HeaderValue::from_str(api_key) {
            Ok(v) => v,
            Err(_) => {
                if mutate_saved_state {
                    let mut st = lock(&self.state);
                    if st.api_key.as_deref() == Some(api_key) {
                        st.key_invalid = true;
                    }
                }
                return Err(YtApiError::MalformedKey);
            }
        };
        header_val.set_sensitive(true);

        let url = format!("{}{}", self.api_base.trim_end_matches('/'), path);
        let resp = self
            .client
            .get(&url)
            .timeout(self.timeout)
            .query(query)
            .header(HEADER_API_KEY, header_val)
            .send()
            .await
            .map_err(|e| e.without_url());

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                if mutate_saved_state {
                    self.record_transient_failure(api_key, now_utc_sec());
                }
                warn!(error = %e, "YouTube Data API への HTTP 送信に失敗");
                return Err(YtApiError::Http(e));
            }
        };

        let status = resp.status();
        let content_len = resp.content_length();
        let bytes = match read_bounded_bytes(resp, MAX_JSON_BODY_BYTES).await {
            Ok(b) => b,
            Err(BoundedReadError::Http(e)) => {
                let e = e.without_url();
                if mutate_saved_state {
                    self.record_transient_failure(api_key, now_utc_sec());
                }
                warn!(
                    error = %e,
                    status = status.as_u16(),
                    "YouTube Data API 応答本文の受信に失敗"
                );
                return Err(YtApiError::Http(e));
            }
            Err(BoundedReadError::TooLarge { limit, actual }) => {
                if mutate_saved_state {
                    self.record_transient_failure(api_key, now_utc_sec());
                }
                warn!(
                    limit,
                    ?actual,
                    status = status.as_u16(),
                    "YouTube Data API 応答本文がサイズ上限を超過"
                );
                return Err(YtApiError::ResponseTooLarge { limit });
            }
        };
        crate::util::perf::log_http_rx("ytapi", status.as_u16(), content_len, bytes.len());
        if status.is_success() {
            let parsed = serde_json::from_slice::<T>(&bytes)?;
            if mutate_saved_state {
                self.record_success(api_key, bucket);
            }
            return Ok(parsed);
        }

        let body = String::from_utf8_lossy(&bytes);
        let err = self.handle_error_response(
            bucket,
            status,
            &body,
            api_key,
            mutate_saved_state,
            now_utc_sec(),
        );
        Err(err)
    }

    fn record_success(&self, api_key: &str, bucket: QuotaBucket) {
        let mut st = lock(&self.state);
        if st.api_key.as_deref() != Some(api_key) {
            return;
        }
        st.key_invalid = false;
        st.transient_cooldown_until_sec = None;
        st.transient_streak = 0;
        match bucket {
            QuotaBucket::Shared => st.shared_quota_until_sec = None,
            QuotaBucket::Search => st.search_quota_until_sec = None,
        }
    }

    fn record_transient_failure(&self, api_key: &str, now_sec: i64) {
        let mut st = lock(&self.state);
        if st.api_key.as_deref() != Some(api_key) {
            return;
        }
        let idx = (st.transient_streak as usize).min(TRANSIENT_COOLDOWN_STEPS_SECS.len() - 1);
        let delay = TRANSIENT_COOLDOWN_STEPS_SECS[idx];
        st.transient_cooldown_until_sec = Some(now_sec + delay);
        st.transient_streak = st.transient_streak.saturating_add(1);
    }

    fn handle_error_response(
        &self,
        bucket: QuotaBucket,
        status: StatusCode,
        body: &str,
        api_key: &str,
        mutate_saved_state: bool,
        now_sec: i64,
    ) -> YtApiError {
        let reasons = parse_error_reasons(body);
        let is_key_invalid = (status == StatusCode::BAD_REQUEST
            && reasons
                .iter()
                .any(|r| matches!(r.as_str(), "keyInvalid" | "API_KEY_INVALID")))
            || status == StatusCode::UNAUTHORIZED
            || (status == StatusCode::FORBIDDEN
                && reasons.iter().any(|r| {
                    matches!(
                        r.as_str(),
                        "keyExpired" | "accessNotConfigured" | "ipRefererBlocked"
                    )
                }));
        if is_key_invalid {
            if mutate_saved_state {
                let mut st = lock(&self.state);
                if st.api_key.as_deref() == Some(api_key) {
                    st.key_invalid = true;
                }
            }
            return YtApiError::KeyInvalid;
        }

        let is_quota = status == StatusCode::FORBIDDEN
            && reasons.iter().any(|r| {
                matches!(
                    r.as_str(),
                    "quotaExceeded"
                        | "dailyLimitExceeded"
                        | "rateLimitExceeded"
                        | "userRateLimitExceeded"
                        | "dailyLimitExceededUnreg"
                )
            });
        if is_quota {
            if mutate_saved_state {
                let reset_sec = next_la_midnight_plus_60s(now_sec);
                let mut st = lock(&self.state);
                if st.api_key.as_deref() == Some(api_key) {
                    match bucket {
                        QuotaBucket::Shared => st.shared_quota_until_sec = Some(reset_sec),
                        QuotaBucket::Search => st.search_quota_until_sec = Some(reset_sec),
                    }
                }
            }
            return YtApiError::QuotaExhausted(bucket);
        }

        if status == StatusCode::NOT_FOUND {
            return YtApiError::NotFound;
        }

        if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
            && mutate_saved_state
        {
            self.record_transient_failure(api_key, now_sec);
        }

        YtApiError::Status(status.as_u16())
    }
}

fn clear_expired_breakers(st: &mut YtApiState, now_sec: i64) {
    if st.shared_quota_until_sec.is_some_and(|u| u <= now_sec) {
        st.shared_quota_until_sec = None;
    }
    if st.search_quota_until_sec.is_some_and(|u| u <= now_sec) {
        st.search_quota_until_sec = None;
    }
    if st
        .transient_cooldown_until_sec
        .is_some_and(|u| u <= now_sec)
    {
        st.transient_cooldown_until_sec = None;
    }
}

#[cfg(test)]
mod tests;
