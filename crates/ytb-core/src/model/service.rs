//! マルチサービス識別子基盤（サービス種別・能力フラグ・メディア ID・チャンネルキー・URL 解析・サムネイル許可ホスト）。

use std::fmt;

use serde::{Deserialize, Serialize};

use super::parse::{
    is_channel_id, is_video_id, normalize_video_id, parse_time_value, parse_youtube_start_seconds,
};

/// Twitch の予約済みトップレベルパス（`ytb-player/src/session/media_load.rs` と同期）。
const TWITCH_RESERVED_PATHS: &[&str] = &[
    "directory",
    "downloads",
    "settings",
    "search",
    "subscriptions",
    "inventory",
    "wallet",
    "drops",
    "p",
    "u",
    "popout",
    "videos",
    "clip",
    "clips",
    "embed",
    "following",
    "browse",
    "dashboard",
    "moderator",
    "login",
    "signup",
    "logout",
    "activate",
    "payments",
    "friends",
    "messages",
    "turbo",
    "prime",
    "jobs",
    "store",
    "team",
    "collections",
    "subs",
    "security",
];

/// `clips.twitch.tv` の予約済みパス（`ytb-player/src/session/media_load.rs` と同期）。
const CLIPS_RESERVED_PATHS: &[&str] = &[
    "embed",
    "create",
    "directory",
    "settings",
    "search",
    "login",
    "signup",
    "logout",
];

/// 対応する動画配信サービス種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    YouTube,
    Twitch,
}

impl ServiceKind {
    /// 内部表現・永続化向けの小文字識別子。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::Twitch => "twitch",
        }
    }

    /// UI バッジ等で使用するサービス表示名。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::Twitch => "Twitch",
        }
    }

    /// サービス固有機能の対応可否フラグを返す。
    pub const fn capabilities(self) -> ServiceCapabilities {
        match self {
            Self::YouTube => ServiceCapabilities {
                supports_po_token: true,
                supports_sponsorblock: true,
                supports_shorts: true,
                supports_innertube_related: true,
                supports_video_desc_resolve: true,
                supports_live_prefetch: true,
            },
            Self::Twitch => ServiceCapabilities {
                supports_po_token: false,
                supports_sponsorblock: false,
                supports_shorts: false,
                supports_innertube_related: false,
                supports_video_desc_resolve: false,
                supports_live_prefetch: false,
            },
        }
    }
}

impl fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// サービスごとの任意機能サポート状況。
/// 非対応サービスではエラーにせず該当処理を静かにスキップする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceCapabilities {
    /// `youtube:po_token` 等の PO Token 付与が必要か。
    pub supports_po_token: bool,
    /// SponsorBlock 区間取得・自動スキップに対応するか。
    pub supports_sponsorblock: bool,
    /// Shorts 判定に対応するか。
    pub supports_shorts: bool,
    /// InnerTube 関連動画取得に対応するか。
    pub supports_innertube_related: bool,
    /// `video_desc` 遅延解決に対応するか。
    pub supports_video_desc_resolve: bool,
    /// ライブ配信マニフェストの先読みに対応するか。
    pub supports_live_prefetch: bool,
}

/// 後方互換な名前空間付きメディア識別子。
///
/// - YouTube: 従来どおり 11 文字動画 ID
/// - Twitch: `tw:live:<login>` / `tw:vod:<numeric_id>` / `tw:clip:<slug>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MediaId {
    YouTube(String),
    TwitchLive(String),
    TwitchVod(String),
    TwitchClip(String),
}

impl MediaId {
    /// 文字列表現（DB / IPC / バックアップ形式）から厳密に解析する。
    /// `tw:live:<login>` は正規化済みの小文字のみを受理する。
    pub fn parse(raw: &str) -> Option<Self> {
        if is_video_id(raw) {
            return Some(Self::YouTube(raw.to_string()));
        }
        if let Some(login) = raw.strip_prefix("tw:live:") {
            return (is_valid_twitch_login(login)
                && !login.bytes().any(|b| b.is_ascii_uppercase()))
            .then(|| Self::TwitchLive(login.to_string()));
        }
        if let Some(vod_id) = raw.strip_prefix("tw:vod:") {
            return is_valid_twitch_vod_id(vod_id).then(|| Self::TwitchVod(vod_id.to_string()));
        }
        if let Some(slug) = raw.strip_prefix("tw:clip:") {
            return is_valid_twitch_clip_slug(slug).then(|| Self::TwitchClip(slug.to_string()));
        }
        None
    }

    /// URL（Twitch または YouTube）から `MediaId` を解析する。
    pub fn parse_url(url: &str) -> Option<Self> {
        if let Some(tw) = parse_twitch_url(url) {
            return Some(tw);
        }
        normalize_video_id(url).map(Self::YouTube)
    }

    /// 所属サービスを返す。
    pub const fn service(&self) -> ServiceKind {
        match self {
            Self::YouTube(_) => ServiceKind::YouTube,
            Self::TwitchLive(_) | Self::TwitchVod(_) | Self::TwitchClip(_) => ServiceKind::Twitch,
        }
    }

    /// 所属サービスの能力フラグを返す。
    pub const fn capabilities(&self) -> ServiceCapabilities {
        self.service().capabilities()
    }

    /// ID 自体がライブ専用メディア（`tw:live:<login>`）か判定する。
    /// 配信中 VOD（`tw:vod:<id>` かつ `is_live = true`）は実行時メタで別途ライブ扱いする。
    pub const fn is_live_id(&self) -> bool {
        matches!(self, Self::TwitchLive(_))
    }

    /// ライブチャット取得に対応するか判定する（YouTube と Twitch ライブのみ対応）。
    /// Twitch VOD・クリップは非対応。
    pub const fn supports_live_chat(&self) -> bool {
        matches!(self, Self::YouTube(_) | Self::TwitchLive(_))
    }

    /// サービス内の素の識別子（動画 ID・login・VOD 数字 ID・clip slug）を返す。
    pub fn raw_part(&self) -> &str {
        match self {
            Self::YouTube(s) | Self::TwitchLive(s) | Self::TwitchVod(s) | Self::TwitchClip(s) => {
                s.as_str()
            }
        }
    }

    /// 再生・リンクコピー用の正規視聴 URL を生成する。
    pub fn watch_url(&self) -> String {
        match self {
            Self::YouTube(id) => format!("https://www.youtube.com/watch?v={id}"),
            Self::TwitchLive(login) => format!("https://www.twitch.tv/{login}"),
            Self::TwitchVod(id) => format!("https://www.twitch.tv/videos/{id}"),
            Self::TwitchClip(slug) => format!("https://clips.twitch.tv/{slug}"),
        }
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::YouTube(id) => f.write_str(id),
            Self::TwitchLive(login) => write!(f, "tw:live:{login}"),
            Self::TwitchVod(id) => write!(f, "tw:vod:{id}"),
            Self::TwitchClip(slug) => write!(f, "tw:clip:{slug}"),
        }
    }
}

/// 後方互換な名前空間付きチャンネル識別子。
///
/// - YouTube: 従来どおり `UC...` 24 文字
/// - Twitch: `tw:u:<broadcaster_id>` / 未解決時 `tw:l:<login>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChannelKey {
    YouTube(String),
    TwitchUser(String),
    TwitchLogin(String),
}

impl ChannelKey {
    /// 文字列表現（DB / IPC / バックアップ形式）から厳密に解析する。
    /// `tw:l:<login>` は正規化済みの小文字のみを受理する。
    pub fn parse(raw: &str) -> Option<Self> {
        if is_channel_id(raw) {
            return Some(Self::YouTube(raw.to_string()));
        }
        if let Some(uid) = raw.strip_prefix("tw:u:") {
            return is_valid_twitch_vod_id(uid).then(|| Self::TwitchUser(uid.to_string()));
        }
        if let Some(login) = raw.strip_prefix("tw:l:") {
            return (is_valid_twitch_login(login)
                && !login.bytes().any(|b| b.is_ascii_uppercase()))
            .then(|| Self::TwitchLogin(login.to_string()));
        }
        None
    }

    /// 所属サービスを返す。
    pub const fn service(&self) -> ServiceKind {
        match self {
            Self::YouTube(_) => ServiceKind::YouTube,
            Self::TwitchUser(_) | Self::TwitchLogin(_) => ServiceKind::Twitch,
        }
    }
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::YouTube(id) => f.write_str(id),
            Self::TwitchUser(uid) => write!(f, "tw:u:{uid}"),
            Self::TwitchLogin(login) => write!(f, "tw:l:{login}"),
        }
    }
}

/// Twitch チャンネル購読入力の解析結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchChannelRef {
    UserId(String),
    Login(String),
}

/// チャンネル購読入力（`tw:u:<id>` / `tw:l:<login>` / Twitch チャンネル URL）を解析する。
/// VOD / クリップ URL はチャンネルではないため `None` を返す。
pub fn parse_twitch_channel_ref(input: &str) -> Option<TwitchChannelRef> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if let Some(uid) = trimmed.strip_prefix("tw:u:") {
        return is_valid_twitch_vod_id(uid).then(|| TwitchChannelRef::UserId(uid.to_string()));
    }
    if let Some(login) = trimmed.strip_prefix("tw:l:") {
        let lower = login.to_ascii_lowercase();
        return is_valid_twitch_login(&lower).then_some(TwitchChannelRef::Login(lower));
    }
    if let Some(media_id) = parse_twitch_url(trimmed) {
        return match media_id {
            MediaId::TwitchLive(login) => Some(TwitchChannelRef::Login(login)),
            MediaId::YouTube(_) | MediaId::TwitchVod(_) | MediaId::TwitchClip(_) => None,
        };
    }
    // チャンネルページ派生 URL（/about・/videos）は再生対象外のため parse_twitch_url には含めず、
    // 購読入力（parse_twitch_channel_ref）でのみ受理する。
    let (host, path) = parse_http_url_host_and_path(trimmed)?;
    if !matches!(host.as_str(), "twitch.tv" | "www.twitch.tv" | "m.twitch.tv") {
        return None;
    }
    let path_no_trailing = path.strip_suffix('/').unwrap_or(path);
    let rest = path_no_trailing.strip_prefix('/')?;
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        [login, sub]
            if is_valid_twitch_login(login)
                && matches!(sub.to_ascii_lowercase().as_str(), "about" | "videos") =>
        {
            Some(TwitchChannelRef::Login(login.to_ascii_lowercase()))
        }
        _ => None,
    }
}

/// 文字列が有効なマルチサービスメディア ID か判定する。
pub fn is_valid_media_id(s: &str) -> bool {
    MediaId::parse(s).is_some()
}

/// 文字列が有効なマルチサービスチャンネルキーか判定する。
pub fn is_valid_channel_key(s: &str) -> bool {
    ChannelKey::parse(s).is_some()
}

/// 有効なメディア ID 文字列から正規視聴 URL を返す。
pub fn watch_url_for_id(video_id: &str) -> Option<String> {
    MediaId::parse(video_id).map(|id| id.watch_url())
}

/// メディア ID 文字列のサービス種別を返す（不正 ID は `None`）。
pub fn service_kind_for_media_id(video_id: &str) -> Option<ServiceKind> {
    MediaId::parse(video_id).map(|id| id.service())
}

/// メディア ID 文字列がライブチャット取得に対応するか判定する（不正 ID は `false`）。
pub fn supports_live_chat(video_id: &str) -> bool {
    MediaId::parse(video_id).is_some_and(|id| id.supports_live_chat())
}

/// HTTP(S) URL の制御文字・userinfo・不正ポートを検証し、`(正規化済みホスト, パス)` を返す。
/// `ytb-player/src/session/media_load.rs` の `parse_http_url_host_and_path` と同一規則。
fn parse_http_url_host_and_path(url: &str) -> Option<(String, &str)> {
    if url.chars().any(char::is_control) {
        return None;
    }
    let bytes = url.as_bytes();
    let rest = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &url[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &url[7..]
    } else {
        return None;
    };
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    if authority.contains(':')
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !matches!(port.parse::<u16>(), Ok(1..=u16::MAX)))
    {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }
    let path = rest[end..].split(['?', '#']).next().unwrap_or("");
    Some((host, path))
}

/// Twitch login 名の最大長（バイト、CWE-20 / CWE-400 対策）。
pub const MAX_TWITCH_LOGIN_LEN: usize = 64;
/// Twitch 数値 ID（VOD ID / broadcaster_id）の最大長（バイト、CWE-20 / CWE-400 対策）。
pub const MAX_TWITCH_NUMERIC_ID_LEN: usize = 32;
/// Twitch クリップ slug の最大長（バイト、CWE-20 / CWE-400 対策）。
pub const MAX_TWITCH_CLIP_SLUG_LEN: usize = 128;

fn is_valid_twitch_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= MAX_TWITCH_LOGIN_LEN
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !TWITCH_RESERVED_PATHS
            .iter()
            .any(|reserved| login.eq_ignore_ascii_case(reserved))
}

fn is_valid_twitch_vod_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_TWITCH_NUMERIC_ID_LEN
        && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_twitch_clip_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= MAX_TWITCH_CLIP_SLUG_LEN
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// タイトルが Twitch 視聴 URL 末尾セグメント由来の仮タイトル（`raw_part()` 一致）か判定する。
/// 外部 `mpv` は `ytdl_hook` 解決前やオフライン失敗時に URL 末尾片を `media-title` へ置く。
pub fn is_twitch_fallback_title(video_id: &str, title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    match MediaId::parse(video_id) {
        Some(MediaId::TwitchLive(login)) => t.eq_ignore_ascii_case(&login),
        Some(MediaId::TwitchVod(id)) => t == id,
        Some(MediaId::TwitchClip(slug)) => t == slug,
        _ => false,
    }
}

/// メディア ID を加味して仮 `media-title`（URL 片・Twitch URL 末尾片）を空文字へ潰す。
pub fn sanitize_media_title_for_video<'a>(video_id: &str, title: &'a str) -> &'a str {
    let t = title.trim();
    if t.starts_with("watch?")
        || t.starts_with("http://")
        || t.starts_with("https://")
        || is_twitch_fallback_title(video_id, t)
    {
        ""
    } else {
        t
    }
}

/// Twitch のライブ / VOD / クリップ URL を解析し、`MediaId` を返す。
/// 受理規則・予約パス除外・制御文字/userinfo/ポート検証は
/// `ytb-player/src/session/media_load.rs` の `twitch_url_kind` と一致させ、
/// 識別子長の上限は `MAX_TWITCH_*` 定数（`extension/shared.js` と同期）で制限する。
pub fn parse_twitch_url(url: &str) -> Option<MediaId> {
    let (host, path) = parse_http_url_host_and_path(url)?;
    let path_no_trailing = path.strip_suffix('/').unwrap_or(path);
    if !path_no_trailing.starts_with('/') {
        return None;
    }
    let segments: Vec<&str> = path_no_trailing[1..].split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }

    if matches!(host.as_str(), "twitch.tv" | "www.twitch.tv" | "m.twitch.tv") {
        return match segments.as_slice() {
            [login] if is_valid_twitch_login(login) => {
                Some(MediaId::TwitchLive(login.to_ascii_lowercase()))
            }
            ["videos", id] if is_valid_twitch_vod_id(id) => {
                Some(MediaId::TwitchVod((*id).to_string()))
            }
            [login, "clip", slug]
                if is_valid_twitch_login(login) && is_valid_twitch_clip_slug(slug) =>
            {
                Some(MediaId::TwitchClip((*slug).to_string()))
            }
            _ => None,
        };
    }
    if host == "clips.twitch.tv" {
        return match segments.as_slice() {
            [slug]
                if is_valid_twitch_clip_slug(slug)
                    && !CLIPS_RESERVED_PATHS
                        .iter()
                        .any(|reserved| slug.eq_ignore_ascii_case(reserved)) =>
            {
                Some(MediaId::TwitchClip((*slug).to_string()))
            }
            _ => None,
        };
    }
    None
}

/// Twitch VOD URL の `?t=` パラメータ（`1h2m3s` 等）を秒数へ解析する。
pub fn parse_twitch_start_seconds(url: &str) -> Option<f64> {
    if url.chars().any(char::is_control) {
        return None;
    }
    let url = url.trim();
    let media_id = parse_twitch_url(url)?;
    if !matches!(media_id, MediaId::TwitchVod(_)) {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .filter(|(k, _)| k == "t")
        .find_map(|(_, v)| parse_time_value(&v))
}

/// YouTube URL または Twitch VOD URL の開始位置指定（`t=` / `start=` パラメータ）を秒へ変換する。
pub fn parse_start_seconds(input: &str) -> Option<f64> {
    let input = input.trim();
    if input.chars().any(|c| c.is_control()) {
        return None;
    }
    if let Some(secs) = parse_twitch_start_seconds(input) {
        return Some(secs);
    }
    parse_youtube_start_seconds(input)
}

/// サムネイル URL が許可された HTTPS 画像ホスト（YouTube / Twitch 公式 CDN）か検証する。
///
/// 認証情報（空の userinfo `https://:@host` を含む）・非既定ポート・非 HTTPS・
/// 制御文字・接尾辞偽装・先頭/末尾ドットを拒否する。
pub fn is_allowed_thumbnail_url(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    // WHATWG URL パーサは空の userinfo（`https://:@host` 等）を正規化で除去するため、
    // 生の authority 部でも `@` を拒否する。
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    if authority.contains('@') || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.port().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    !host.starts_with('.')
        && (host == "ytimg.com"
            || host.ends_with(".ytimg.com")
            || host == "ggpht.com"
            || host.ends_with(".ggpht.com")
            || matches!(
                host.as_str(),
                "static-cdn.jtvnw.net" | "clips-media-assets2.twitch.tv" | "vod-secure.twitch.tv"
            ))
}
