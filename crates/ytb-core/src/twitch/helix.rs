//! Twitch Helix API クライアント（純粋リーフモジュール、Issue #675）。
//!
//! `C-07 (rust-cycles)` 遵守のため、依存先は `crate::model` と `crate::util` のみに限定し、
//! 兄弟サブモジュール（`auth` / `irc`）への参照を一切持たない。
//! DB 読み書き・トークン取得・401 時の単発自動リフレッシュ・ポーリング統合は上位層が担う。
//!
//! ## セキュリティ設計
//! - ベース URL は `https://api.twitch.tv/helix` に定数固定する
//!   （`#[cfg(test)]` ビルドのみモック URL 差し替えを許可する）。
//! - 認証ヘッダ（`Authorization: Bearer <token>`・`Client-Id`）はすべて
//!   `HeaderValue::set_sensitive(true)` を付与し、リダイレクト非追跡で送信する。
//! - `reqwest::Error` は必ず `without_url()` を経由させ、認証情報や生ボディを
//!   エラー型・ログ・`Debug` 出力へ残さない。
//! - 応答ボディは `read_bounded_bytes` で上限付き読み取りを行う（CWE-400 対策）。

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::StatusCode;
use serde::Deserialize;
use thiserror::Error;

use crate::model::{is_allowed_thumbnail_url, ChannelKey, MediaId};
use crate::util::http::{ensure_rustls_provider, read_bounded_bytes, BoundedReadError};
use crate::util::{iso8601_ms, iso_utc};

/// Twitch Helix API 本番ベース URL（末尾スラッシュなし）。
pub const TWITCH_HELIX_BASE_URL: &str = "https://api.twitch.tv/helix";

/// Helix API 1 リクエストあたりのバッチ件数上限（`/users`・`/streams`・`first` 共通）。
pub const MAX_HELIX_BATCH: usize = 100;

/// `/channels/followed` ページネーションの既定上限ページ数（100 件/ページ × 50 = 5,000 件）。
pub const DEFAULT_MAX_FOLLOW_PAGES: usize = 50;

/// `/channels/followed` ページネーションの防御的絶対上限ページ数。
pub const MAX_FOLLOW_PAGES_HARD_CAP: usize = 50;

/// 配信・VOD サムネイルテンプレートの既定解像度（幅・高さ）。
pub const DEFAULT_THUMB_WIDTH: u32 = 640;
pub const DEFAULT_THUMB_HEIGHT: u32 = 360;

/// Helix 認証用 `Client-Id` ヘッダ名（`auth.rs` と非依存のため独立定義）。
const HEADER_CLIENT_ID: &str = "client-id";
/// Helix レート制限残量ヘッダ名。
const HEADER_RATELIMIT_REMAINING: &str = "ratelimit-remaining";
/// Helix レート制限リセット時刻（UTC epoch 秒）ヘッダ名。
const HEADER_RATELIMIT_RESET: &str = "ratelimit-reset";

/// 認証値（`Client-Id` / アクセストークン）の防御的上限長（バイト）。
const MAX_AUTH_VALUE_LEN: usize = 2048;
/// ページネーションカーソルの防御的上限長（バイト）。
const MAX_CURSOR_LEN: usize = 512;
/// 単一 Helix JSON 応答の読み取り上限（2 MiB、CWE-400 対策）。
const MAX_HELIX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// 単一 HTTP リクエストの既定タイムアウト。
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// HTTP 429 応答時に `Ratelimit-Reset` が無い・不正な場合の待機秒数。
const DEFAULT_RATE_LIMIT_COOLDOWN_SECS: u64 = 60;
/// `Ratelimit-Remaining: 0` 時に `Ratelimit-Reset` が無い・不正な場合の待機秒数。
const DEFAULT_ZERO_REMAINING_COOLDOWN_SECS: u64 = 30;
/// レート制限待機秒数の防御的上限（5 分）。
const MAX_RATE_LIMIT_WAIT_SECS: u64 = 300;
/// 連続一時障害（5xx / 通信失敗）でサーキットブレーカーを開くしきい値。
const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
/// サーキットブレーカー開放時の既定クールダウン時間。
const DEFAULT_CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(30);

/// Helix API 呼び出し用の認証資格情報。`Debug` 出力は常に伏せ字化する。
#[derive(Clone, PartialEq, Eq)]
pub struct HelixAuth {
    client_id: String,
    access_token: String,
}

impl HelixAuth {
    /// `client_id` と `access_token` を検証して認証情報を構築する。
    pub fn new(
        client_id: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Result<Self, HelixError> {
        let client_id = validate_secret_field(client_id.into())?;
        let access_token = validate_secret_field(access_token.into())?;
        Ok(Self {
            client_id,
            access_token,
        })
    }

    /// 保持するアクセストークンが指定値と一致するか返す（401 多重リフレッシュ防止用）。
    pub fn matches_access_token(&self, token: &str) -> bool {
        self.access_token == token.trim()
    }

    fn build_headers(&self) -> Result<HeaderMap, HelixError> {
        let mut auth_hv = HeaderValue::from_str(&format!("Bearer {}", self.access_token))
            .map_err(|_| HelixError::InvalidCredential)?;
        auth_hv.set_sensitive(true);
        let mut cid_hv =
            HeaderValue::from_str(&self.client_id).map_err(|_| HelixError::InvalidCredential)?;
        cid_hv.set_sensitive(true);

        let mut headers = HeaderMap::with_capacity(2);
        headers.insert(AUTHORIZATION, auth_hv);
        headers.insert(HeaderName::from_static(HEADER_CLIENT_ID), cid_hv);
        Ok(headers)
    }
}

impl fmt::Debug for HelixAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HelixAuth")
            .field("client_id", &"***")
            .field("access_token", &"***")
            .finish()
    }
}

fn validate_secret_field(raw: String) -> Result<String, HelixError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_AUTH_VALUE_LEN
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(HelixError::InvalidCredential);
    }
    Ok(trimmed.to_string())
}

/// Helix API 処理の構造化エラー。トークン・URL・生ボディを保持しない。
#[derive(Debug, Error)]
pub enum HelixError {
    #[error("Twitch Helix 認証資格情報が不正です")]
    InvalidCredential,
    #[error("Twitch Helix 入力パラメータが不正です")]
    InvalidInput,
    #[error("Twitch Helix 認証トークンが無効または失効しています (HTTP 401)")]
    Unauthorized,
    #[error("Twitch Helix API のレート制限中です (retry_after={retry_after_secs}s)")]
    RateLimited { retry_after_secs: u64 },
    #[error(
        "Twitch Helix API のサーキットブレーカーが開放中です (retry_after={retry_after_secs}s)"
    )]
    CircuitOpen { retry_after_secs: u64 },
    #[error("Twitch Helix API との通信に失敗しました: {0}")]
    Http(reqwest::Error),
    #[error("Twitch Helix API の応答サイズが上限を超えています")]
    ResponseTooLarge,
    #[error("Twitch Helix API の応答形式が不正です")]
    InvalidResponse,
    #[error("Twitch Helix API がエラー応答を返しました (status={status})")]
    ApiError { status: u16 },
}

impl HelixError {
    /// HTTP 401 失効エラー（上位層で単発自動リフレッシュ対象）かどうかを返す。
    pub const fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized)
    }
}

/// レート制限・サーキットブレーカー状態の診断スナップショット。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelixRateLimitSnapshot {
    pub remaining: Option<u32>,
    pub reset_at_epoch_sec: Option<i64>,
    pub rate_limited_for_secs: u64,
    pub circuit_open_for_secs: u64,
    pub consecutive_failures: u32,
}

#[derive(Debug, Default)]
struct RateLimitState {
    remaining: Option<u32>,
    reset_at_epoch_sec: Option<i64>,
    rate_limited_until: Option<Instant>,
    circuit_open_until: Option<Instant>,
    consecutive_failures: u32,
}

/// `GET /videos` の取得種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelixVideoType {
    Archive,
    Highlight,
    Upload,
    All,
}

impl HelixVideoType {
    pub const fn as_query_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Highlight => "highlight",
            Self::Upload => "upload",
            Self::All => "all",
        }
    }
}

/// `GET /users` の 1 ユーザー分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixUser {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub profile_image_url: Option<String>,
}

impl HelixUser {
    /// 正規化済みの `ChannelKey::TwitchUser` を返す。
    pub fn channel_key(&self) -> ChannelKey {
        ChannelKey::TwitchUser(self.id.clone())
    }
}

/// `GET /streams` の 1 配信分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixStream {
    pub id: String,
    pub user_id: String,
    pub user_login: String,
    pub user_name: String,
    pub game_name: String,
    pub stream_type: String,
    pub title: String,
    pub viewer_count: u64,
    /// UTC ISO-8601（`YYYY-MM-DDTHH:MM:SS+00:00`）へ正規化済みの開始時刻。
    pub started_at: Option<String>,
    pub started_at_ms: Option<i64>,
    /// `{width}x{height}` 解決済みかつ許可ホスト検証済みのサムネイル URL。
    pub thumbnail_url: Option<String>,
}

impl HelixStream {
    pub fn is_live(&self) -> bool {
        self.stream_type.eq_ignore_ascii_case("live")
    }

    pub fn media_id(&self) -> MediaId {
        MediaId::TwitchLive(self.user_login.clone())
    }

    pub fn channel_key(&self) -> ChannelKey {
        ChannelKey::TwitchUser(self.user_id.clone())
    }
}

/// `GET /videos` の 1 VOD 分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixVideo {
    pub id: String,
    pub stream_id: Option<String>,
    pub user_id: String,
    pub user_login: String,
    pub user_name: String,
    pub title: String,
    pub description: String,
    /// UTC ISO-8601（`YYYY-MM-DDTHH:MM:SS+00:00`）へ正規化済みの作成時刻。
    pub created_at: Option<String>,
    /// UTC ISO-8601（`YYYY-MM-DDTHH:MM:SS+00:00`）へ正規化済みの公開時刻。
    pub published_at: Option<String>,
    pub published_at_ms: Option<i64>,
    /// `%{width}x%{height}` / `{width}x{height}` 解決済みかつ許可ホスト検証済みのサムネイル URL。
    pub thumbnail_url: Option<String>,
    pub video_type: String,
    pub duration: String,
    pub view_count: u64,
}

impl HelixVideo {
    pub fn media_id(&self) -> MediaId {
        MediaId::TwitchVod(self.id.clone())
    }

    pub fn channel_key(&self) -> ChannelKey {
        ChannelKey::TwitchUser(self.user_id.clone())
    }
}

/// `GET /channels/followed` の 1 チャンネル分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixFollowedChannel {
    pub broadcaster_id: String,
    pub broadcaster_login: String,
    pub broadcaster_name: String,
    /// UTC ISO-8601（`YYYY-MM-DDTHH:MM:SS+00:00`）へ正規化済みのフォロー日時。
    pub followed_at: Option<String>,
}

impl HelixFollowedChannel {
    pub fn channel_key(&self) -> ChannelKey {
        ChannelKey::TwitchUser(self.broadcaster_id.clone())
    }
}

/// ページネーション付き単一ページ応答。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixPage<T> {
    pub data: Vec<T>,
    pub cursor: Option<String>,
}

/// `/channels/followed` の全ページ取得結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelixFollowedChannels {
    pub channels: Vec<HelixFollowedChannel>,
    /// 重複カーソル検出またはページ上限到達で打ち切った場合に `true`。
    pub truncated: bool,
}

// ---- JSON 逆シリアル化用内部 DTO ----

#[derive(Deserialize)]
struct RawHelixPage<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    pagination: Option<RawPagination>,
}

#[derive(Deserialize)]
struct RawPagination {
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct RawUser {
    id: String,
    login: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    profile_image_url: String,
}

#[derive(Deserialize)]
struct RawStream {
    id: String,
    user_id: String,
    user_login: String,
    #[serde(default)]
    user_name: String,
    #[serde(default)]
    game_name: String,
    #[serde(rename = "type", default)]
    stream_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    viewer_count: u64,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
    thumbnail_url: String,
}

#[derive(Deserialize)]
struct RawVideo {
    id: String,
    #[serde(default)]
    stream_id: Option<String>,
    user_id: String,
    user_login: String,
    #[serde(default)]
    user_name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    thumbnail_url: String,
    #[serde(rename = "type", default)]
    video_type: String,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    view_count: u64,
}

#[derive(Deserialize)]
struct RawFollowedChannel {
    broadcaster_id: String,
    broadcaster_login: String,
    #[serde(default)]
    broadcaster_name: String,
    #[serde(default)]
    followed_at: String,
}

/// サムネイル URL テンプレートの `{width}` / `%{width}` および `{height}` / `%{height}` を解決し、
/// 許可済み Twitch / YouTube 画像 CDN か検証して返す。
pub fn resolve_thumbnail_template(template: &str, width: u32, height: u32) -> Option<String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return None;
    }
    let w = width.to_string();
    let h = height.to_string();
    let resolved = trimmed
        .replace("%{width}", &w)
        .replace("%{height}", &h)
        .replace("{width}", &w)
        .replace("{height}", &h);
    if resolved.contains('{') || resolved.contains('}') {
        return None;
    }
    is_allowed_thumbnail_url(&resolved).then_some(resolved)
}

fn normalize_utc_timestamp(raw: &str) -> (Option<String>, Option<i64>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    match iso8601_ms(trimmed) {
        Some(ms) => (Some(iso_utc(ms)), Some(ms)),
        None => (None, None),
    }
}

fn validate_numeric_id(raw: &str) -> Result<String, HelixError> {
    let id = raw.trim();
    if matches!(
        ChannelKey::parse(&format!("tw:u:{id}")),
        Some(ChannelKey::TwitchUser(_))
    ) {
        Ok(id.to_string())
    } else {
        Err(HelixError::InvalidInput)
    }
}

fn validate_vod_id(raw: &str) -> Result<String, HelixError> {
    let id = raw.trim();
    if matches!(
        MediaId::parse(&format!("tw:vod:{id}")),
        Some(MediaId::TwitchVod(_))
    ) {
        Ok(id.to_string())
    } else {
        Err(HelixError::InvalidResponse)
    }
}

fn normalize_login_input(raw: &str) -> Result<String, HelixError> {
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(
        ChannelKey::parse(&format!("tw:l:{lower}")),
        Some(ChannelKey::TwitchLogin(_))
    ) {
        Ok(lower)
    } else {
        Err(HelixError::InvalidInput)
    }
}

fn validate_response_login(raw: &str) -> Result<String, HelixError> {
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(
        ChannelKey::parse(&format!("tw:l:{lower}")),
        Some(ChannelKey::TwitchLogin(_))
    ) {
        Ok(lower)
    } else {
        Err(HelixError::InvalidResponse)
    }
}

fn validate_response_user_id(raw: &str) -> Result<String, HelixError> {
    validate_numeric_id(raw).map_err(|_| HelixError::InvalidResponse)
}

fn validate_cursor(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CURSOR_LEN || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn dedup_preserve_order<F>(items: &[&str], normalize: F) -> Result<Vec<String>, HelixError>
where
    F: Fn(&str) -> Result<String, HelixError>,
{
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let norm = normalize(item)?;
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

fn now_utc_epoch_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn parse_header_u32(headers: &HeaderMap, name: &str) -> Option<u32> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn parse_header_i64(headers: &HeaderMap, name: &str) -> Option<i64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn cooldown_secs_from_reset(reset_epoch: Option<i64>, fallback_secs: u64) -> u64 {
    match reset_epoch {
        Some(reset) => {
            let now = now_utc_epoch_sec();
            if reset <= now {
                1
            } else {
                (reset.saturating_sub(now) as u64).clamp(1, MAX_RATE_LIMIT_WAIT_SECS)
            }
        }
        None => fallback_secs.clamp(1, MAX_RATE_LIMIT_WAIT_SECS),
    }
}

fn remaining_secs(until: Option<Instant>, now: Instant) -> u64 {
    match until {
        Some(t) if t > now => {
            let d = t.duration_since(now);
            let secs = d.as_secs();
            if d.subsec_nanos() > 0 {
                secs.saturating_add(1)
            } else {
                secs.max(1)
            }
        }
        _ => 0,
    }
}

/// Twitch Helix API クライアント（レート制限・サーキットブレーカー状態を `Arc` 共有）。
#[derive(Clone)]
pub struct TwitchHelixClient {
    client: reqwest::Client,
    base_url: String,
    timeout: Duration,
    circuit_threshold: u32,
    circuit_cooldown: Duration,
    state: Arc<Mutex<RateLimitState>>,
}

impl fmt::Debug for TwitchHelixClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwitchHelixClient")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl TwitchHelixClient {
    /// 共有 HTTP クライアント（リダイレクト非追跡の `HttpClients::no_redirect` 推奨）から構築する。
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            base_url: TWITCH_HELIX_BASE_URL.to_string(),
            timeout: DEFAULT_HTTP_TIMEOUT,
            circuit_threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
            circuit_cooldown: DEFAULT_CIRCUIT_BREAKER_COOLDOWN,
            state: Arc::new(Mutex::new(RateLimitState::default())),
        }
    }

    /// リダイレクト非追跡の既定 `reqwest::Client` を生成して構築する。
    pub fn new_default() -> Result<Self, reqwest::Error> {
        ensure_rustls_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self::new(client))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_base_url(
        client: reqwest::Client,
        base_url: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        let base = base_url.into();
        let trimmed = base.trim_end_matches('/').to_string();
        Self {
            client,
            base_url: trimmed,
            timeout,
            circuit_threshold: 3,
            circuit_cooldown: Duration::from_secs(60),
            state: Arc::new(Mutex::new(RateLimitState::default())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url_and_config(
        client: reqwest::Client,
        base_url: impl Into<String>,
        timeout: Duration,
        circuit_threshold: u32,
        circuit_cooldown: Duration,
    ) -> Self {
        let base = base_url.into();
        let trimmed = base.trim_end_matches('/').to_string();
        Self {
            client,
            base_url: trimmed,
            timeout,
            circuit_threshold: circuit_threshold.max(1),
            circuit_cooldown,
            state: Arc::new(Mutex::new(RateLimitState::default())),
        }
    }

    /// 現在のレート制限・サーキットブレーカー状態スナップショットを返す。
    pub fn rate_limit_snapshot(&self) -> HelixRateLimitSnapshot {
        let now = Instant::now();
        let st = crate::util::lock(&self.state);
        HelixRateLimitSnapshot {
            remaining: st.remaining,
            reset_at_epoch_sec: st.reset_at_epoch_sec,
            rate_limited_for_secs: remaining_secs(st.rate_limited_until, now),
            circuit_open_for_secs: remaining_secs(st.circuit_open_until, now),
            consecutive_failures: st.consecutive_failures,
        }
    }

    fn check_gate(&self) -> Result<(), HelixError> {
        let now = Instant::now();
        let mut st = crate::util::lock(&self.state);
        if let Some(until) = st.rate_limited_until {
            if until > now {
                return Err(HelixError::RateLimited {
                    retry_after_secs: remaining_secs(Some(until), now),
                });
            }
            st.rate_limited_until = None;
        }
        if let Some(until) = st.circuit_open_until {
            if until > now {
                return Err(HelixError::CircuitOpen {
                    retry_after_secs: remaining_secs(Some(until), now),
                });
            }
            st.circuit_open_until = None;
        }
        Ok(())
    }

    fn record_transport_failure(&self) {
        let now = Instant::now();
        let mut st = crate::util::lock(&self.state);
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        if st.consecutive_failures >= self.circuit_threshold {
            st.circuit_open_until = Some(now + self.circuit_cooldown);
        }
    }

    fn record_response_success(&self) {
        let mut st = crate::util::lock(&self.state);
        st.consecutive_failures = 0;
        st.circuit_open_until = None;
    }

    fn record_response_headers(&self, status: StatusCode, headers: &HeaderMap) -> Option<u64> {
        let now = Instant::now();
        let remaining = parse_header_u32(headers, HEADER_RATELIMIT_REMAINING);
        let reset = parse_header_i64(headers, HEADER_RATELIMIT_RESET);
        let mut st = crate::util::lock(&self.state);

        if let Some(r) = remaining {
            st.remaining = Some(r);
        }
        if let Some(rs) = reset {
            st.reset_at_epoch_sec = Some(rs);
        }

        if status == StatusCode::TOO_MANY_REQUESTS {
            let wait_secs = cooldown_secs_from_reset(reset, DEFAULT_RATE_LIMIT_COOLDOWN_SECS);
            st.rate_limited_until = Some(now + Duration::from_secs(wait_secs));
            st.consecutive_failures = 0;
            return Some(wait_secs);
        }

        if remaining == Some(0) {
            let wait_secs = cooldown_secs_from_reset(reset, DEFAULT_ZERO_REMAINING_COOLDOWN_SECS);
            st.rate_limited_until = Some(now + Duration::from_secs(wait_secs));
        } else if remaining.is_some_and(|r| r > 0) {
            st.rate_limited_until = None;
        }

        if status.is_server_error() {
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
            if st.consecutive_failures >= self.circuit_threshold {
                st.circuit_open_until = Some(now + self.circuit_cooldown);
            }
        }
        None
    }

    async fn get_json_bytes(
        &self,
        auth: &HelixAuth,
        endpoint_path: &'static str,
        query: &[(&str, &str)],
    ) -> Result<Vec<u8>, HelixError> {
        self.check_gate()?;
        let headers = auth.build_headers()?;
        let url = format!("{}{endpoint_path}", self.base_url);
        let resp = self
            .client
            .get(&url)
            .timeout(self.timeout)
            .headers(headers)
            .query(query)
            .send()
            .await
            .map_err(|e| {
                self.record_transport_failure();
                HelixError::Http(e.without_url())
            })?;

        let status = resp.status();
        let rate_limited_wait = self.record_response_headers(status, resp.headers());
        if let Some(retry_after_secs) = rate_limited_wait {
            tracing::warn!(
                endpoint = endpoint_path,
                retry_after_secs,
                "Twitch Helix API レート制限に到達"
            );
            return Err(HelixError::RateLimited { retry_after_secs });
        }
        if status == StatusCode::UNAUTHORIZED {
            self.record_response_success();
            return Err(HelixError::Unauthorized);
        }
        if !status.is_success() {
            if !status.is_server_error() {
                self.record_response_success();
            }
            tracing::warn!(
                endpoint = endpoint_path,
                status = status.as_u16(),
                "Twitch Helix API 要求に失敗"
            );
            return Err(HelixError::ApiError {
                status: status.as_u16(),
            });
        }

        let bytes = read_bounded_bytes(resp, MAX_HELIX_BODY_BYTES)
            .await
            .map_err(|err| match err {
                BoundedReadError::Http(e) => {
                    self.record_transport_failure();
                    HelixError::Http(e.without_url())
                }
                BoundedReadError::TooLarge { .. } => HelixError::ResponseTooLarge,
            })?;
        self.record_response_success();
        Ok(bytes)
    }

    /// `GET /users`（数値 `broadcaster_id` 指定、100 件超は自動チャンク分割）。
    pub async fn get_users_by_ids(
        &self,
        auth: &HelixAuth,
        ids: &[&str],
    ) -> Result<Vec<HelixUser>, HelixError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = dedup_preserve_order(ids, validate_numeric_id)?;
        let mut users = Vec::new();
        for chunk in normalized.chunks(MAX_HELIX_BATCH) {
            let query: Vec<(&str, &str)> = chunk.iter().map(|id| ("id", id.as_str())).collect();
            let bytes = self.get_json_bytes(auth, "/users", &query).await?;
            let page: RawHelixPage<RawUser> =
                serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
            for raw in page.data {
                users.push(map_raw_user(raw)?);
            }
        }
        Ok(users)
    }

    /// `GET /users`（`login` 名指定、100 件超は自動チャンク分割）。
    pub async fn get_users_by_logins(
        &self,
        auth: &HelixAuth,
        logins: &[&str],
    ) -> Result<Vec<HelixUser>, HelixError> {
        if logins.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = dedup_preserve_order(logins, normalize_login_input)?;
        let mut users = Vec::new();
        for chunk in normalized.chunks(MAX_HELIX_BATCH) {
            let query: Vec<(&str, &str)> = chunk
                .iter()
                .map(|login| ("login", login.as_str()))
                .collect();
            let bytes = self.get_json_bytes(auth, "/users", &query).await?;
            let page: RawHelixPage<RawUser> =
                serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
            for raw in page.data {
                users.push(map_raw_user(raw)?);
            }
        }
        Ok(users)
    }

    /// `GET /streams`（数値 `user_id` 指定、`type=live`・`first=100`、100 件超は自動チャンク分割）。
    pub async fn get_streams_by_user_ids(
        &self,
        auth: &HelixAuth,
        user_ids: &[&str],
    ) -> Result<Vec<HelixStream>, HelixError> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = dedup_preserve_order(user_ids, validate_numeric_id)?;
        let mut streams = Vec::new();
        for chunk in normalized.chunks(MAX_HELIX_BATCH) {
            let mut query: Vec<(&str, &str)> = Vec::with_capacity(chunk.len() + 2);
            query.push(("type", "live"));
            query.push(("first", "100"));
            for id in chunk {
                query.push(("user_id", id.as_str()));
            }
            let bytes = self.get_json_bytes(auth, "/streams", &query).await?;
            let page: RawHelixPage<RawStream> =
                serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
            for raw in page.data {
                streams.push(map_raw_stream(raw)?);
            }
        }
        Ok(streams)
    }

    /// `GET /streams`（`user_login` 指定、`type=live`・`first=100`、100 件超は自動チャンク分割）。
    pub async fn get_streams_by_user_logins(
        &self,
        auth: &HelixAuth,
        logins: &[&str],
    ) -> Result<Vec<HelixStream>, HelixError> {
        if logins.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = dedup_preserve_order(logins, normalize_login_input)?;
        let mut streams = Vec::new();
        for chunk in normalized.chunks(MAX_HELIX_BATCH) {
            let mut query: Vec<(&str, &str)> = Vec::with_capacity(chunk.len() + 2);
            query.push(("type", "live"));
            query.push(("first", "100"));
            for login in chunk {
                query.push(("user_login", login.as_str()));
            }
            let bytes = self.get_json_bytes(auth, "/streams", &query).await?;
            let page: RawHelixPage<RawStream> =
                serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
            for raw in page.data {
                streams.push(map_raw_stream(raw)?);
            }
        }
        Ok(streams)
    }

    /// `GET /videos`（単一ページ取得、`first` は `1..=100` へ丸め）。
    pub async fn get_videos(
        &self,
        auth: &HelixAuth,
        user_id: &str,
        video_type: HelixVideoType,
        first: usize,
        after: Option<&str>,
    ) -> Result<HelixPage<HelixVideo>, HelixError> {
        let uid = validate_numeric_id(user_id)?;
        let first_str = first.clamp(1, MAX_HELIX_BATCH).to_string();
        let after_norm = match after {
            Some(c) => Some(validate_cursor(c).ok_or(HelixError::InvalidInput)?),
            None => None,
        };
        let mut query: Vec<(&str, &str)> = vec![
            ("user_id", uid.as_str()),
            ("type", video_type.as_query_str()),
            ("first", first_str.as_str()),
        ];
        if let Some(cursor) = after_norm.as_deref() {
            query.push(("after", cursor));
        }

        let bytes = self.get_json_bytes(auth, "/videos", &query).await?;
        let page: RawHelixPage<RawVideo> =
            serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
        let mut videos = Vec::with_capacity(page.data.len());
        for raw in page.data {
            videos.push(map_raw_video(raw)?);
        }
        let cursor = page
            .pagination
            .and_then(|p| p.cursor)
            .and_then(|c| validate_cursor(&c));
        Ok(HelixPage {
            data: videos,
            cursor,
        })
    }

    /// `GET /videos?type=archive` の簡易ヘルパ。
    pub async fn get_archive_videos(
        &self,
        auth: &HelixAuth,
        user_id: &str,
        first: usize,
    ) -> Result<Vec<HelixVideo>, HelixError> {
        let page = self
            .get_videos(auth, user_id, HelixVideoType::Archive, first, None)
            .await?;
        Ok(page.data)
    }

    /// `GET /channels/followed` をカーソルページネーションで全件取得する。
    ///
    /// 重複カーソル、空カーソル、および `max_pages`（絶対上限 [`MAX_FOLLOW_PAGES_HARD_CAP`]）
    /// 到達時は無限ループを避けて取得済み結果を `truncated = true` で返す。
    pub async fn get_followed_channels(
        &self,
        auth: &HelixAuth,
        user_id: &str,
        max_pages: usize,
    ) -> Result<HelixFollowedChannels, HelixError> {
        let uid = validate_numeric_id(user_id)?;
        let page_limit = max_pages.clamp(1, MAX_FOLLOW_PAGES_HARD_CAP);
        let mut channels = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut truncated = false;

        for page_idx in 0..page_limit {
            let mut query: Vec<(&str, &str)> = vec![("user_id", uid.as_str()), ("first", "100")];
            if let Some(c) = cursor.as_deref() {
                query.push(("after", c));
            }
            let bytes = self
                .get_json_bytes(auth, "/channels/followed", &query)
                .await?;
            let page: RawHelixPage<RawFollowedChannel> =
                serde_json::from_slice(&bytes).map_err(|_| HelixError::InvalidResponse)?;
            for raw in page.data {
                let item = map_raw_followed_channel(raw)?;
                if seen_ids.insert(item.broadcaster_id.clone()) {
                    channels.push(item);
                }
            }

            let Some(raw_cursor) = page
                .pagination
                .and_then(|p| p.cursor)
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
            else {
                break;
            };
            let Some(next) = validate_cursor(&raw_cursor) else {
                truncated = true;
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                truncated = true;
                break;
            }
            if page_idx + 1 >= page_limit {
                truncated = true;
                break;
            }
            cursor = Some(next);
        }

        Ok(HelixFollowedChannels {
            channels,
            truncated,
        })
    }
}

fn map_raw_user(raw: RawUser) -> Result<HelixUser, HelixError> {
    let id = validate_response_user_id(&raw.id)?;
    let login = validate_response_login(&raw.login)?;
    let display_name = {
        let trimmed = raw.display_name.trim();
        if trimmed.is_empty() {
            login.clone()
        } else {
            trimmed.to_string()
        }
    };
    let profile_image_url = {
        let trimmed = raw.profile_image_url.trim();
        is_allowed_thumbnail_url(trimmed).then(|| trimmed.to_string())
    };
    Ok(HelixUser {
        id,
        login,
        display_name,
        profile_image_url,
    })
}

fn map_raw_stream(raw: RawStream) -> Result<HelixStream, HelixError> {
    let user_id = validate_response_user_id(&raw.user_id)?;
    let user_login = validate_response_login(&raw.user_login)?;
    let user_name = {
        let trimmed = raw.user_name.trim();
        if trimmed.is_empty() {
            user_login.clone()
        } else {
            trimmed.to_string()
        }
    };
    let (started_at, started_at_ms) = normalize_utc_timestamp(&raw.started_at);
    let thumbnail_url = resolve_thumbnail_template(
        &raw.thumbnail_url,
        DEFAULT_THUMB_WIDTH,
        DEFAULT_THUMB_HEIGHT,
    );
    Ok(HelixStream {
        id: raw.id.trim().to_string(),
        user_id,
        user_login,
        user_name,
        game_name: raw.game_name.trim().to_string(),
        stream_type: raw.stream_type.trim().to_string(),
        title: raw.title.trim().to_string(),
        viewer_count: raw.viewer_count,
        started_at,
        started_at_ms,
        thumbnail_url,
    })
}

fn map_raw_video(raw: RawVideo) -> Result<HelixVideo, HelixError> {
    let id = validate_vod_id(&raw.id)?;
    let user_id = validate_response_user_id(&raw.user_id)?;
    let user_login = validate_response_login(&raw.user_login)?;
    let user_name = {
        let trimmed = raw.user_name.trim();
        if trimmed.is_empty() {
            user_login.clone()
        } else {
            trimmed.to_string()
        }
    };
    let (created_at, _) = normalize_utc_timestamp(&raw.created_at);
    let (published_at, published_at_ms) = normalize_utc_timestamp(&raw.published_at);
    let thumbnail_url = resolve_thumbnail_template(
        &raw.thumbnail_url,
        DEFAULT_THUMB_WIDTH,
        DEFAULT_THUMB_HEIGHT,
    );
    Ok(HelixVideo {
        id,
        stream_id: raw
            .stream_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        user_id,
        user_login,
        user_name,
        title: raw.title.trim().to_string(),
        description: raw.description.trim().to_string(),
        created_at,
        published_at,
        published_at_ms,
        thumbnail_url,
        video_type: raw.video_type.trim().to_string(),
        duration: raw.duration.trim().to_string(),
        view_count: raw.view_count,
    })
}

fn map_raw_followed_channel(raw: RawFollowedChannel) -> Result<HelixFollowedChannel, HelixError> {
    let broadcaster_id = validate_response_user_id(&raw.broadcaster_id)?;
    let broadcaster_login = validate_response_login(&raw.broadcaster_login)?;
    let broadcaster_name = {
        let trimmed = raw.broadcaster_name.trim();
        if trimmed.is_empty() {
            broadcaster_login.clone()
        } else {
            trimmed.to_string()
        }
    };
    let (followed_at, _) = normalize_utc_timestamp(&raw.followed_at);
    Ok(HelixFollowedChannel {
        broadcaster_id,
        broadcaster_login,
        broadcaster_name,
        followed_at,
    })
}

#[cfg(test)]
#[path = "helix_tests.rs"]
mod tests;
