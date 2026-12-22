//! UI 非依存のネイティブ自動更新エンジン（Phase 4-8c / Issue #318）。
//!
//! 対象 OS は Windows 10 / 11（`windows-x86_64` NSIS インストーラ）。
//! 3 層一方向依存ルールに従いドメイン層に配置し、下位共有層（`util::http::HttpClients`）のみを参照する。
//!
//! # セキュリティ不変条件（フェイルクローズ）
//! - 公開鍵リング（[`EMBEDDED_PUBKEYS`]）はコンパイル時にバイナリへ埋め込み、
//!   外部設定ファイルや DB による上書き経路を一切持たない。
//! - 公開鍵リングが空、または 1 件でも破損している場合は更新確認・検証をすべて失敗させる。
//! - HTTP 取得は [`HttpClients::no_redirect`] を用いた手動リダイレクトループで行い、
//!   初期 URL および全リダイレクト先について HTTPS・認証情報なし・明示ポートなし・許可ホスト限定・
//!   最大リダイレクト回数上限・応答サイズ上限・タイムアウトをホップごとに強制する。
//! - インストーラは安全なランダム名の一時ファイルへ書き出しつつ
//!   [`minisign_verify::PublicKey::verify_stream`] で検証し、署名・サイズ・通信・I/O のいずれか
//!   1 つでも失敗した場合は一時ファイルを即座に削除してエラーを返す。

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use minisign_verify::{PublicKey, Signature};
use reqwest::header::LOCATION;
use reqwest::StatusCode;
use semver::Version;
use serde::Deserialize;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::util::http::HttpClients;

/// 既定の更新マニフェスト（`latest.json`）エンドポイント。
pub const DEFAULT_UPDATE_ENDPOINT: &str =
    "https://github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json";

/// コンパイル時に埋め込むアプリ現行バージョン（`scripts/bump_version.py` で同期）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Windows x86_64 NSIS インストーラ向け `latest.json` プラットフォームキー。
pub const PLATFORM_WINDOWS_X86_64: &str = "windows-x86_64";

/// コンパイル時埋め込み minisign 公開鍵リング（Base64 エンコードされた minisign.pub 文字列）。
///
/// 配布署名鍵（`TAURI_SIGNING_PRIVATE_KEY` 互換）に対応する公開鍵を保持する。
/// 将来の 2 段階鍵ローテーション（旧鍵・新鍵の同時 `active` 配布）に備えて複数鍵配列形式とする。
pub const EMBEDDED_PUBKEYS: &[&str] = &[
    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDgyRUM4Nzc3RkEzOUY5QTEKUldTaCtUbjZkNGZzZ3RiaUdHaU84OUFWL2NWKzBGWS9jczZxb01YSzh2Rnhpd29oTCtJWktoUlEK",
];

/// GitHub リポジトリのリリースパス接頭辞（`github.com` 許可ホスト用の制約）。
const ALLOWED_GITHUB_RELEASES_PREFIX: &str = "/Tkg-tamagohan/yt-browser/releases/";

/// GitHub Releases 公式アセット CDN ホスト一覧。
const ALLOWED_ASSET_CDN_HOSTS: &[&str] = &[
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// 手動リダイレクトの最大追跡回数。
pub const MAX_REDIRECTS: usize = 10;

/// `latest.json` 応答サイズ上限（1 MiB）。
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// インストーラ応答サイズ上限（256 MiB）。
pub const MAX_INSTALLER_BYTES: u64 = 256 * 1024 * 1024;

/// `latest.json` 取得のタイムアウト。
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);

/// インストーラ取得のタイムアウト。
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(300);

/// 更新確認・ダウンロードに用いる User-Agent。
const UPDATER_USER_AGENT: &str = concat!("yt-browser/", env!("CARGO_PKG_VERSION"));

/// 一時ファイル名生成用のプロセス内単調カウンタ。
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 検出された更新候補。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// 正規化済み SemVer 文字列（例: `"0.15.0"`）。
    pub version: String,
    /// 検証済みインストーラ配布 URL。
    pub url: String,
    /// Base64 エンコードされた minisign 署名文字列。
    pub signature: String,
    /// リリースノート（任意）。
    pub notes: String,
}

/// 自動更新エンジンのエラー型。
#[derive(Debug, Error)]
pub enum UpdaterError {
    #[error("埋め込み公開鍵リングが空のため更新検証を継続できません")]
    EmptyPublicKeyRing,
    #[error("埋め込み公開鍵の解析に失敗しました: {0}")]
    InvalidPublicKey(String),
    #[error("バージョンの解析に失敗しました ({0}): {1}")]
    InvalidVersion(String, String),
    #[error("許可されていない更新 URL です: {0}")]
    DisallowedUrl(String),
    #[error("リダイレクト回数が上限（{0} 回）を超えました")]
    TooManyRedirects(usize),
    #[error("リダイレクト応答に有効な Location ヘッダがありません")]
    MissingRedirectLocation,
    #[error("HTTP 通信に失敗しました: {0}")]
    Http(String),
    #[error("更新サーバーがエラー応答を返しました (HTTP {0})")]
    HttpStatus(u16),
    #[error("応答サイズが上限（{limit} バイト）を超過しました")]
    ResponseTooLarge { limit: u64 },
    #[error("更新マニフェスト（latest.json）の解析に失敗しました: {0}")]
    InvalidManifest(String),
    #[error("更新マニフェストに対象プラットフォーム（{0}）の定義がありません")]
    MissingPlatform(&'static str),
    #[error("署名の形式が不正です: {0}")]
    InvalidSignatureFormat(String),
    #[error("署名検証に失敗しました: {0}")]
    SignatureVerificationFailed(String),
    #[error("一時ファイルの操作に失敗しました: {0}")]
    Io(String),
}

#[derive(Debug, Deserialize)]
struct UpdateManifest {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    platforms: HashMap<String, PlatformAsset>,
}

#[derive(Debug, Deserialize)]
struct PlatformAsset {
    url: String,
    signature: String,
}

/// URL 検証ポリシー。本番では [`UrlPolicy::Production`] のみを使用し、
/// テスト時のみ明示構成で loopback `http` モックを許容する。
#[derive(Clone, Copy, Debug)]
enum UrlPolicy {
    Production,
    #[cfg(test)]
    LoopbackTestOnly {
        allowed_port: u16,
    },
}

/// 失敗・早期 return 時に一時ファイルを確実に削除する RAII ガード。
///
/// Windows ではファイルハンドルが開いたままだと `remove_file` が失敗するため、
/// `tokio::fs::File` は必ず本ガードより後に宣言（先に drop）するか、明示的に `drop(file)` すること。
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// RFC 4648 標準 Base64 を外部クレートなしで厳格にデコードする。
fn decode_base64_standard(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Base64 文字列が空です".to_string());
    }
    let bytes = trimmed.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err("Base64 文字列長が 4 の倍数ではありません".to_string());
    }

    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(chunks.len() * 3);
    let total_chunks = chunks.len();

    for (idx, &[c0, c1, c2, c3]) in chunks.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;

        let v0 = val(c0).ok_or_else(|| "Base64 に不正文字が含まれています".to_string())?;
        let v1 = val(c1).ok_or_else(|| "Base64 に不正文字が含まれています".to_string())?;

        if c2 == b'=' {
            if !is_last || c3 != b'=' {
                return Err("Base64 パディング位置が不正です".to_string());
            }
            // 下位 4 ビットは 0 である必要がある（非正規表現の拒否）
            if (v1 & 0x0f) != 0 {
                return Err("Base64 末尾パディングの余りビットが非ゼロです".to_string());
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if c3 == b'=' {
            if !is_last {
                return Err("Base64 パディング位置が不正です".to_string());
            }
            let v2 = val(c2).ok_or_else(|| "Base64 に不正文字が含まれています".to_string())?;
            // 下位 2 ビットは 0 である必要がある
            if (v2 & 0x03) != 0 {
                return Err("Base64 末尾パディングの余りビットが非ゼロです".to_string());
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = val(c2).ok_or_else(|| "Base64 に不正文字が含まれています".to_string())?;
            let v3 = val(c3).ok_or_else(|| "Base64 に不正文字が含まれています".to_string())?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }

    Ok(out)
}

/// Base64 エンコードされた UTF-8 テキストをデコードする。
fn decode_base64_utf8(input: &str) -> Result<String, String> {
    let raw = decode_base64_standard(input)?;
    String::from_utf8(raw).map_err(|e| format!("UTF-8 変換失敗: {e}"))
}

/// 埋め込み公開鍵リングをデコード・検証する（空リング・1 件でも破損ならフェイルクローズ）。
fn decode_pubkey_ring(ring: &[&str]) -> Result<Vec<PublicKey>, UpdaterError> {
    if ring.is_empty() {
        return Err(UpdaterError::EmptyPublicKeyRing);
    }
    let mut keys = Vec::with_capacity(ring.len());
    for (idx, raw_b64) in ring.iter().enumerate() {
        let decoded = decode_base64_utf8(raw_b64)
            .map_err(|e| UpdaterError::InvalidPublicKey(format!("鍵[{idx}] Base64: {e}")))?;
        let pk = PublicKey::decode(&decoded)
            .map_err(|e| UpdaterError::InvalidPublicKey(format!("鍵[{idx}] minisign: {e}")))?;
        keys.push(pk);
    }
    Ok(keys)
}

/// Base64 エンコードされた minisign 署名をデコードする。
fn decode_signature(sig_b64: &str) -> Result<Signature, UpdaterError> {
    let decoded = decode_base64_utf8(sig_b64).map_err(UpdaterError::InvalidSignatureFormat)?;
    Signature::decode(&decoded).map_err(|e| UpdaterError::InvalidSignatureFormat(e.to_string()))
}

/// SemVer 文字列を解析する（先頭の小文字 `v` 1 文字のみ許容し、二重 `vv` や不正形式は拒否）。
pub fn parse_semver(raw: &str) -> Result<Version, UpdaterError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    Version::parse(stripped)
        .map_err(|e| UpdaterError::InvalidVersion(trimmed.to_string(), e.to_string()))
}

/// 生 URL 文字列の authority 部に明示ポート（`:数字`）が含まれるか判定する。
///
/// `url::Url` は既定ポート（`https://host:443/...`）を正規化して `port() == None` に落とすため、
/// 明示ポート指定そのものを拒否するには生文字列側でも確認する。
fn raw_url_has_explicit_port(raw: &str) -> bool {
    let Some((_, rest)) = raw.trim().split_once("://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // userinfo（user:pass@）を除外して host[:port] のみを調べる
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        // IPv6 リテラル `[::1]:443`
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    }
}

/// 生 URL パス部にパストラバーサル記号（`..`・`\`・`%2e` 等）が混入していないか検査する。
fn has_suspicious_path_traversal(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    let path_part = lower
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(&lower)
        .split_once('/')
        .map(|(_, p)| p)
        .unwrap_or("");
    let path_only = path_part.split(['?', '#']).next().unwrap_or("");
    path_only.contains('\\')
        || path_only.contains("%2e")
        || path_only.contains("%5c")
        || path_only.split('/').any(|seg| seg == "..")
}

/// URL がポリシー上の許可条件を満たすか検証する。
fn validate_url(raw: &str, policy: UrlPolicy) -> Result<Url, UpdaterError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UpdaterError::DisallowedUrl("URL が空です".to_string()));
    }
    if has_suspicious_path_traversal(trimmed) {
        return Err(UpdaterError::DisallowedUrl(format!(
            "パストラバーサル表現を含む URL は許可されません: {trimmed}"
        )));
    }
    let url = Url::parse(trimmed)
        .map_err(|e| UpdaterError::DisallowedUrl(format!("URL 解析失敗 ({trimmed}): {e}")))?;

    if !url.username().is_empty() || url.password().is_some() {
        return Err(UpdaterError::DisallowedUrl(format!(
            "認証情報を含む URL は許可されません: {trimmed}"
        )));
    }

    match policy {
        UrlPolicy::Production => {
            if url.scheme() != "https" {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "HTTPS 以外のスキームは許可されません: {trimmed}"
                )));
            }
            if url.port().is_some() || raw_url_has_explicit_port(trimmed) {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "明示ポート指定のある URL は許可されません: {trimmed}"
                )));
            }
            let Some(host) = url.host_str() else {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "ホスト名が欠落しています: {trimmed}"
                )));
            };
            let host_lower = host.to_ascii_lowercase();
            if host_lower == "github.com" {
                if !url.path().starts_with(ALLOWED_GITHUB_RELEASES_PREFIX) {
                    return Err(UpdaterError::DisallowedUrl(format!(
                        "github.com の許可パス外です: {trimmed}"
                    )));
                }
            } else if !ALLOWED_ASSET_CDN_HOSTS.contains(&host_lower.as_str()) {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "許可されていないホストです: {host_lower}"
                )));
            }
            Ok(url)
        }
        #[cfg(test)]
        UrlPolicy::LoopbackTestOnly { allowed_port } => {
            if url.scheme() != "http" {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "テストポリシーでは http のみ許可します: {trimmed}"
                )));
            }
            if url.host_str() != Some("127.0.0.1") {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "テストポリシーで許可されていないホストです: {trimmed}"
                )));
            }
            if url.port() != Some(allowed_port) {
                return Err(UpdaterError::DisallowedUrl(format!(
                    "テストポリシーで許可されていないポートです: {trimmed}"
                )));
            }
            Ok(url)
        }
    }
}

/// マニフェスト記載のインストーラ初期 URL を検証する（URL 検証 + `.exe` 終端検証）。
fn validate_installer_url(raw: &str, policy: UrlPolicy) -> Result<Url, UpdaterError> {
    let url = validate_url(raw, policy)?;
    let last_segment = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    let lower = last_segment.to_ascii_lowercase();
    if !lower.ends_with(".exe") || lower.len() <= ".exe".len() {
        return Err(UpdaterError::DisallowedUrl(format!(
            "インストーラ URL が .exe で終わっていません: {raw}"
        )));
    }
    Ok(url)
}

/// `HttpClients::no_redirect` を用いた手動リダイレクトループで最終応答を得る。
async fn fetch_with_manual_redirects(
    http: &HttpClients,
    initial_url: &str,
    policy: UrlPolicy,
    max_redirects: usize,
    timeout: Duration,
    max_bytes: u64,
) -> Result<reqwest::Response, UpdaterError> {
    let mut current_raw = initial_url.to_string();

    for hops in 0..=max_redirects {
        let current_url = validate_url(&current_raw, policy)?;
        let resp = http
            .no_redirect
            .get(current_url.as_str())
            .header(reqwest::header::USER_AGENT, UPDATER_USER_AGENT)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| UpdaterError::Http(e.to_string()))?;

        let status = resp.status();
        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if hops >= max_redirects {
                return Err(UpdaterError::TooManyRedirects(max_redirects));
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(UpdaterError::MissingRedirectLocation)?;

            // 相対リダイレクトは現在 URL 基準で解決し、絶対 URL は生文字列を保ったまま次ホップで検証する
            // （`Url::join` は `https://host:443/...` を正規化するため絶対 URL はそのまま検証へ渡す）
            if loc.contains("://") {
                current_raw = loc.to_string();
            } else {
                let next_url = current_url.join(loc).map_err(|e| {
                    UpdaterError::DisallowedUrl(format!("リダイレクト先解析失敗: {e}"))
                })?;
                current_raw = next_url.to_string();
            }
            continue;
        }

        if !status.is_success() {
            return Err(UpdaterError::HttpStatus(status.as_u16()));
        }

        if let Some(len) = resp.content_length() {
            if len > max_bytes {
                return Err(UpdaterError::ResponseTooLarge { limit: max_bytes });
            }
        }

        return Ok(resp);
    }

    Err(UpdaterError::TooManyRedirects(max_redirects))
}

/// 応答本文をサイズ上限付きでバイト列へ読み込む。
async fn read_body_bounded(
    mut resp: reqwest::Response,
    max_bytes: u64,
) -> Result<Vec<u8>, UpdaterError> {
    let mut buf = Vec::new();
    let mut total: u64 = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| UpdaterError::Http(e.to_string()))?
    {
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(UpdaterError::ResponseTooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// 安全なランダム名一時インストーラファイル名を生成する（パストラバーサル文字を構造上排除）。
fn generate_safe_temp_filename() -> String {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();

    let s1 = RandomState::new();
    let mut h1 = s1.build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u32(pid);
    let part1 = h1.finish();

    let s2 = RandomState::new();
    let mut h2 = s2.build_hasher();
    h2.write_u64(part1 ^ 0x9e37_79b9_7f4a_7c15);
    h2.write_u64(seq.wrapping_add(1));
    let part2 = h2.finish();

    format!("yt-browser-update-{part1:016x}{part2:016x}.exe")
}

/// 一時ファイル名がパストラバーサルや区切り文字を含まず `.exe` で終わることを検証する。
fn validate_temp_filename(name: &str) -> Result<(), UpdaterError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
        || !name.ends_with(".exe")
    {
        return Err(UpdaterError::Io(format!(
            "安全でない一時ファイル名です: {name}"
        )));
    }
    Ok(())
}

/// 更新を確認する（本番エンドポイント・埋め込み公開鍵リング使用）。
///
/// - `current_version` に `None` を渡すと [`CURRENT_VERSION`]（`env!("CARGO_PKG_VERSION")`）を使用する。
/// - リモート版が現行版より厳密に新しい（`remote > current`）場合のみ `Ok(Some(AvailableUpdate))` を返す。
/// - 同一版またはダウングレードの場合は `Ok(None)` を返す。
pub async fn check_update(
    http: &HttpClients,
    current_version: Option<&str>,
) -> Result<Option<AvailableUpdate>, UpdaterError> {
    check_update_with_config(
        http,
        DEFAULT_UPDATE_ENDPOINT,
        current_version.unwrap_or(CURRENT_VERSION),
        EMBEDDED_PUBKEYS,
        UrlPolicy::Production,
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        MANIFEST_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn check_update_with_config(
    http: &HttpClients,
    endpoint: &str,
    current_version: &str,
    pubkey_ring: &[&str],
    policy: UrlPolicy,
    max_redirects: usize,
    max_manifest_bytes: u64,
    timeout: Duration,
) -> Result<Option<AvailableUpdate>, UpdaterError> {
    // 公開鍵リングを先に検証し、破損・空リング時は即フェイルクローズ
    let pubkeys = decode_pubkey_ring(pubkey_ring)?;
    let current_ver = parse_semver(current_version)?;

    let resp = fetch_with_manual_redirects(
        http,
        endpoint,
        policy,
        max_redirects,
        timeout,
        max_manifest_bytes,
    )
    .await?;
    let body = read_body_bounded(resp, max_manifest_bytes).await?;

    let manifest: UpdateManifest =
        serde_json::from_slice(&body).map_err(|e| UpdaterError::InvalidManifest(e.to_string()))?;

    let remote_ver = parse_semver(&manifest.version)?;
    if remote_ver <= current_ver {
        return Ok(None);
    }

    let asset = manifest
        .platforms
        .get(PLATFORM_WINDOWS_X86_64)
        .ok_or(UpdaterError::MissingPlatform(PLATFORM_WINDOWS_X86_64))?;

    let validated_url = validate_installer_url(&asset.url, policy)?;
    let signature = decode_signature(&asset.signature)?;

    // 署名がいずれかの埋め込み公開鍵（key_id・prehashed モード）と整合することを事前検証
    if !pubkeys
        .iter()
        .any(|pk| pk.verify_stream(&signature).is_ok())
    {
        return Err(UpdaterError::SignatureVerificationFailed(
            "マニフェストの署名が埋め込み公開鍵リングと一致しません".to_string(),
        ));
    }

    let remote_version = remote_ver.to_string();
    verify_installer_filename_and_comment(&validated_url, &signature, &remote_version)?;

    Ok(Some(AvailableUpdate {
        version: remote_version,
        url: validated_url.to_string(),
        signature: asset.signature.trim().to_string(),
        notes: manifest.notes,
    }))
}

/// 検証済み更新候補のインストーラをダウンロードし、minisign ストリーミング署名検証を確定する。
///
/// 署名検証・サイズ上限・ネットワーク・I/O のいずれか 1 つでも失敗した場合は、
/// 一時ファイルを即座に削除してエラーを返す（完全フェイルクローズ）。
pub async fn download_and_verify_installer(
    http: &HttpClients,
    update: &AvailableUpdate,
) -> Result<PathBuf, UpdaterError> {
    download_and_verify_installer_with_config(
        http,
        update,
        EMBEDDED_PUBKEYS,
        UrlPolicy::Production,
        &std::env::temp_dir(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        INSTALLER_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_and_verify_installer_with_config(
    http: &HttpClients,
    update: &AvailableUpdate,
    pubkey_ring: &[&str],
    policy: UrlPolicy,
    temp_dir: &Path,
    max_redirects: usize,
    max_installer_bytes: u64,
    timeout: Duration,
) -> Result<PathBuf, UpdaterError> {
    let pubkeys = decode_pubkey_ring(pubkey_ring)?;
    let signature = decode_signature(&update.signature)?;

    let mut verifiers = Vec::new();
    for pk in &pubkeys {
        if let Ok(verifier) = pk.verify_stream(&signature) {
            verifiers.push(verifier);
        }
    }
    if verifiers.is_empty() {
        return Err(UpdaterError::SignatureVerificationFailed(
            "署名の鍵 ID または署名形式が埋め込み公開鍵リングと一致しません".to_string(),
        ));
    }

    let validated_url = validate_installer_url(&update.url, policy)?;
    verify_installer_filename_and_comment(&validated_url, &signature, &update.version)?;

    let mut resp = fetch_with_manual_redirects(
        http,
        validated_url.as_str(),
        policy,
        max_redirects,
        timeout,
        max_installer_bytes,
    )
    .await?;

    // 既存ファイル上書き・シンボリックリンク悪用を防ぐため create_new(true) で原子的に一時ファイルを作成
    let mut created: Option<(PathBuf, tokio::fs::File)> = None;
    for _ in 0..8 {
        let name = generate_safe_temp_filename();
        validate_temp_filename(&name)?;
        let candidate = temp_dir.join(&name);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(UpdaterError::Io(format!(
                    "一時ファイルを作成できません ({}): {e}",
                    candidate.display()
                )));
            }
        }
    }

    let (temp_path, file) = created.ok_or_else(|| {
        UpdaterError::Io("一意な一時ファイル名を生成できませんでした".to_string())
    })?;

    // Drop 順を「file 解放 → TempFileGuard 削除」に固定し、Windows でのファイルロック残留を防ぐ
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = file;

    let mut total: u64 = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| UpdaterError::Http(e.to_string()))?
    {
        total = total.saturating_add(chunk.len() as u64);
        if total > max_installer_bytes {
            return Err(UpdaterError::ResponseTooLarge {
                limit: max_installer_bytes,
            });
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| UpdaterError::Io(format!("一時ファイル書込失敗: {e}")))?;
        for verifier in &mut verifiers {
            verifier.update(&chunk);
        }
    }

    file.flush()
        .await
        .map_err(|e| UpdaterError::Io(format!("一時ファイル flush 失敗: {e}")))?;
    drop(file);

    let verified = verifiers.into_iter().any(|mut v| v.finalize().is_ok());
    if !verified {
        return Err(UpdaterError::SignatureVerificationFailed(
            "ダウンロードしたインストーラの minisign 署名検証に失敗しました".to_string(),
        ));
    }

    verify_installer_filename_and_comment(&validated_url, &signature, &update.version)?;

    guard.disarm();
    Ok(temp_path)
}

/// インストーラ URL 末尾のファイル名と `trusted_comment` の `file:<name>` が
/// 期待するインストーラ名（`yt-browser_<version>_x64-setup.exe`）に一致することを検証する。
fn verify_installer_filename_and_comment(
    validated_url: &Url,
    signature: &Signature,
    version: &str,
) -> Result<(), UpdaterError> {
    let expected_filename = expected_installer_filename(version)?;
    let url_filename = validated_url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    if url_filename != expected_filename {
        return Err(UpdaterError::DisallowedUrl(format!(
            "インストーラ URL のファイル名（{url_filename}）が期待値（{expected_filename}）と一致しません"
        )));
    }
    let signed_filename = extract_trusted_comment_filename(signature.trusted_comment())?;
    if signed_filename != expected_filename || signed_filename != url_filename {
        return Err(UpdaterError::SignatureVerificationFailed(format!(
            "署名の trusted comment のファイル名（{signed_filename}）が期待値（{expected_filename}）と一致しません"
        )));
    }
    Ok(())
}

/// 期待するインストーラのファイル名（`yt-browser_<version>_x64-setup.exe`）を組み立てる。
fn expected_installer_filename(version: &str) -> Result<String, UpdaterError> {
    let ver = parse_semver(version)?;
    Ok(format!("yt-browser_{ver}_x64-setup.exe"))
}

/// minisign 既定 `trusted comment` から単一の `file:<name>` トークンを抽出する。
fn extract_trusted_comment_filename(trusted_comment: &str) -> Result<&str, UpdaterError> {
    let mut matched: Option<&str> = None;
    for token in trusted_comment.split('\t') {
        if let Some(name) = token.strip_prefix("file:") {
            if name.is_empty() || matched.is_some() {
                return Err(UpdaterError::SignatureVerificationFailed(
                    "署名の trusted comment の file トークンが不正です".to_string(),
                ));
            }
            matched = Some(name);
        }
    }
    matched.ok_or_else(|| {
        UpdaterError::SignatureVerificationFailed(
            "署名の trusted comment に file トークンがありません".to_string(),
        )
    })
}

#[cfg(test)]
#[path = "updater_tests.rs"]
mod tests;
