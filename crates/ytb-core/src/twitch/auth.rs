//! Twitch 任意 OAuth 2.0（Device Code Grant、Client Secret 不要）クライアント（Issue #674）。
//!
//! 純粋リーフ規約（`C-07: rust-cycles`）に従い、依存先は `crate::util` のみとする。
//! DB 読み書き・DPAPI 暗号化・イベント送出のオーケストレーションは `workflow::twitch` が担う。
//!
//! ## セキュリティ設計
//! - 本番エンドポイントは `https://id.twitch.tv/oauth2/{device,token,validate,revoke}` に定数固定する
//!   （`#[cfg(test)]` ビルドのみモック URL 差し替えを許可する）。
//! - スコープは最小読み取り権限 `user:read:follows` に固定する（チャット投稿等は要求しない）。
//! - 公開 Client ID はビルド時環境変数 `YTB_TWITCH_CLIENT_ID` を既定値とし、
//!   ユーザー設定 `twitch.client_id` で任意上書きできる。ソースへ秘密値や仮値は埋め込まない。
//! - 認証ヘッダ（`Authorization` / `Client-Id`）はすべて `HeaderValue::set_sensitive(true)` とし、
//!   `reqwest::Error` は必ず `without_url()` を経由させ、トークン・コードを含む全型に
//!   伏せ字化したカスタム `Debug` を実装する。

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

use crate::util::http::{ensure_rustls_provider, read_bounded_bytes, BoundedReadError};

/// ユーザー任意の公開 Client ID 上書き設定キー（`LOCAL_PROTECTED_SETTINGS`）。
pub const SETTING_TWITCH_CLIENT_ID: &str = "twitch.client_id";
/// アクセストークン設定キー（`ENCRYPTED_LOCAL_SETTINGS`・Windows DPAPI）。
pub const SETTING_TWITCH_ACCESS_TOKEN: &str = "twitch.access_token";
/// リフレッシュトークン設定キー（`ENCRYPTED_LOCAL_SETTINGS`・Windows DPAPI）。
pub const SETTING_TWITCH_REFRESH_TOKEN: &str = "twitch.refresh_token";
/// トークン有効期限（UTC epoch 秒文字列）設定キー（`LOCAL_PROTECTED_SETTINGS`）。
pub const SETTING_TWITCH_TOKEN_EXPIRES_AT: &str = "twitch.token_expires_at";
/// `refresh_token` 成功後の `validate_token` が一時障害で未完了であることを示す番兵値。
/// 旧版からは「期限切れ」に見えるためダウングレード時は安全に再リフレッシュされる。
pub const UNVALIDATED_TOKEN_EXPIRES_AT: i64 = -1;
/// 接続済み Twitch ユーザー ID 設定キー（`LOCAL_PROTECTED_SETTINGS`）。
pub const SETTING_TWITCH_USER_ID: &str = "twitch.user_id";
/// 接続済み Twitch ログイン名設定キー（`LOCAL_PROTECTED_SETTINGS`）。
pub const SETTING_TWITCH_USER_LOGIN: &str = "twitch.user_login";

/// ビルド時注入の既定公開 Client ID（未設定ビルドでは `None`）。
pub const DEFAULT_TWITCH_CLIENT_ID: Option<&str> = option_env!("YTB_TWITCH_CLIENT_ID");

/// 最小読み取りスコープ固定（フォロー一覧・配信状態確認向け）。
pub const TWITCH_OAUTH_SCOPE: &str = "user:read:follows";

/// RFC 8628 Device Code Grant の `grant_type`。
pub const TWITCH_DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// 本番固定エンドポイント群。
pub const TWITCH_OAUTH_DEVICE_URL: &str = "https://id.twitch.tv/oauth2/device";
pub const TWITCH_OAUTH_TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
pub const TWITCH_OAUTH_VALIDATE_URL: &str = "https://id.twitch.tv/oauth2/validate";
pub const TWITCH_OAUTH_REVOKE_URL: &str = "https://id.twitch.tv/oauth2/revoke";
pub const TWITCH_ACTIVATE_URL: &str = "https://www.twitch.tv/activate";

/// 期限切れ前リフレッシュ猶予（秒）。
pub const TOKEN_REFRESH_SKEW_SECS: i64 = 300;

/// Client ID・トークン・コード等の防御的上限長（バイト）。
pub const MAX_AUTH_VALUE_LEN: usize = 2048;

/// OAuth 応答ボディ上限（CWE-400 対策）。
const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;
/// 単一 HTTP リクエストのタイムアウト。
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// `slow_down` 応答時に加算する待機間隔（RFC 8628 準拠）。
const DEFAULT_SLOW_DOWN_INCREMENT: Duration = Duration::from_secs(5);
/// サーバーが `interval` を返さない・0 以下の場合の既定値（秒）。
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
/// 最小ポーリング間隔（秒）。
const MIN_POLL_INTERVAL_SECS: u64 = 1;
/// 最大ポーリング間隔（秒）。
const MAX_POLL_INTERVAL_SECS: u64 = 60;
/// デバイスコード待機時間の防御的上限（秒）。
const MAX_DEVICE_EXPIRES_IN_SECS: u64 = 3600;
/// `OAuthError::code` に保持するエラーコード最大長。
const MAX_OAUTH_ERROR_CODE_LEN: usize = 64;

/// Helix・OAuth 共通で使う `Client-Id` ヘッダ名。
pub const HEADER_CLIENT_ID: &str = "client-id";

/// ビルド時注入の既定公開 Client ID（空白のみなら `None`）を返す。
pub fn default_client_id() -> Option<&'static str> {
    DEFAULT_TWITCH_CLIENT_ID
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// ユーザー設定の上書き値とビルド時既定値から実効 Client ID を解決する。
pub fn resolve_client_id(override_id: Option<&str>) -> Option<String> {
    override_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| default_client_id().map(str::to_owned))
}

/// 現在の UTC epoch 秒を返す。
pub fn now_utc_epoch_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// 有効期限が現在時刻から猶予時間（[`TOKEN_REFRESH_SKEW_SECS`]）以内または超過済みか判定する。
pub fn is_token_expiring(expires_at_epoch_sec: i64, now_epoch_sec: i64) -> bool {
    expires_at_epoch_sec <= now_epoch_sec.saturating_add(TOKEN_REFRESH_SKEW_SECS)
}

/// 認証ヘッダ値やフォーム値を検証する（非空・長さ上限・制御文字/改行排除）。
fn validate_secret_field(raw: &str, reject_whitespace: bool) -> Result<&str, TwitchAuthError> {
    let value = raw.trim();
    if value.is_empty()
        || value.len() > MAX_AUTH_VALUE_LEN
        || value.chars().any(char::is_control)
        || (reject_whitespace && value.chars().any(char::is_whitespace))
    {
        return Err(TwitchAuthError::InvalidCredential);
    }
    Ok(value)
}

/// 機微属性（`set_sensitive(true)`）を付与した `HeaderValue` を生成する。
pub fn build_sensitive_header_value(raw: &str) -> Result<HeaderValue, TwitchAuthError> {
    let value = validate_secret_field(raw, false)?;
    let mut hv = HeaderValue::from_str(value).map_err(|_| TwitchAuthError::InvalidCredential)?;
    hv.set_sensitive(true);
    Ok(hv)
}

/// `Authorization: Bearer <token>`（`set_sensitive(true)`）ヘッダ値を生成する。
pub fn bearer_auth_header(access_token: &str) -> Result<HeaderValue, TwitchAuthError> {
    let token = validate_secret_field(access_token, true)?;
    let mut hv = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| TwitchAuthError::InvalidCredential)?;
    hv.set_sensitive(true);
    Ok(hv)
}

/// `Client-Id: <client_id>`（`set_sensitive(true)`）ヘッダ値を生成する。
pub fn client_id_header(client_id: &str) -> Result<HeaderValue, TwitchAuthError> {
    let cid = validate_secret_field(client_id, true)?;
    let mut hv = HeaderValue::from_str(cid).map_err(|_| TwitchAuthError::InvalidCredential)?;
    hv.set_sensitive(true);
    Ok(hv)
}

/// `Authorization` と `Client-Id` の双方に `set_sensitive(true)` を付けたヘッダ集合を構築する。
pub fn build_auth_headers(
    client_id: &str,
    access_token: &str,
) -> Result<HeaderMap, TwitchAuthError> {
    let mut headers = HeaderMap::with_capacity(2);
    headers.insert(AUTHORIZATION, bearer_auth_header(access_token)?);
    headers.insert(
        HeaderName::from_static(HEADER_CLIENT_ID),
        client_id_header(client_id)?,
    );
    Ok(headers)
}

/// Twitch OAuth 処理の構造化エラー（トークン・コード・URL・生ボディを保持しない）。
#[derive(Debug, Error)]
pub enum TwitchAuthError {
    #[error("Twitch Client ID が設定されていません")]
    MissingClientId,
    #[error("Twitch 認証値が不正です")]
    InvalidCredential,
    #[error("Twitch 認証サーバーとの通信に失敗しました: {0}")]
    Http(reqwest::Error),
    #[error("Twitch 認証サーバーからの応答サイズが上限を超えています")]
    ResponseTooLarge,
    #[error("Twitch 認証サーバーからの応答形式が不正です")]
    InvalidResponse,
    #[error("Twitch 認証トークンが無効または失効しています (HTTP 401)")]
    Unauthorized,
    #[error("認証コードの有効期限が切れました")]
    ExpiredToken,
    #[error("認証がユーザーによってキャンセルされました")]
    Cancelled,
    #[error("認証がタイムアウトしました")]
    TimedOut,
    #[error("認証サーバーがリクエストを拒否しました (status={status}, error={code:?})")]
    OAuthError { status: u16, code: Option<String> },
}

impl TwitchAuthError {
    /// 一時的な通信障害・タイムアウト・408/429/5xx 応答など、再試行で回復し得るエラーか判定する。
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Http(_)
                | Self::TimedOut
                | Self::OAuthError {
                    status: 408 | 429 | 500..=599,
                    ..
                }
        )
    }

    /// リフレッシュ不能（再認証が必要）な確定拒否エラーかどうかを判定する。
    pub fn is_invalid_grant(&self) -> bool {
        match self {
            Self::Unauthorized => true,
            Self::OAuthError { status, code } => {
                if !matches!(*status, 400 | 401) {
                    return false;
                }
                matches!(
                    code.as_deref(),
                    Some(
                        "invalid_grant"
                            | "invalid_client"
                            | "invalid client"
                            | "invalid refresh token"
                            | "invalid access token"
                            | "missing refresh token"
                    )
                )
            }
            _ => false,
        }
    }
}

/// `/oauth2/device` の応答。`Debug` 出力ではコードを伏せ字化する。
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub expires_in: u64,
    #[serde(default = "default_poll_interval_secs")]
    pub interval: u64,
    pub user_code: String,
    pub verification_uri: String,
}

fn default_poll_interval_secs() -> u64 {
    DEFAULT_POLL_INTERVAL_SECS
}

impl fmt::Debug for DeviceCodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCodeResponse")
            .field("device_code", &"***")
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .field("user_code", &"***")
            .field("verification_uri", &self.verification_uri)
            .finish()
    }
}

/// `/oauth2/token` の応答。`Debug` 出力ではトークン値を伏せ字化する。
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_scopes")]
    pub scope: Vec<String>,
    #[serde(default)]
    pub token_type: String,
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .field("token_type", &self.token_type)
            .finish()
    }
}

/// `/oauth2/validate` の応答。`Debug` 出力では `client_id` を伏せ字化する。
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct TokenValidation {
    pub client_id: String,
    pub login: String,
    #[serde(default, deserialize_with = "deserialize_scopes")]
    pub scopes: Vec<String>,
    pub user_id: String,
    #[serde(default)]
    pub expires_in: Option<u64>,
}

impl fmt::Debug for TokenValidation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenValidation")
            .field("client_id", &"***")
            .field("login", &self.login)
            .field("scopes", &self.scopes)
            .field("user_id", &self.user_id)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

fn deserialize_scopes<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ScopeField {
        List(Vec<String>),
        Text(String),
        Null,
    }
    match Option::<ScopeField>::deserialize(deserializer)? {
        Some(ScopeField::List(list)) => Ok(list),
        Some(ScopeField::Text(s)) => Ok(s.split_whitespace().map(str::to_owned).collect()),
        Some(ScopeField::Null) | None => Ok(Vec::new()),
    }
}

/// OAuth エラー応答（RFC 8628 `error` と Twitch 固有 `message` の双方を許容）。
#[derive(Deserialize, Default)]
struct OAuthErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// 応答エラーコードを安全な ASCII 識別子のみに制限して返す（トークン片の混入防止）。
fn sanitize_oauth_error_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_OAUTH_ERROR_CODE_LEN {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' '))
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_oauth_error_code(bytes: &[u8]) -> Option<String> {
    let body: OAuthErrorBody = serde_json::from_slice(bytes).ok()?;
    body.error
        .as_deref()
        .and_then(sanitize_oauth_error_code)
        .or_else(|| body.message.as_deref().and_then(sanitize_oauth_error_code))
}

fn validate_verification_uri(raw: &str, allow_test_hosts: bool) -> Result<String, TwitchAuthError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| TwitchAuthError::InvalidResponse)?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or(TwitchAuthError::InvalidResponse)?;
    let scheme = parsed.scheme();
    let is_twitch_https = scheme == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && (host == "twitch.tv" || host.ends_with(".twitch.tv"));
    let is_test_http = allow_test_hosts
        && matches!(scheme, "http" | "https")
        && matches!(host.as_str(), "127.0.0.1" | "localhost");
    if is_twitch_https || is_test_http {
        Ok(trimmed.to_string())
    } else {
        Err(TwitchAuthError::InvalidResponse)
    }
}

fn encode_form_body(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

#[derive(Clone)]
pub(crate) struct TwitchEndpoints {
    pub(crate) device_url: String,
    pub(crate) token_url: String,
    pub(crate) validate_url: String,
    pub(crate) revoke_url: String,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) allow_test_verification_uri: bool,
}

impl Default for TwitchEndpoints {
    fn default() -> Self {
        Self {
            device_url: TWITCH_OAUTH_DEVICE_URL.to_string(),
            token_url: TWITCH_OAUTH_TOKEN_URL.to_string(),
            validate_url: TWITCH_OAUTH_VALIDATE_URL.to_string(),
            revoke_url: TWITCH_OAUTH_REVOKE_URL.to_string(),
            #[cfg(any(test, feature = "test-support"))]
            allow_test_verification_uri: false,
        }
    }
}

enum PollStepOutcome {
    Ready(TokenResponse),
    Pending,
    SlowDown,
}

/// Twitch OAuth 2.0 Device Code Grant クライアント。
#[derive(Clone)]
pub struct TwitchAuthClient {
    client: reqwest::Client,
    timeout: Duration,
    slow_down_increment: Duration,
    min_poll_interval: Duration,
    endpoints: TwitchEndpoints,
}

impl fmt::Debug for TwitchAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwitchAuthClient")
            .field("timeout", &self.timeout)
            .field("device_url", &self.endpoints.device_url)
            .finish()
    }
}

impl TwitchAuthClient {
    /// 共有 HTTP クライアント（リダイレクト非追跡の `HttpClients::no_redirect` 推奨）から構築する。
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            timeout: DEFAULT_HTTP_TIMEOUT,
            slow_down_increment: DEFAULT_SLOW_DOWN_INCREMENT,
            min_poll_interval: Duration::from_secs(MIN_POLL_INTERVAL_SECS),
            endpoints: TwitchEndpoints::default(),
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
    pub fn with_test_endpoints(
        client: reqwest::Client,
        base_url: &str,
        timeout: Duration,
        min_poll_interval: Duration,
    ) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            client,
            timeout,
            slow_down_increment: Duration::from_millis(10),
            min_poll_interval,
            endpoints: TwitchEndpoints {
                device_url: format!("{base}/oauth2/device"),
                token_url: format!("{base}/oauth2/token"),
                validate_url: format!("{base}/oauth2/validate"),
                revoke_url: format!("{base}/oauth2/revoke"),
                allow_test_verification_uri: true,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn with_endpoints(
        client: reqwest::Client,
        endpoints: TwitchEndpoints,
        timeout: Duration,
        slow_down_increment: Duration,
        min_poll_interval: Duration,
    ) -> Self {
        Self {
            client,
            timeout,
            slow_down_increment,
            min_poll_interval,
            endpoints,
        }
    }

    async fn read_body(&self, resp: reqwest::Response) -> Result<Vec<u8>, TwitchAuthError> {
        read_bounded_bytes(resp, MAX_OAUTH_BODY_BYTES)
            .await
            .map_err(|err| match err {
                BoundedReadError::Http(e) => TwitchAuthError::Http(e.without_url()),
                BoundedReadError::TooLarge { .. } => TwitchAuthError::ResponseTooLarge,
            })
    }

    async fn post_form(
        &self,
        url: &str,
        pairs: &[(&str, &str)],
    ) -> Result<(StatusCode, Vec<u8>), TwitchAuthError> {
        let body = encode_form_body(pairs);
        let resp = self
            .client
            .post(url)
            .timeout(self.timeout)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| TwitchAuthError::Http(e.without_url()))?;
        let status = resp.status();
        let bytes = self.read_body(resp).await?;
        Ok((status, bytes))
    }

    fn allow_test_uri(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.endpoints.allow_test_verification_uri
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            false
        }
    }

    /// 1. Device Code とユーザーコードを取得する（`POST /oauth2/device`）。
    pub async fn request_device_code(
        &self,
        client_id: &str,
    ) -> Result<DeviceCodeResponse, TwitchAuthError> {
        let cid = validate_secret_field(client_id, true)?;
        let (status, bytes) = self
            .post_form(
                &self.endpoints.device_url,
                &[("client_id", cid), ("scopes", TWITCH_OAUTH_SCOPE)],
            )
            .await?;

        if !status.is_success() {
            let code = extract_oauth_error_code(&bytes);
            tracing::warn!(status = status.as_u16(), error_code = ?code, "Twitch device code 要求に失敗");
            return Err(TwitchAuthError::OAuthError {
                status: status.as_u16(),
                code,
            });
        }

        let mut parsed: DeviceCodeResponse =
            serde_json::from_slice(&bytes).map_err(|_| TwitchAuthError::InvalidResponse)?;
        validate_secret_field(&parsed.device_code, true)
            .map_err(|_| TwitchAuthError::InvalidResponse)?;
        validate_secret_field(&parsed.user_code, false)
            .map_err(|_| TwitchAuthError::InvalidResponse)?;
        parsed.verification_uri =
            validate_verification_uri(&parsed.verification_uri, self.allow_test_uri())?;
        if parsed.expires_in == 0 {
            return Err(TwitchAuthError::InvalidResponse);
        }
        if parsed.interval == 0 {
            parsed.interval = DEFAULT_POLL_INTERVAL_SECS;
        }
        Ok(parsed)
    }

    async fn exchange_device_code_once(
        &self,
        client_id: &str,
        device_code: &str,
    ) -> Result<PollStepOutcome, TwitchAuthError> {
        let (status, bytes) = self
            .post_form(
                &self.endpoints.token_url,
                &[
                    ("client_id", client_id),
                    ("device_code", device_code),
                    ("grant_type", TWITCH_DEVICE_GRANT_TYPE),
                ],
            )
            .await?;

        if status.is_success() {
            let token: TokenResponse =
                serde_json::from_slice(&bytes).map_err(|_| TwitchAuthError::InvalidResponse)?;
            validate_secret_field(&token.access_token, true)
                .map_err(|_| TwitchAuthError::InvalidResponse)?;
            return Ok(PollStepOutcome::Ready(token));
        }

        let code = extract_oauth_error_code(&bytes);
        match code.as_deref() {
            Some("authorization_pending") => Ok(PollStepOutcome::Pending),
            Some("slow_down") => Ok(PollStepOutcome::SlowDown),
            Some("expired_token" | "invalid device code") => Err(TwitchAuthError::ExpiredToken),
            _ if status == StatusCode::UNAUTHORIZED => Err(TwitchAuthError::Unauthorized),
            _ => {
                tracing::warn!(status = status.as_u16(), error_code = ?code, "Twitch device token ポーリングが拒否されました");
                Err(TwitchAuthError::OAuthError {
                    status: status.as_u16(),
                    code,
                })
            }
        }
    }

    /// 2. ユーザーの承認完了までトークンエンドポイントをポーリングする。
    ///
    /// - `authorization_pending`: 同一間隔で継続
    /// - `slow_down`: 間隔へ 5 秒（上限 60 秒）を加算して継続
    /// - `expired_token` / `invalid device code`: [`TwitchAuthError::ExpiredToken`]
    /// - `cancel` 送信または Sender ドロップ: [`TwitchAuthError::Cancelled`]
    /// - `expires_in` 到達: [`TwitchAuthError::TimedOut`]
    pub async fn poll_device_token(
        &self,
        client_id: &str,
        device_code: &str,
        initial_interval_secs: u64,
        expires_in_secs: u64,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<TokenResponse, TwitchAuthError> {
        let initial_interval = Duration::from_secs(initial_interval_secs.clamp(
            if initial_interval_secs == 0 {
                DEFAULT_POLL_INTERVAL_SECS
            } else {
                MIN_POLL_INTERVAL_SECS
            },
            MAX_POLL_INTERVAL_SECS,
        ));
        let max_wait = Duration::from_secs(expires_in_secs.clamp(1, MAX_DEVICE_EXPIRES_IN_SECS));
        self.poll_device_token_with_timing(
            client_id,
            device_code,
            initial_interval.max(self.min_poll_interval),
            max_wait,
            cancel,
        )
        .await
    }

    pub(crate) async fn poll_device_token_with_timing(
        &self,
        client_id: &str,
        device_code: &str,
        initial_interval: Duration,
        max_wait: Duration,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<TokenResponse, TwitchAuthError> {
        let cid = validate_secret_field(client_id, true)?;
        let code = validate_secret_field(device_code, true)?;
        let max_interval = Duration::from_secs(MAX_POLL_INTERVAL_SECS);
        let mut interval = initial_interval.clamp(self.min_poll_interval, max_interval);
        let deadline = Instant::now() + max_wait;

        loop {
            if *cancel.borrow() {
                return Err(TwitchAuthError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(TwitchAuthError::TimedOut);
            }
            let wake_at = (now + interval).min(deadline);
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        return Err(TwitchAuthError::Cancelled);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(wake_at) => {
                    if wake_at >= deadline {
                        return Err(TwitchAuthError::TimedOut);
                    }
                }
            }

            let step = tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        return Err(TwitchAuthError::Cancelled);
                    }
                    continue;
                }
                res = self.exchange_device_code_once(cid, code) => res?,
            };
            match step {
                PollStepOutcome::Ready(token) => return Ok(token),
                PollStepOutcome::Pending => {}
                PollStepOutcome::SlowDown => {
                    interval = interval
                        .saturating_add(self.slow_down_increment)
                        .min(max_interval);
                }
            }
        }
    }

    /// 3. アクセストークンを検証し、`user_id`・`login`・残期限を取得する（`GET /oauth2/validate`）。
    pub async fn validate_token(
        &self,
        access_token: &str,
    ) -> Result<TokenValidation, TwitchAuthError> {
        let auth_header = bearer_auth_header(access_token)?;
        let resp = self
            .client
            .get(&self.endpoints.validate_url)
            .timeout(self.timeout)
            .header(AUTHORIZATION, auth_header)
            .send()
            .await
            .map_err(|e| TwitchAuthError::Http(e.without_url()))?;
        let status = resp.status();
        let bytes = self.read_body(resp).await?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(TwitchAuthError::Unauthorized);
        }
        if !status.is_success() {
            let code = extract_oauth_error_code(&bytes);
            tracing::warn!(status = status.as_u16(), error_code = ?code, "Twitch token validate に失敗");
            return Err(TwitchAuthError::OAuthError {
                status: status.as_u16(),
                code,
            });
        }

        let parsed: TokenValidation =
            serde_json::from_slice(&bytes).map_err(|_| TwitchAuthError::InvalidResponse)?;
        validate_secret_field(&parsed.client_id, true)
            .map_err(|_| TwitchAuthError::InvalidResponse)?;
        if parsed.user_id.trim().is_empty() || parsed.login.trim().is_empty() {
            return Err(TwitchAuthError::InvalidResponse);
        }
        Ok(parsed)
    }

    /// 4. リフレッシュトークンで新しいトークン組を取得する（公開クライアント、`client_secret` 不要）。
    pub async fn refresh_token(
        &self,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<TokenResponse, TwitchAuthError> {
        let cid = validate_secret_field(client_id, true)?;
        let rt = validate_secret_field(refresh_token, true)?;
        let (status, bytes) = self
            .post_form(
                &self.endpoints.token_url,
                &[
                    ("client_id", cid),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", rt),
                ],
            )
            .await?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(TwitchAuthError::Unauthorized);
        }
        if !status.is_success() {
            let code = extract_oauth_error_code(&bytes);
            tracing::warn!(status = status.as_u16(), error_code = ?code, "Twitch token refresh に失敗");
            return Err(TwitchAuthError::OAuthError {
                status: status.as_u16(),
                code,
            });
        }

        let parsed: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| TwitchAuthError::InvalidResponse)?;
        validate_secret_field(&parsed.access_token, true)
            .map_err(|_| TwitchAuthError::InvalidResponse)?;
        Ok(parsed)
    }

    /// 5. サインアウト時にトークンを失効させる（`POST /oauth2/revoke`）。
    pub async fn revoke_token(&self, client_id: &str, token: &str) -> Result<(), TwitchAuthError> {
        let cid = validate_secret_field(client_id, true)?;
        let tok = validate_secret_field(token, true)?;
        let (status, bytes) = self
            .post_form(
                &self.endpoints.revoke_url,
                &[("client_id", cid), ("token", tok)],
            )
            .await?;

        if status.is_success() {
            return Ok(());
        }
        let code = extract_oauth_error_code(&bytes);
        tracing::warn!(status = status.as_u16(), error_code = ?code, "Twitch token revoke に失敗");
        Err(TwitchAuthError::OAuthError {
            status: status.as_u16(),
            code,
        })
    }
}

#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
