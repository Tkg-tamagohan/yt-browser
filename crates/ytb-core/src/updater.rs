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
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// RFC 4648 標準 Base64 エンコーダ（テストデータ生成専用）。
    fn encode_base64_standard(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    /// `minisign-verify` 公式テストベクタ（prehashed 署名、対象バイト列 `b"test"`）。
    const TEST_PUBKEY_TEXT: &str = "untrusted comment: minisign public key: F91A0653B962E41F\n\
RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3\n";

    const TEST_SIG_TEXT: &str = "untrusted comment: signature from minisign secret key\n\
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
trusted comment: timestamp:1633700835\tfile:test\tprehashed\n\
wLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==\n";

    const TEST_PAYLOAD: &[u8] = b"test";

    fn test_pubkey_b64() -> String {
        encode_base64_standard(TEST_PUBKEY_TEXT.as_bytes())
    }

    fn test_sig_b64() -> String {
        encode_base64_standard(TEST_SIG_TEXT.as_bytes())
    }

    /// A-8 検証用 minisign 公開鍵および署名ベクタ（対象バイト列 `b"test"`）。
    const A8_TEST_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEE4MDAwMDAwMDAwMDAwMTUKUlVTb0FBQUFBQUFBRmIxLzhnZzdCdG1KK0lqSC9XQWI4aER4RnM1b01JeFB6S2daODhwZEdCM20K";
    const A8_SIG_015_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAwCWZpbGU6eXQtYnJvd3Nlcl8wLjE1LjBfeDY0LXNldHVwLmV4ZQloYXNoZWQKZkJhMXdFMHNCeGxwSlBWUlVSN3pWb0svSU9rMlJjdlgrWXhPRnoxV2FRU3ZZZVE5WTlEVlV4RnBnZ3hmUWEyWjF6NUtiTWU3d1JUeUxCbzUxQmJRQ3c9PQo=";
    const A8_SIG_014_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAxCWZpbGU6eXQtYnJvd3Nlcl8wLjE0LjBfeDY0LXNldHVwLmV4ZQloYXNoZWQKeGdUU2svSXJvY1plVmZrSU1yZnoxY1Uzdkp4c29SSVVGZWFINlJHWjF2RUkvYmVuWDFmNXFIRGlzZTVEZk1GQ0lFVlU5NXlnaTRsdDBSSDQ0SkZDRGc9PQo=";
    const A8_SIG_NO_FILE_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAyCWhhc2hlZApTRFVNcE9QMnVOVFZJQktnOVdxdjV1YnAyZWZ5NjJaQm9PSGs3ZFo3dXZnN0VHaGw5VGhqajgxanI2b0luVU9MR1A3TklUSkxya2ZkQmNWbnpxWE1CQT09Cg==";

    /// 順番に指定レスポンスを返す簡易ローカル HTTP テストサーバーを起動する。
    fn spawn_mock_http_server(responses: Vec<Vec<u8>>) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = thread::spawn(move || {
            for raw_resp in responses {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(&raw_resp);
                    let _ = stream.flush();
                }
            }
        });
        (port, handle)
    }

    fn http_200(body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn http_redirect(status: u16, location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    /// UPD-01: SemVer 厳密昇順・同一版・ダウングレード・不正 SemVer・`v` 接頭辞。
    #[test]
    fn upd_01_semver_parsing_and_strict_ascending() {
        let cur = parse_semver("0.14.0").unwrap();
        let next = parse_semver("0.14.1").unwrap();
        let next_v = parse_semver("v0.15.0").unwrap();
        let same_v = parse_semver("v0.14.0").unwrap();
        let older = parse_semver("0.13.9").unwrap();

        assert!(next > cur);
        assert!(next_v > cur);
        assert!(same_v <= cur);
        assert!(older <= cur);

        assert!(parse_semver("").is_err());
        assert!(parse_semver("vv0.15.0").is_err());
        assert!(parse_semver("0.14").is_err());
        assert!(parse_semver("not-a-semver").is_err());
    }

    /// UPD-02: 埋め込み公開鍵リングの正当性および空・破損鍵のフェイルクローズ。
    #[test]
    fn upd_02_pubkey_ring_decode_and_fail_closed() {
        let embedded = decode_pubkey_ring(EMBEDDED_PUBKEYS).expect("embedded pubkey must decode");
        assert_eq!(embedded.len(), 1);

        assert!(matches!(
            decode_pubkey_ring(&[]),
            Err(UpdaterError::EmptyPublicKeyRing)
        ));
        assert!(matches!(
            decode_pubkey_ring(&["not-valid-base64!!!"]),
            Err(UpdaterError::InvalidPublicKey(_))
        ));
        let bogus_b64 = encode_base64_standard(b"untrusted comment: bad\ninvalid-key\n");
        assert!(matches!(
            decode_pubkey_ring(&[&bogus_b64]),
            Err(UpdaterError::InvalidPublicKey(_))
        ));
        // 1 件でも破損鍵が混入していれば全体をフェイルクローズ
        assert!(matches!(
            decode_pubkey_ring(&[EMBEDDED_PUBKEYS[0], &bogus_b64]),
            Err(UpdaterError::InvalidPublicKey(_))
        ));
    }

    /// UPD-03: 本番 URL 検証（HTTPS・認証情報・ポート・許可ホスト・パス・`.exe` 終端）。
    #[test]
    fn upd_03_url_validation_rejects_disallowed_schemes_hosts_ports_and_creds() {
        // 許可される URL
        assert!(validate_url(DEFAULT_UPDATE_ENDPOINT, UrlPolicy::Production).is_ok());
        assert!(validate_installer_url(
            "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/yt-browser_0.15.0_x64-setup.exe",
            UrlPolicy::Production
        )
        .is_ok());
        assert!(validate_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123/456?sig=abc",
            UrlPolicy::Production
        )
        .is_ok());
        assert!(validate_url(
            "https://release-assets.githubusercontent.com/asset/789",
            UrlPolicy::Production
        )
        .is_ok());

        // http 拒否
        assert!(validate_url(
            "http://github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
            UrlPolicy::Production
        )
        .is_err());

        // 認証情報付き拒否
        assert!(validate_url(
            "https://user:pass@github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
            UrlPolicy::Production
        )
        .is_err());
        assert!(validate_url(
            "https://token@objects.githubusercontent.com/asset",
            UrlPolicy::Production
        )
        .is_err());

        // 明示ポート付き拒否（非標準ポートおよび明示 443 双方）
        assert!(validate_url(
            "https://github.com:8443/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
            UrlPolicy::Production
        )
        .is_err());
        assert!(validate_url(
            "https://github.com:443/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
            UrlPolicy::Production
        )
        .is_err());

        // 非許可ホスト・他リポジトリパス・トラバーサル・非 .exe 拒否
        assert!(validate_url(
            "https://evil.example.com/latest.json",
            UrlPolicy::Production
        )
        .is_err());
        assert!(validate_url(
            "https://github.com/other/repo/releases/latest/download/latest.json",
            UrlPolicy::Production
        )
        .is_err());
        assert!(validate_url(
            "https://github.com/Tkg-tamagohan/yt-browser/releases/../../other/latest.json",
            UrlPolicy::Production
        )
        .is_err());
        assert!(validate_installer_url(
            "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/yt-browser.zip",
            UrlPolicy::Production
        )
        .is_err());
    }

    /// UPD-04: 手動リダイレクト正常追跡・許可外リダイレクト先拒否・回数超過拒否。
    #[tokio::test]
    async fn upd_04_manual_redirect_validation_and_hop_limit() {
        let http = HttpClients::new().expect("HttpClients::new");

        // (a) 許可外ホストへのリダイレクトを拒否
        let (port, srv) = spawn_mock_http_server(vec![http_redirect(
            302,
            "https://evil.example.com/payload.exe",
        )]);
        let err = fetch_with_manual_redirects(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            Duration::from_secs(5),
            MAX_MANIFEST_BYTES,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
        let _ = srv.join();

        // (b) 最大リダイレクト回数超過（上限 2 で 3 回リダイレクト）を拒否
        let (port, srv) = spawn_mock_http_server(vec![
            http_redirect(302, "/hop1"),
            http_redirect(302, "/hop2"),
            http_redirect(302, "/hop3"),
        ]);
        let err = fetch_with_manual_redirects(
            &http,
            &format!("http://127.0.0.1:{port}/start"),
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            2,
            Duration::from_secs(5),
            MAX_MANIFEST_BYTES,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::TooManyRedirects(2)));
        let _ = srv.join();
    }

    /// UPD-05: `latest.json` サイズ上限超過拒否（Content-Length および chunked 双方）。
    #[tokio::test]
    async fn upd_05_manifest_size_limit_enforced() {
        let http = HttpClients::new().expect("HttpClients::new");
        let pubkey_b64 = test_pubkey_b64();

        // Content-Length 超過
        let oversized = vec![b' '; 256];
        let (port, srv) = spawn_mock_http_server(vec![http_200(&oversized)]);
        let err = check_update_with_config(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            "0.14.0",
            &[&pubkey_b64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            128,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 128 }));
        let _ = srv.join();

        // Content-Length なしの chunked 超過
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n80\r\n"
                .iter()
                .copied()
                .chain(std::iter::repeat_n(b'a', 128))
                .chain(b"\r\n10\r\n".iter().copied())
                .chain(std::iter::repeat_n(b'b', 16))
                .chain(b"\r\n0\r\n\r\n".iter().copied())
                .collect::<Vec<u8>>();
        let (port, srv) = spawn_mock_http_server(vec![chunked]);
        let err = check_update_with_config(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            "0.14.0",
            &[&pubkey_b64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            128,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 128 }));
        let _ = srv.join();
    }

    /// UPD-06: `check_update` E2E（更新あり・同一版・ダウングレード・欠如プラットフォーム）。
    #[tokio::test]
    async fn upd_06_check_update_versions_and_manifest_validation() {
        let http = HttpClients::new().expect("HttpClients::new");
        let pubkey_b64 = A8_TEST_PUB_B64;
        let sig_b64 = A8_SIG_015_B64;

        // 昇順（v0.15.0 > 0.14.0）→ 更新あり
        let (port, srv) = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().unwrap().port();
            let handle = thread::spawn(move || {
                let manifest = serde_json::json!({
                    "version": "v0.15.0",
                    "notes": "release notes",
                    "platforms": {
                        "windows-x86_64": {
                            "url": format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
                            "signature": sig_b64
                        }
                    }
                })
                .to_string();
                let resp = http_200(manifest.as_bytes());
                // 3 回分応答（昇順・同一・ダウングレード）
                for _ in 0..3 {
                    if let Ok((mut s, _)) = listener.accept() {
                        let mut b = [0u8; 2048];
                        let _ = s.read(&mut b);
                        let _ = s.write_all(&resp);
                    }
                }
            });
            (port, handle)
        };
        let ep = format!("http://127.0.0.1:{port}/latest.json");
        let policy = UrlPolicy::LoopbackTestOnly { allowed_port: port };

        let found = check_update_with_config(
            &http,
            &ep,
            "0.14.0",
            &[pubkey_b64],
            policy,
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("check_update should succeed")
        .expect("update should be available");
        assert_eq!(found.version, "0.15.0");
        assert_eq!(found.notes, "release notes");

        // 同一版（0.15.0 == 0.15.0）→ None
        let same = check_update_with_config(
            &http,
            &ep,
            "0.15.0",
            &[pubkey_b64],
            policy,
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("same version should return Ok(None)");
        assert!(same.is_none());

        // ダウングレード（0.15.0 < 0.16.0）→ None
        let downgrade = check_update_with_config(
            &http,
            &ep,
            "0.16.0",
            &[pubkey_b64],
            policy,
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("downgrade should return Ok(None)");
        assert!(downgrade.is_none());
        let _ = srv.join();

        // windows-x86_64 欠如 → MissingPlatform
        let manifest_no_win = serde_json::json!({
            "version": "0.15.0",
            "platforms": {
                "linux-x86_64": {
                    "url": "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/app.AppImage",
                    "signature": sig_b64
                }
            }
        })
        .to_string();
        let (port, srv) = spawn_mock_http_server(vec![http_200(manifest_no_win.as_bytes())]);
        let err = check_update_with_config(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            "0.14.0",
            &[pubkey_b64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            UpdaterError::MissingPlatform(PLATFORM_WINDOWS_X86_64)
        ));
        let _ = srv.join();
    }

    /// UPD-07: 実 minisign テスト鍵ペアと署名ベクタを用いた正常検証通過（リダイレクト経由＋2 鍵リング＋`trusted_comment` 照合）。
    #[tokio::test]
    async fn upd_07_download_and_verify_installer_succeeds_with_real_minisign_vector() {
        let http = HttpClients::new().expect("HttpClients::new");
        let tmp_dir = tempfile::tempdir().expect("tempdir");

        // リダイレクト先（末尾が .exe でない CDN 形式パス）を経てインストーラ本体を返す
        let (port, srv) = spawn_mock_http_server(vec![
            http_redirect(302, "/cdn/object-12345?sig=ok"),
            http_200(TEST_PAYLOAD),
        ]);
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
            signature: A8_SIG_015_B64.to_string(),
            notes: String::new(),
        };

        // 2 段階鍵ローテーションを模擬（本番埋め込み鍵 + テスト鍵の 2 鍵リングで検証通過）
        let path = download_and_verify_installer_with_config(
            &http,
            &update,
            &[EMBEDDED_PUBKEYS[0], A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("valid signature must succeed");

        assert!(path.is_file());
        assert_eq!(path.parent(), Some(tmp_dir.path()));
        let fname = path.file_name().unwrap().to_str().unwrap();
        assert!(fname.starts_with("yt-browser-update-") && fname.ends_with(".exe"));
        assert_eq!(std::fs::read(&path).unwrap(), TEST_PAYLOAD);
        let _ = srv.join();
    }

    /// UPD-08: 1 バイト改ざん失敗および失敗時一時ファイル自動削除の検証。
    #[tokio::test]
    async fn upd_08_tampered_payload_fails_and_deletes_temp_file() {
        let http = HttpClients::new().expect("HttpClients::new");
        let tmp_dir = tempfile::tempdir().expect("tempdir");

        let mut tampered = TEST_PAYLOAD.to_vec();
        tampered[0] ^= 0x01; // 1 バイト改ざん

        let (port, srv) = spawn_mock_http_server(vec![http_200(&tampered)]);
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
            signature: A8_SIG_015_B64.to_string(),
            notes: String::new(),
        };

        let err = download_and_verify_installer_with_config(
            &http,
            &update,
            &[A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::SignatureVerificationFailed(_)));

        // 一時ディレクトリにファイルが 1 つも残っていないこと（完全フェイルクローズ）
        let remaining: Vec<_> = std::fs::read_dir(tmp_dir.path()).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "署名失敗時に一時ファイルが残留してはならない: {remaining:?}"
        );
        let _ = srv.join();
    }

    /// UPD-09: インストーラサイズ上限超過拒否および失敗時一時ファイル自動削除の検証。
    #[tokio::test]
    async fn upd_09_oversized_installer_fails_and_deletes_temp_file() {
        let http = HttpClients::new().expect("HttpClients::new");
        let tmp_dir = tempfile::tempdir().expect("tempdir");

        // Content-Length なしの chunked で上限 3 バイトを超える 4 バイトを送出
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nte\r\n2\r\nst\r\n0\r\n\r\n".to_vec();
        let (port, srv) = spawn_mock_http_server(vec![chunked]);
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
            signature: A8_SIG_015_B64.to_string(),
            notes: String::new(),
        };

        let err = download_and_verify_installer_with_config(
            &http,
            &update,
            &[A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            tmp_dir.path(),
            MAX_REDIRECTS,
            3, // 上限 3 バイト
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 3 }));

        let remaining: Vec<_> = std::fs::read_dir(tmp_dir.path()).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "サイズ超過時に一時ファイルが残留してはならない: {remaining:?}"
        );
        let _ = srv.join();
    }

    /// UPD-10: 鍵 ID 不一致・非 200 応答・Base64 不正パディング拒否。
    #[tokio::test]
    async fn upd_10_key_id_mismatch_http_error_and_base64_strictness() {
        let http = HttpClients::new().expect("HttpClients::new");
        let sig_b64 = test_sig_b64();
        let tmp_dir = tempfile::tempdir().expect("tempdir");

        // 本番公開鍵リングに対してテスト鍵の署名 → ダウンロード前に即フェイルクローズ
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
            signature: sig_b64.clone(),
            notes: String::new(),
        };
        let err = download_and_verify_installer_with_config(
            &http,
            &update,
            EMBEDDED_PUBKEYS,
            UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::SignatureVerificationFailed(_)));
        assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());

        // HTTP 404 → HttpStatus(404) かつ一時ファイル未作成
        let (port, srv) = spawn_mock_http_server(vec![
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let update_404 = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
            signature: A8_SIG_015_B64.to_string(),
            notes: String::new(),
        };
        let err = download_and_verify_installer_with_config(
            &http,
            &update_404,
            &[A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::HttpStatus(404)));
        assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());
        let _ = srv.join();

        // Base64 の厳格デコード検証（非ゼロ余りビット・不正文字・不正長を拒否）
        assert_eq!(decode_base64_standard("dGVzdA==").unwrap(), b"test");
        assert!(decode_base64_standard("dGVzdB==").is_err()); // 余りビット非ゼロ
        assert!(decode_base64_standard("abc").is_err()); // 4 の倍数でない
        assert!(decode_base64_standard("====").is_err()); // 先頭パディング
    }

    /// UPD-11: `scripts/sign_minisign.ps1`（minisign 0.12）が生成したパスワードあり・なし双方の
    /// Base64 `.sig` 出力の暗号検証互換性と、`trusted_comment` ファイル名一致時の通過・不一致時の拒否を検証する。
    #[tokio::test]
    async fn upd_11_sign_minisign_ps1_vectors_passworded_and_passwordless_verify() {
        let http = HttpClients::new().expect("HttpClients::new");
        let payload = b"hello";

        // 1. パスワード保護付き minisign 鍵ペア（Base64 秘密鍵経由、file:hello.bin）で生成した .sig
        const PW_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgOTQ5RjYwOTVBNThFMDYzOQ0KUldRNUJvNmxsV0NmbEFvSHdZbUZObHRnWVNsTE5rTVVLZ2xqQ2YrK1duclBGTHNWeXlJdXdNR1ENCg==";
        const PW_SIG_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVRNUJvNmxsV0NmbE01SVlpaU9SeVFCazdXdU4vRHZPa3crQnlzSzNrUTZuTFY1L0VFMmFBWVV4WFYrWTdGak5wMVBWQTJJRXhoUjl3ajhJVW5KeitmNXRGbkE0Qjg4YUFrPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMjM0CWZpbGU6aGVsbG8uYmluCWhhc2hlZApSS3ZwR0E5dVAxZW82TWRYNHMzTUE3MDNKTGhUeXRvUHB6U1A5bGhTU29EWGMwRlQ1UTRoWWVmekdGQ1ptZUJrdXEyalZCNCtldytVMzR0V3BRU2dCZz09Cg==";

        // 2. パスワードなし minisign 鍵ペア（-W、Base64 秘密鍵経由、file:hello.bin）で生成した .sig
        const NOPW_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgNTNBNDYxQjVFNkI5MDNDNA0KUldURUE3bm10V0drVStiSjVqVjAvTjkrV2hhR25zZmJZUGtYa0laZm9mdThmYU1aV1ExUDl5UWENCg==";
        const NOPW_SIG_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVURUE3bm10V0drVTlZcnd3SWE1QkZJZGhnWWZlRnY0VHZIYU5SQm9GUG1hOGdJYS9zSG1wQTM2K1p0REhQcGxCNndGWDlZN2RJQ2pUNFZuYThzUVRCdy9weXNPNEVpemdvPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMjM1CWZpbGU6aGVsbG8uYmluCWhhc2hlZAp2UkNkUW9HOW1nWGx3OVNkblRFUENMOEp1dmkrTGlTbVZ1UjFoQTEzT0U1T3NGbTJnZnNSVVFpMFJkUjN1SUNiMVFETGJpcStRODcxWGZaamtGeXJDQT09Cg==";

        for (label, pub_b64, sig_b64) in [
            ("passworded", PW_PUB_B64, PW_SIG_B64),
            ("passwordless", NOPW_PUB_B64, NOPW_SIG_B64),
        ] {
            // minisign 0.12（-H）の暗号署名・file:<name> 抽出自体は通ることを確認
            let pks = decode_pubkey_ring(&[pub_b64]).unwrap();
            let sig = decode_signature(sig_b64).unwrap();
            let mut verifier = pks[0].verify_stream(&sig).unwrap();
            verifier.update(payload);
            verifier
                .finalize()
                .unwrap_or_else(|e| panic!("{label} ベクタの署名検証に失敗: {e}"));
            assert_eq!(
                extract_trusted_comment_filename(sig.trusted_comment()).unwrap(),
                "hello.bin"
            );

            // ただしインストーラ名が yt-browser_0.15.0_x64-setup.exe と不一致のためダウンロード通信前に A-8 で拒否される
            let tmp_dir = tempfile::tempdir().expect("tempdir");
            let update = AvailableUpdate {
                version: "0.15.0".to_string(),
                url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
                signature: sig_b64.to_string(),
                notes: String::new(),
            };
            let err = download_and_verify_installer_with_config(
                &http,
                &update,
                &[EMBEDDED_PUBKEYS[0], pub_b64],
                UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
                tmp_dir.path(),
                MAX_REDIRECTS,
                MAX_INSTALLER_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, UpdaterError::SignatureVerificationFailed(_)),
                "{label} 不一致拒否エラーが想定外: {err}"
            );
            assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());
        }

        // `sign_minisign.ps1` 同一形式（\thashed）かつ期待ファイル名一致のベクタは通過する
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let (port, srv) = spawn_mock_http_server(vec![http_200(TEST_PAYLOAD)]);
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
            signature: A8_SIG_015_B64.to_string(),
            notes: String::new(),
        };
        let verified_path = download_and_verify_installer_with_config(
            &http,
            &update,
            &[EMBEDDED_PUBKEYS[0], A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .expect("aligned minisign vector must succeed");
        assert_eq!(std::fs::read(&verified_path).unwrap(), TEST_PAYLOAD);
        let _ = srv.join();
    }

    /// UPD-12 (A-8): `trusted_comment` の `file:<name>` 不一致（旧版ロールバック・任意ファイル名・欠如）
    /// および `update.url` 末尾ファイル名不一致を `check_update_with_config` と
    /// `download_and_verify_installer_with_config` 双方で通信前にフェイルクローズ拒否することを検証する。
    #[tokio::test]
    async fn upd_12_rejects_trusted_comment_and_url_filename_mismatch() {
        let http = HttpClients::new().expect("HttpClients::new");
        let pubkey_b64 = test_pubkey_b64();
        let sig_b64 = test_sig_b64();

        // 1. 署名内の file: が 0.14.0 なのに version=0.15.0（旧署名済みバイナリへのロールバック攻撃）
        // 2. 署名内の file: が "test"（別ファイル名）
        // 3. trusted_comment に file: トークン自体がない
        for (label, pk, sig) in [
            ("rollback-0.14.0", A8_TEST_PUB_B64, A8_SIG_014_B64),
            ("arbitrary-file-test", pubkey_b64.as_str(), sig_b64.as_str()),
            ("missing-file-token", A8_TEST_PUB_B64, A8_SIG_NO_FILE_B64),
        ] {
            // 1a. download_and_verify_installer_with_config: 接続先 127.0.0.1:9 へ通信する前に拒否
            let tmp_dir = tempfile::tempdir().expect("tempdir");
            let update = AvailableUpdate {
                version: "0.15.0".to_string(),
                url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
                signature: sig.to_string(),
                notes: String::new(),
            };
            let err = download_and_verify_installer_with_config(
                &http,
                &update,
                &[pk],
                UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
                tmp_dir.path(),
                MAX_REDIRECTS,
                MAX_INSTALLER_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, UpdaterError::SignatureVerificationFailed(_)),
                "{label} (download): expected SignatureVerificationFailed, got {err}"
            );
            assert!(
                std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none(),
                "{label}: 一時ファイルが削除されるべき"
            );

            // 1b. check_update_with_config: 不正・ロールバック候補の時点で更新通知を出さず拒否
            let (port, srv) = {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let port = listener.local_addr().unwrap().port();
                let sig_owned = sig.to_string();
                let handle = thread::spawn(move || {
                    let manifest = serde_json::json!({
                        "version": "0.15.0",
                        "platforms": {
                            "windows-x86_64": {
                                "url": format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
                                "signature": sig_owned
                            }
                        }
                    })
                    .to_string();
                    if let Ok((mut s, _)) = listener.accept() {
                        let mut b = [0u8; 2048];
                        let _ = s.read(&mut b);
                        let _ = s.write_all(&http_200(manifest.as_bytes()));
                    }
                });
                (port, handle)
            };
            let err = check_update_with_config(
                &http,
                &format!("http://127.0.0.1:{port}/latest.json"),
                "0.14.0",
                &[pk],
                UrlPolicy::LoopbackTestOnly { allowed_port: port },
                MAX_REDIRECTS,
                MAX_MANIFEST_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, UpdaterError::SignatureVerificationFailed(_)),
                "{label} (check_update): expected SignatureVerificationFailed, got {err}"
            );
            let _ = srv.join();
        }

        // 4. update.url 末尾ファイル名が version と不一致ならダウンロード前・check_update 双方で拒否
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let update_bad_url = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: "http://127.0.0.1:9/yt-browser_0.14.0_x64-setup.exe".to_string(),
            signature: A8_SIG_014_B64.to_string(),
            notes: String::new(),
        };
        let err = download_and_verify_installer_with_config(
            &http,
            &update_bad_url,
            &[A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
        assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());

        let (port, srv) = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().unwrap().port();
            let handle = thread::spawn(move || {
                let manifest = serde_json::json!({
                    "version": "0.15.0",
                    "platforms": {
                        "windows-x86_64": {
                            "url": format!("http://127.0.0.1:{port}/yt-browser_0.14.0_x64-setup.exe"),
                            "signature": A8_SIG_014_B64
                        }
                    }
                })
                .to_string();
                if let Ok((mut s, _)) = listener.accept() {
                    let mut b = [0u8; 2048];
                    let _ = s.read(&mut b);
                    let _ = s.write_all(&http_200(manifest.as_bytes()));
                }
            });
            (port, handle)
        };
        let err = check_update_with_config(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            "0.14.0",
            &[A8_TEST_PUB_B64],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
        let _ = srv.join();
    }
}
