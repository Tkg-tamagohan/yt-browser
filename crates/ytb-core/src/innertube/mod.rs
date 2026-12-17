//! InnerTube クライアント（設計書 §6.1、FR-4、FR-6）。
//! watch ページの `ytcfg`（`INNERTUBE_API_KEY` / `INNERTUBE_CONTEXT_CLIENT_VERSION` /
//! `VISITOR_DATA`）を一度だけ取得してキャッシュし、`post_json` を提供する。
//! Phase 5 では関連動画取得（`next`）が、Phase 6 のチャットポーラーがこれを共用する。

use std::fmt;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::Client;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess,
    Visitor,
};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

use crate::model::{BroadcastStatus, MetaSnapshot, SearchResult, VideoRef};
use crate::util::http::{read_bounded_bytes, read_bounded_text, BoundedReadError};
use crate::util::{iso8601_ms, iso_utc, lock};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// watch ページ HTML / `ytcfg` 応答の上限（16 MiB、CWE-400 対策）。
const MAX_HTML_BODY_BYTES: usize = 16 * 1024 * 1024;
/// InnerTube JSON 応答の上限（8 MiB、CWE-400 対策）。
const MAX_JSON_BODY_BYTES: usize = 8 * 1024 * 1024;

/// ytcfg の取得元。どの watch ページでも同じ値が入るため固定動画で取得する。
const YTCFG_URL: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
const API_BASE: &str = "https://www.youtube.com/youtubei/v1";

#[derive(Debug, Error)]
pub enum InnerTubeError {
    #[error("InnerTube への接続に失敗: {0}")]
    Http(#[from] reqwest::Error),
    #[error("InnerTube の応答サイズが上限 ({limit} バイト) を超えました")]
    ResponseTooLarge { limit: usize },
    #[error("InnerTube の応答解析に失敗: {0}")]
    Json(#[from] serde_json::Error),
    #[error("InnerTube がエラー応答を返した: {0}")]
    Status(reqwest::StatusCode),
    #[error("watch ページから {0} を抽出できなかった")]
    CfgMissing(&'static str),
    #[error("watch HTML 解析タスクの実行に失敗: {0}")]
    TaskJoin(String),
}

impl From<BoundedReadError> for InnerTubeError {
    fn from(err: BoundedReadError) -> Self {
        match err {
            BoundedReadError::Http(e) => InnerTubeError::Http(e),
            BoundedReadError::TooLarge { limit, .. } => InnerTubeError::ResponseTooLarge { limit },
        }
    }
}

impl InnerTubeError {
    /// HTTP 429（Too Many Requests）かどうかを返す（FR-96、仕様決定 EB）。
    pub fn is_rate_limited(&self) -> bool {
        matches!(
            self,
            InnerTubeError::Status(s) if *s == reqwest::StatusCode::TOO_MANY_REQUESTS
        )
    }
}

/// watch ページから取得するクライアント構成。
#[derive(Debug, Clone)]
struct YtCfg {
    api_key: String,
    client_version: String,
    visitor_data: String,
}

/// InnerTube クライアント。`tauri::State` として 1 個を共有する。
pub struct InnerTube {
    client: Client,
    timeout: Duration,
    cfg: Mutex<Option<YtCfg>>,
    /// `ytcfg` 取得を直列化し、未キャッシュ時の並列呼び出しでの重複 GET を防ぐ。
    cfg_fetch: tokio::sync::Mutex<()>,
    #[cfg(any(test, feature = "test-support"))]
    ytcfg_url: String,
    #[cfg(any(test, feature = "test-support"))]
    api_base: String,
}

impl InnerTube {
    /// 共有 `reqwest::Client` を注入して `InnerTube` を構築する。
    /// 個別リクエストのタイムアウトは `HTTP_TIMEOUT` を各 `RequestBuilder::timeout` で維持する。
    pub fn with_client(client: Client) -> Self {
        Self {
            client,
            timeout: HTTP_TIMEOUT,
            cfg: Mutex::new(None),
            cfg_fetch: tokio::sync::Mutex::new(()),
            #[cfg(any(test, feature = "test-support"))]
            ytcfg_url: YTCFG_URL.to_string(),
            #[cfg(any(test, feature = "test-support"))]
            api_base: API_BASE.to_string(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_urls(
        ytcfg_url: impl Into<String>,
        api_base: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        crate::util::http::ensure_rustls_provider();
        let client = Client::builder()
            .connect_timeout(timeout)
            .build()
            .expect("test client");
        Self {
            client,
            timeout,
            cfg: Mutex::new(None),
            cfg_fetch: tokio::sync::Mutex::new(()),
            ytcfg_url: ytcfg_url.into(),
            api_base: api_base.into(),
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn ytcfg_url(&self) -> &str {
        YTCFG_URL
    }

    #[cfg(any(test, feature = "test-support"))]
    fn ytcfg_url(&self) -> &str {
        &self.ytcfg_url
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn api_base(&self) -> &str {
        API_BASE
    }

    #[cfg(any(test, feature = "test-support"))]
    fn api_base(&self) -> &str {
        &self.api_base
    }

    /// watch ページ HTML の `ytcfg` からキー群を抽出する。
    /// HTML 内に `"KEY":"value"` の形で埋め込まれている。
    fn extract_cfg(html: &str) -> Result<YtCfg, InnerTubeError> {
        Ok(YtCfg {
            api_key: find_json_str(html, "INNERTUBE_API_KEY")
                .ok_or(InnerTubeError::CfgMissing("INNERTUBE_API_KEY"))?,
            client_version: find_json_str(html, "INNERTUBE_CONTEXT_CLIENT_VERSION").ok_or(
                InnerTubeError::CfgMissing("INNERTUBE_CONTEXT_CLIENT_VERSION"),
            )?,
            visitor_data: find_json_str(html, "VISITOR_DATA")
                .ok_or(InnerTubeError::CfgMissing("VISITOR_DATA"))?,
        })
    }

    /// ytcfg を取得してキャッシュする。既にキャッシュ済みならそれを返す。
    async fn cfg(&self) -> Result<YtCfg, InnerTubeError> {
        if let Some(c) = lock(&self.cfg).clone() {
            return Ok(c);
        }
        let _guard = self.cfg_fetch.lock().await;
        if let Some(c) = lock(&self.cfg).clone() {
            return Ok(c);
        }
        let resp = self
            .client
            .get(self.ytcfg_url())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(InnerTubeError::Status(status));
        }
        let content_len = resp.content_length();
        let html = read_bounded_text(resp, MAX_HTML_BODY_BYTES).await?;
        crate::util::perf::log_http_rx("innertube_cfg", status.as_u16(), content_len, html.len());
        let cfg = tokio::task::spawn_blocking(move || Self::extract_cfg(&html))
            .await
            .map_err(|e| InnerTubeError::TaskJoin(e.to_string()))??;
        *lock(&self.cfg) = Some(cfg.clone());
        Ok(cfg)
    }

    /// InnerTube エンドポイントへの型付き POST。403/401 時は ytcfg を破棄して 1 回だけ再取得する。
    async fn post_typed<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        mut body: Value,
    ) -> Result<T, InnerTubeError> {
        let mut retried = false;
        loop {
            let cfg = self.cfg().await?;
            body["context"]["client"]["clientName"] = json!("WEB");
            body["context"]["client"]["clientVersion"] = json!(cfg.client_version);
            body["context"]["client"]["visitorData"] = json!(cfg.visitor_data);
            let url = format!("{}/{endpoint}?key={}", self.api_base(), cfg.api_key);
            let res = self
                .client
                .post(&url)
                .timeout(self.timeout)
                .json(&body)
                .send()
                .await?;
            if res.status().is_success() {
                let status = res.status().as_u16();
                let content_len = res.content_length();
                let bytes = read_bounded_bytes(res, MAX_JSON_BODY_BYTES).await?;
                if crate::util::perf::enabled() {
                    crate::util::perf::log_http_rx(
                        &format!("innertube_{endpoint}"),
                        status,
                        content_len,
                        bytes.len(),
                    );
                }
                return Ok(serde_json::from_slice::<T>(&bytes)?);
            }
            let status = res.status();
            // 認証系の失敗はキャッシュが腐った可能性があるので一度だけ再取得
            if !retried
                && (status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::UNAUTHORIZED)
            {
                *lock(&self.cfg) = None;
                retried = true;
                continue;
            }
            return Err(InnerTubeError::Status(status));
        }
    }

    /// InnerTube エンドポイントへの `Value` POST（`next` や `live_chat` の柔軟探索用）。
    async fn post_json(&self, endpoint: &str, body: Value) -> Result<Value, InnerTubeError> {
        self.post_typed::<Value>(endpoint, body).await
    }

    /// `next` エンドポイントで関連動画を取得する（設計書 §6.1）。
    /// 応答は 2026 年時点では `lockupViewModel` 形式だが、旧来の
    /// `compactVideoRenderer` / `videoWithContextRenderer` も併せて走査する。
    pub async fn related(&self, video_id: &str) -> Result<Vec<SearchResult>, InnerTubeError> {
        let v = self
            .post_json("next", json!({ "videoId": video_id }))
            .await?;
        Ok(parse_related(&v))
    }

    /// `player` エンドポイントで `videoDetails.shortDescription` を取る
    /// （設計書 §6.1、FR-33、仕様決定 BB）。概要欄の無い動画では空文字列を返す。
    pub async fn description(&self, video_id: &str) -> Result<String, InnerTubeError> {
        let LossyRoot(resp) = self
            .post_typed::<LossyRoot<RawPlayerResponse>>("player", json!({ "videoId": video_id }))
            .await?;
        Ok(parse_description_typed(&resp))
    }

    /// `player` エンドポイントで `videoDetails` から表示メタを取る
    /// （FR-29、仕様決定 BD）。キュー追加時の遅延解決用。
    /// タイトルが取れなければ None を返す。
    pub async fn video_meta(&self, video_id: &str) -> Result<Option<VideoRef>, InnerTubeError> {
        let LossyRoot(resp) = self
            .post_typed::<LossyRoot<RawPlayerResponse>>("player", json!({ "videoId": video_id }))
            .await?;
        Ok(parse_video_meta_typed(&resp))
    }

    /// `player` エンドポイントで放送状態（`liveBroadcastDetails` と
    /// `videoDetails.isUpcoming`）を取る（FR-44、仕様決定 BT）。
    /// 待機登録の可否判定とポーラーの状態分類に使う。
    pub async fn broadcast_status(
        &self,
        video_id: &str,
    ) -> Result<BroadcastStatus, InnerTubeError> {
        let LossyRoot(resp) = self
            .post_typed::<LossyRoot<RawPlayerResponse>>("player", json!({ "videoId": video_id }))
            .await?;
        Ok(parse_broadcast_status_typed(&resp))
    }

    /// `player` エンドポイントで遅延解決用のメタ一式を取る
    /// （FR-53・FR-56・FR-85、仕様決定 CD・CG・DJ）。投稿日時・放送状態・
    /// 再生状態・説明文を 1 応答からまとめて切り出す
    /// （`video_meta` と同じ `player` 経路）。
    pub async fn meta_snapshot(&self, video_id: &str) -> Result<MetaSnapshot, InnerTubeError> {
        let LossyRoot(resp) = self
            .post_typed::<LossyRoot<RawPlayerResponse>>("player", json!({ "videoId": video_id }))
            .await?;
        Ok(parse_meta_snapshot_typed(&resp))
    }

    /// 指定動画の watch ページ HTML を取得する（チャットの初期継続トークン用）。
    pub async fn watch_html(&self, video_id: &str) -> Result<String, InnerTubeError> {
        let url = format!("https://www.youtube.com/watch?v={video_id}");
        self.fetch_watch_html_url(&url).await
    }

    async fn fetch_watch_html_url(&self, url: &str) -> Result<String, InnerTubeError> {
        let resp = self.client.get(url).timeout(self.timeout).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(InnerTubeError::Status(status));
        }
        let content_len = resp.content_length();
        let html = read_bounded_text(resp, MAX_HTML_BODY_BYTES).await?;
        crate::util::perf::log_http_rx("innertube_watch", status.as_u16(), content_len, html.len());
        Ok(html)
    }

    /// `live_chat/get_live_chat`（設計書 §6.2）。continuation で差分アクションと
    /// 次の継続トークンを取る。応答の正規化は `chat` モジュールが担当する。
    pub async fn get_live_chat(&self, continuation: &str) -> Result<Value, InnerTubeError> {
        self.post_json(
            "live_chat/get_live_chat",
            json!({ "continuation": continuation }),
        )
        .await
    }

    /// `live_chat/get_live_chat_replay`（FR-24、仕様決定 AQ）。
    /// 終了済み配信のリプレイはこのエンドポイントで辿る。watch ページの
    /// `reloadContinuationData` をそのまま最初の continuation として使え、
    /// 応答には `replayChatItemAction`（`videoOffsetTimeMsec` 付き）と
    /// 次の `liveChatReplayContinuationData` が入る（2026-10 実機確認）。
    /// `get_live_chat` に同じトークンを投げると 400 になる点に注意。
    pub async fn get_live_chat_replay(&self, continuation: &str) -> Result<Value, InnerTubeError> {
        self.post_json(
            "live_chat/get_live_chat_replay",
            json!({ "continuation": continuation }),
        )
        .await
    }
}

/// ボット判定やログイン要求・一時エラー応答（HTTP 200 で返る `LOGIN_REQUIRED` /
/// `ERROR` かつ放送詳細・予定フラグが無い形）かどうかを返す（FR-96、仕様決定 EB）。
/// この応答を「放送情報なし」と誤解して進行中ライブ状態を消去しないためのガード。
pub fn is_transient_or_blocked_playability(s: &MetaSnapshot) -> bool {
    !s.broadcast.has_details
        && !s.broadcast.is_upcoming
        && matches!(s.playability.as_deref(), Some("LOGIN_REQUIRED" | "ERROR"))
}

/// 継続トークンの種別（仕様決定 AQ のライブ/リプレイ自動判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationKind {
    /// 進行中ライブ（timed / invalidation / reload 系の継続）。
    Live,
    /// 終了済み配信のアーカイブリプレイ
    /// （`liveChatReplayContinuationData`）。
    Replay,
}

/// watch ページ HTML の `ytInitialData` からチャットの初期継続トークンと
/// 種別を取る（設計書 §6.2）。チャットの無い動画（非ライブ・チャット無効）は None。
pub fn extract_initial_continuation(html: &str) -> Option<(String, ContinuationKind)> {
    let data = extract_yt_initial_data(html)?;
    let lcr = find_key(&data, "liveChatRenderer")?;
    next_continuation(lcr).map(|(token, _, kind)| (token, kind))
}

/// `liveChatRenderer`（watch HTML）または `liveChatContinuation`（ポーリング応答）の
/// `continuations[]` から次の継続トークン・待機時間・種別を取る。
/// エントリは `{<type>ContinuationData: {continuation, timeoutMs?}}` の形で、
/// リプレイは `liveChatReplayContinuationData` のキーを持つ。
/// リプレイ継続が混在していればそれを優先する（アーカイブの続きを辿る経路。
/// ライブ継続と混在するのは終了直後の切替期のみのはず）。
/// 継続候補が無い場合（配信終了など）は None。
pub fn next_continuation(node: &Value) -> Option<(String, u64, ContinuationKind)> {
    let conts = node.get("continuations")?.as_array()?;
    let parse = |c: &Value| -> Option<(String, u64, ContinuationKind)> {
        c.as_object()?.iter().find_map(|(key, data)| {
            let token = data.get("continuation").and_then(|t| t.as_str())?;
            let kind = if key == "liveChatReplayContinuationData" {
                ContinuationKind::Replay
            } else {
                ContinuationKind::Live
            };
            Some((
                token.to_string(),
                data.get("timeoutMs").and_then(|t| t.as_u64()).unwrap_or(0),
                kind,
            ))
        })
    };
    conts
        .iter()
        .find_map(|c| parse(c).filter(|(_, _, k)| *k == ContinuationKind::Replay))
        .or_else(|| conts.iter().find_map(parse))
}

/// リプレイのオフセット補正に使う放送窓（FR-24、仕様決定 AQ）。
/// `ytInitialPlayerResponse` の `liveBroadcastDetails` と `videoDetails` から取る。
#[derive(Debug, Clone, Copy, Default)]
pub struct BroadcastWindow {
    /// 放送開始（epoch ms）。`liveBroadcastDetails.startTimestamp`。
    pub start_ms: Option<i64>,
    /// 放送終了（epoch ms）。`liveBroadcastDetails.endTimestamp`。
    pub end_ms: Option<i64>,
    /// 動画ファイルの長さ（秒）。`videoDetails.lengthSeconds`。
    pub length_secs: Option<i64>,
    /// 現在放送中か（`liveBroadcastDetails.isLiveNow`）。
    /// 終了済み判定に使う（None = 不明）。
    pub is_live_now: Option<bool>,
}

impl BroadcastWindow {
    /// 終了済みの放送か（ライブ継続ではなくリプレイ経路を選ぶ判定）。
    /// `endTimestamp` の存在を終了の証拠とする。予約配信のロビーは
    /// `isLiveNow: false` でも `endTimestamp` が無いためライブ経路を維持し、
    /// 放送中（`isLiveNow: true`）に end が出る矛盾形もライブ経路に留める。
    pub fn is_ended(&self) -> bool {
        self.is_live_now != Some(true) && self.end_ms.is_some()
    }
}

/// watch ページ HTML の `ytInitialPlayerResponse` から放送窓を取る。
/// プレミア公開では放送窓の長さが動画長より長く、その差が
/// カウントダウン等の前置き分（オフセット補正量の推定に使う）。
pub fn extract_broadcast_window(html: &str) -> BroadcastWindow {
    let Some(v) = extract_embedded_json(html, "ytInitialPlayerResponse") else {
        return BroadcastWindow::default();
    };
    let details = find_key(&v, "liveBroadcastDetails");
    let video = find_key(&v, "videoDetails");
    BroadcastWindow {
        start_ms: details
            .and_then(|d| d.get("startTimestamp"))
            .and_then(|t| t.as_str())
            .and_then(iso8601_ms),
        end_ms: details
            .and_then(|d| d.get("endTimestamp"))
            .and_then(|t| t.as_str())
            .and_then(iso8601_ms),
        length_secs: video
            .and_then(|d| d.get("lengthSeconds"))
            .and_then(|s| s.as_str())
            .and_then(|s| s.parse().ok()),
        is_live_now: details
            .and_then(|d| d.get("isLiveNow"))
            .and_then(|b| b.as_bool()),
    }
}

/// watch ページ HTML から放送窓とチャット初期継続トークンを
/// `tokio::task::spawn_blocking` で非同期に抽出する。
pub async fn extract_watch_chat_bootstrap(
    html: String,
) -> Result<(BroadcastWindow, Option<(String, ContinuationKind)>), InnerTubeError> {
    tokio::task::spawn_blocking(move || {
        let window = extract_broadcast_window(&html);
        let cont = extract_initial_continuation(&html);
        (window, cont)
    })
    .await
    .map_err(|e| InnerTubeError::TaskJoin(e.to_string()))
}

/// ルート JSON がオブジェクト以外でも構文が正しければ `T::default()` へ倒す寛容ラッパ。
struct LossyRoot<T>(T);

impl<'de, T> Deserialize<'de> for LossyRoot<T>
where
    T: Deserialize<'de> + Default,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = de_opt_object::<D, T>(deserializer)?;
        Ok(Self(opt.unwrap_or_default()))
    }
}

/// 文字列以外の JSON 型を `None` へ倒す寛容デシリアライザ。
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptStringVisitor;
    impl<'de> Visitor<'de> for OptStringVisitor {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional string (other JSON types ignored)")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptStringVisitor)
}

/// 真偽値以外の JSON 型を `None` へ倒す寛容デシリアライザ。
fn de_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptBoolVisitor;
    impl<'de> Visitor<'de> for OptBoolVisitor {
        type Value = Option<bool>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional bool (other JSON types ignored)")
        }
        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptBoolVisitor)
}

struct LossyObjectVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for LossyObjectVisitor<T> {
    type Value = Option<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an optional object (other JSON types ignored)")
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// JSON オブジェクト以外を `None` へ倒す寛容デシリアライザ。
fn de_opt_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_any(LossyObjectVisitor(PhantomData))
}

struct LossyObjectSeed<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for LossyObjectSeed<T> {
    type Value = Option<T>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        de_opt_object(deserializer)
    }
}

/// オブジェクト配列以外を空 `Vec` へ倒し、配列内の非オブジェクト要素もスキップする寛容デシリアライザ。
fn de_lossy_object_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct LossyVecVisitor<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for LossyVecVisitor<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence of objects (non-sequences and non-objects ignored)")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element_seed(LossyObjectSeed::<T>(PhantomData))? {
                if let Some(v) = item {
                    out.push(v);
                }
            }
            Ok(out)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(LossyVecVisitor(PhantomData))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawPlayerResponse {
    #[serde(deserialize_with = "de_opt_object")]
    playability_status: Option<RawPlayabilityStatus>,
    #[serde(deserialize_with = "de_opt_object")]
    video_details: Option<RawVideoDetails>,
    #[serde(deserialize_with = "de_opt_object")]
    microformat: Option<RawMicroformat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPlayabilityStatus {
    #[serde(deserialize_with = "de_opt_string")]
    status: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawVideoDetails {
    #[serde(deserialize_with = "de_opt_string")]
    video_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    title: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    channel_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    author: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    short_description: Option<String>,
    #[serde(deserialize_with = "de_opt_bool")]
    is_live_content: Option<bool>,
    #[serde(deserialize_with = "de_opt_bool")]
    is_upcoming: Option<bool>,
    #[serde(deserialize_with = "de_opt_object")]
    thumbnail: Option<RawPlayerThumbnailList>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPlayerThumbnailList {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    thumbnails: Vec<RawPlayerThumbnail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPlayerThumbnail {
    #[serde(deserialize_with = "de_opt_string")]
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawMicroformat {
    #[serde(deserialize_with = "de_opt_object")]
    player_microformat_renderer: Option<RawPlayerMicroformatRenderer>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawPlayerMicroformatRenderer {
    #[serde(deserialize_with = "de_opt_string")]
    publish_date: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    upload_date: Option<String>,
    #[serde(deserialize_with = "de_opt_object")]
    live_broadcast_details: Option<RawLiveBroadcastDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawLiveBroadcastDetails {
    #[serde(deserialize_with = "de_opt_bool")]
    is_live_now: Option<bool>,
    #[serde(deserialize_with = "de_opt_string")]
    start_timestamp: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    end_timestamp: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    scheduled_start_timestamp: Option<String>,
}

/// 型付き `/player` 応答から放送状態を取る。
fn parse_broadcast_status_typed(resp: &RawPlayerResponse) -> BroadcastStatus {
    let details = resp
        .microformat
        .as_ref()
        .and_then(|m| m.player_microformat_renderer.as_ref())
        .and_then(|r| r.live_broadcast_details.as_ref());
    let video = resp.video_details.as_ref();
    BroadcastStatus {
        is_live_now: details.and_then(|d| d.is_live_now),
        start_ms: details
            .and_then(|d| d.start_timestamp.as_deref())
            .and_then(iso8601_ms),
        end_ms: details
            .and_then(|d| d.end_timestamp.as_deref())
            .and_then(iso8601_ms),
        scheduled_start_ms: details
            .and_then(|d| d.scheduled_start_timestamp.as_deref())
            .and_then(iso8601_ms),
        has_details: details.is_some(),
        is_upcoming: video.and_then(|d| d.is_upcoming).unwrap_or(false),
    }
}

/// 型付き `/player` 応答から遅延解決用のメタ一式を取る。
/// 投稿日時は RSS の `<published>`（"+00:00" 付き ISO）と形式を揃えるため
/// UTC の ISO 表記へ正規化する（文字列 ORDER BY のずれ防止）。
fn parse_meta_snapshot_typed(resp: &RawPlayerResponse) -> MetaSnapshot {
    let micro = resp
        .microformat
        .as_ref()
        .and_then(|m| m.player_microformat_renderer.as_ref());
    let published_at = micro
        .and_then(|m| m.publish_date.as_deref().or(m.upload_date.as_deref()))
        .and_then(iso8601_ms)
        .map(iso_utc);
    let video = resp.video_details.as_ref();
    MetaSnapshot {
        published_at,
        broadcast: parse_broadcast_status_typed(resp),
        is_live_content: video.and_then(|d| d.is_live_content),
        playability: resp
            .playability_status
            .as_ref()
            .and_then(|p| p.status.clone()),
        description: video
            .and_then(|d| d.short_description.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
fn parse_broadcast_status(v: &Value) -> BroadcastStatus {
    let LossyRoot(resp) = LossyRoot::<RawPlayerResponse>::deserialize(v)
        .unwrap_or(LossyRoot(RawPlayerResponse::default()));
    parse_broadcast_status_typed(&resp)
}

#[cfg(test)]
fn parse_meta_snapshot(v: &Value) -> MetaSnapshot {
    let LossyRoot(resp) = LossyRoot::<RawPlayerResponse>::deserialize(v)
        .unwrap_or(LossyRoot(RawPlayerResponse::default()));
    parse_meta_snapshot_typed(&resp)
}

/// HTML 中の `marker` 代入に続く JSON オブジェクトを取り出す。
fn extract_embedded_json(html: &str, marker: &str) -> Option<Value> {
    let idx = html.find(marker)?;
    let rest = &html[idx..];
    let eq = rest.find('=')?;
    let start = rest[eq..].find('{')? + eq;
    let end = json_object_end(&rest[start..])?;
    serde_json::from_str(&rest[start..start + end]).ok()
}

/// HTML 中の `ytInitialData` 代入に続く JSON オブジェクトを取り出す。
fn extract_yt_initial_data(html: &str) -> Option<Value> {
    extract_embedded_json(html, "ytInitialData")
}

/// 先頭 `{` から対応する閉じ括弧までのバイト長を返す。
/// 文字列リテラル内の波括弧を数えないよう、文字列とエスケープをスキップする。
fn json_object_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, &c) in b.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// JSON ツリー内で指定キーを持つ最初の値を深さ優先で返す。
fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => {
            if let Some(x) = m.get(key) {
                return Some(x);
            }
            m.values().find_map(|x| find_key(x, key))
        }
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

/// `"KEY":"value"` 形式の埋め込み値を抽出する（エスケープ `"` は最小限対応）。
fn find_json_str(html: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = html.find(&pat)? + pat.len();
    let rest = &html[start..];
    // 値にエスケープが出ない前提で、単純に次の " までを取る
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 型付き `player` 応答から `videoDetails.shortDescription` を取る（FR-33、仕様決定 BB）。
/// `playabilityStatus` が UNPLAYABLE でも `videoDetails` は返るため、
/// 再生可否とは独立に概要欄を取得できる（2026-10 の実応答で確認）。
/// 欠落・非文字列は空文字列に潰し、空概要欄の表示は UI 側の責務とする。
fn parse_description_typed(resp: &RawPlayerResponse) -> String {
    resp.video_details
        .as_ref()
        .and_then(|d| d.short_description.clone())
        .unwrap_or_default()
}

/// 型付き `player` 応答の `videoDetails` からキュー表示用のメタを取る
/// （FR-29、仕様決定 BD）。`title` の欠落・空文字は解決失敗として None。
/// `playabilityStatus` は見ない（UNPLAYABLE でも `videoDetails` は返る。
/// parse_description と同じ判断）。サムネイルは応答の列挙末尾（最大解像度）を
/// 優先し、無ければ `hqdefault.jpg` を組み立てる
fn parse_video_meta_typed(resp: &RawPlayerResponse) -> Option<VideoRef> {
    let d = resp.video_details.as_ref()?;
    let title = d.title.as_deref()?.trim();
    if title.is_empty() {
        return None;
    }
    let video_id = d.video_id.as_deref()?;
    let thumbnail_url = d
        .thumbnail
        .as_ref()
        .and_then(|t| t.thumbnails.last())
        .and_then(|t| t.url.clone())
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")));
    Some(VideoRef {
        video_id: video_id.to_string(),
        title: title.to_string(),
        channel_id: d.channel_id.clone(),
        channel_title: d.author.clone(),
        thumbnail_url,
    })
}

#[cfg(test)]
fn parse_description(v: &Value) -> String {
    let LossyRoot(resp) = LossyRoot::<RawPlayerResponse>::deserialize(v)
        .unwrap_or(LossyRoot(RawPlayerResponse::default()));
    parse_description_typed(&resp)
}

#[cfg(test)]
fn parse_video_meta(v: &Value) -> Option<VideoRef> {
    let LossyRoot(resp) = LossyRoot::<RawPlayerResponse>::deserialize(v)
        .unwrap_or(LossyRoot(RawPlayerResponse::default()));
    parse_video_meta_typed(&resp)
}

/// `next` 応答から `compactVideoRenderer` / `videoWithContextRenderer` /
/// `lockupViewModel`（2026 年時点の実応答形式）を再帰的に拾って
/// `SearchResult` に変換する。レイアウト差分に強いよう固定パスではなく
/// キー名で探索する。同一 video_id は最初の出現だけを採る。
fn parse_related(v: &Value) -> Vec<SearchResult> {
    let mut out = Vec::new();
    collect_renderers(v, &mut out);
    let mut seen = std::collections::HashSet::new();
    out.retain(|r: &SearchResult| seen.insert(r.video_id.clone()));
    out
}

fn collect_renderers(v: &Value, out: &mut Vec<SearchResult>) {
    if let Value::Object(map) = v {
        for key in ["compactVideoRenderer", "videoWithContextRenderer"] {
            if let Some(r) = map.get(key) {
                if let Some(item) = renderer_to_result(r) {
                    out.push(item);
                }
            }
        }
        if let Some(r) = map.get("lockupViewModel") {
            if let Some(item) = lockup_to_result(r) {
                out.push(item);
            }
        }
        for value in map.values() {
            collect_renderers(value, out);
        }
    } else if let Value::Array(arr) = v {
        for item in arr {
            collect_renderers(item, out);
        }
    }
}

fn renderer_to_result(r: &Value) -> Option<SearchResult> {
    let video_id = r.get("videoId")?.as_str()?.to_string();
    let title = text_of(r.get("title")?);
    let channel_run = r
        .get("shortBylineText")
        .or_else(|| r.get("longBylineText"))
        .and_then(|b| b.get("runs"))
        .and_then(|runs| runs.as_array())
        .and_then(|runs| runs.first());
    let channel_title = channel_run
        .and_then(|run| run.get("text"))
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    let channel_id = channel_run
        .and_then(|run| {
            run.get("navigationEndpoint")
                .and_then(|n| n.get("browseEndpoint"))
                .and_then(|b| b.get("browseId"))
        })
        .and_then(|id| id.as_str())
        .map(|s| s.to_string());
    Some(SearchResult {
        video_id: video_id.clone(),
        title,
        channel_id,
        uploader_id: None,
        channel_title,
        duration_sec: r
            .get("lengthText")
            .and_then(|l| l.get("simpleText"))
            .and_then(|t| t.as_str())
            .and_then(parse_length_text),
        view_count: r
            .get("viewCountText")
            .and_then(|c| c.get("simpleText"))
            .and_then(|t| t.as_str())
            .and_then(parse_view_count),
        thumbnail_url: r
            .get("thumbnail")
            .and_then(|t| t.get("thumbnails"))
            .and_then(|a| a.as_array())
            .and_then(|a| a.last())
            .and_then(|t| t.get("url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string()),
    })
}

/// `lockupViewModel`（2026 年時点の `next` 応答で使われる形式）を `SearchResult` に
/// 変換する。`LOCKUP_CONTENT_TYPE_VIDEO` 以外（プレイリスト等）は拾わない。
fn lockup_to_result(r: &Value) -> Option<SearchResult> {
    if r.get("contentType")?.as_str()? != "LOCKUP_CONTENT_TYPE_VIDEO" {
        return None;
    }
    let video_id = r.get("contentId")?.as_str()?.to_string();
    let meta = r.get("metadata")?.get("lockupMetadataViewModel")?;
    let title = meta
        .get("title")
        .and_then(|t| t.get("content"))
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    // metadataRows[0] = チャンネル名、metadataRows[1] = 再生数・投稿時期
    let rows = meta
        .get("metadata")
        .and_then(|m| m.get("contentMetadataViewModel"))
        .and_then(|m| m.get("metadataRows"))
        .and_then(|r| r.as_array());
    let part_text = |row: usize, part: usize| -> Option<String> {
        rows.and_then(|r| r.get(row))
            .and_then(|r| r.get("metadataParts"))
            .and_then(|p| p.as_array())
            .and_then(|p| p.get(part))
            .and_then(|p| p.get("text"))
            .and_then(|t| t.get("content"))
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
    };
    // チャンネル ID はアバターの browseEndpoint.browseId（UC〜）に入っている。
    // アバター領域を優先し、見つからなければ lockup 全体をフォールバック走査する
    // （メニュー項目など無関係な browseId の誤拾いを避ける）。
    let channel_id = meta
        .get("image")
        .and_then(find_uc_browse_id)
        .or_else(|| find_uc_browse_id(r));
    Some(SearchResult {
        video_id,
        title,
        channel_id,
        uploader_id: None,
        channel_title: part_text(0, 0),
        duration_sec: find_thumbnail_badge_text(r).and_then(|s| parse_length_text(&s)),
        view_count: part_text(1, 0).and_then(|s| parse_compact_count(&s)),
        thumbnail_url: r
            .get("contentImage")
            .and_then(|c| c.get("thumbnailViewModel"))
            .and_then(|t| t.get("image"))
            .and_then(|i| i.get("sources"))
            .and_then(|a| a.as_array())
            .and_then(|a| a.last())
            .and_then(|t| t.get("url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string()),
    })
}

/// ツリー内の `browseEndpoint.browseId` から `UC` 始まりのチャンネル ID を探す。
fn find_uc_browse_id(v: &Value) -> Option<String> {
    if let Value::Object(map) = v {
        if let Some(id) = map
            .get("browseId")
            .and_then(|b| b.as_str())
            .filter(|b| b.starts_with("UC"))
        {
            return Some(id.to_string());
        }
        for value in map.values() {
            if let Some(id) = find_uc_browse_id(value) {
                return Some(id);
            }
        }
    } else if let Value::Array(arr) = v {
        for item in arr {
            if let Some(id) = find_uc_browse_id(item) {
                return Some(id);
            }
        }
    }
    None
}

/// サムネイル下部オーバーレイの `thumbnailBadgeViewModel.text`（動画長や LIVE）を探す。
fn find_thumbnail_badge_text(v: &Value) -> Option<String> {
    if let Value::Object(map) = v {
        if let Some(badge) = map.get("thumbnailBadgeViewModel") {
            if let Some(t) = badge.get("text").and_then(|t| t.as_str()) {
                return Some(t.to_string());
            }
        }
        for value in map.values() {
            if let Some(t) = find_thumbnail_badge_text(value) {
                return Some(t);
            }
        }
    } else if let Value::Array(arr) = v {
        for item in arr {
            if let Some(t) = find_thumbnail_badge_text(item) {
                return Some(t);
            }
        }
    }
    None
}

/// "32K" / "1.2M" / "1,234" のような短縮表記から数値を拾う（InnerTube の
/// metadataParts 表記用）。K=千・M=百万・B=十億の倍率を掛ける。
fn parse_compact_count(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    let (num_part, mult) = match trimmed.chars().last() {
        Some('K') | Some('k') => (&trimmed[..trimmed.len() - 1], 1_000i64),
        Some('M') => (&trimmed[..trimmed.len() - 1], 1_000_000i64),
        Some('B') => (&trimmed[..trimmed.len() - 1], 1_000_000_000i64),
        _ => (trimmed, 1i64),
    };
    let cleaned: String = num_part
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let n: f64 = cleaned.parse().ok()?;
    Some((n * mult as f64) as i64)
}

/// `{ "simpleText": "..." }` / `{ "runs": [{"text": "..."}] }` のどちらからも文字列を取る。
fn text_of(v: &Value) -> String {
    if let Some(t) = v.get("simpleText").and_then(|s| s.as_str()) {
        return t.to_string();
    }
    v.get("runs")
        .and_then(|r| r.as_array())
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// "12:34" / "1:02:03" のような長さ表記を秒に変換する。
fn parse_length_text(s: &str) -> Option<i64> {
    let mut total: i64 = 0;
    let mut any = false;
    for part in s.split(':') {
        let n: i64 = part.trim().parse().ok()?;
        if n < 0 {
            return None;
        }
        total = total.checked_mul(60)?.checked_add(n)?;
        any = true;
    }
    any.then_some(total)
}

/// "1,234 回視聴" / "1.2M views" のような表記から数値を拾う。
/// 桁区切り以外の非数字を落として素直にパースする暫定（接頭辞の K/M は拾わない）。
fn parse_view_count(s: &str) -> Option<i64> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests;
