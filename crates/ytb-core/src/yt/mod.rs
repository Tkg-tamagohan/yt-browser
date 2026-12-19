//! yt-dlp 子プロセスの呼び出し（仕様決定 A / 技術方針 P、設計書 §5）。
//! Phase 1 ではパス解決・バージョン確認・`yt-dlp -U` 更新のみを提供する。
//! Phase 5 で検索（ytsearch + flat-playlist）を追加した。
//! バックエンドの差し替え面はこのモジュール内の関数群が担う
//! （トレイト抽象化は導入を遅延。decision-records「Phase 5 で確定した事項」参照）。

use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::process::Command;

use crate::db::Db;
use crate::util::lock;

mod runtime;
pub use runtime::{
    executable_file_name, js_runtime_arg, js_runtime_args, js_runtime_raw_option,
    managed_executable, resolve_deno_from, DenoSource, ResolvedDeno, DENO_PROGRAM,
    SETTING_DENO_PATH, YTDLP_PROGRAM,
};
use runtime::{is_executable_file, resolve_program_in_path};

/// yt-dlp 呼び出しのタイムアウト。`-U` や `-J` はネットワーク依存なので長めに取る。
const PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// `PATH` 探索キャッシュの有効期間（TTL）。
const YTDLP_PATH_CACHE_TTL: Duration = Duration::from_secs(60);

/// 実行時 `NotFound` 発生時に全 `YtDlpResolver` の `PATH` キャッシュを即無効化するための世代。
static YTDLP_PATH_CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// `PATH` 探索キャッシュを即時無効化する（実行時 `NotFound` 等から呼ぶ）。
pub(crate) fn invalidate_ytdlp_path_cache() {
    YTDLP_PATH_CACHE_EPOCH.fetch_add(1, Ordering::Release);
}

#[derive(Clone)]
struct PathCacheEntry {
    epoch: u64,
    env_hash: u64,
    cached_at: Instant,
    resolved: Option<String>,
}

fn hash_path_env(path_env: Option<&OsStr>, pathext_env: Option<&OsStr>, cwd: Option<&Path>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path_env.hash(&mut hasher);
    pathext_env.hash(&mut hasher);
    cwd.hash(&mut hasher);
    hasher.finish()
}

/// 設定キー: yt-dlp のパスをユーザーが明示する場合の上書き設定。
pub const SETTING_YTDLP_PATH: &str = "ytdlp.path";
/// 設定キー: YouTube の PO Token（FR-86、仕様決定 DK）。空・未設定は未指定。
/// 設定時は YouTube へ問い合わせる yt-dlp 呼び出しへ
/// `--extractor-args "youtube:po_token=<値>"` を自動構成して伝達する。
/// 値は yt-dlp の `po_token` 引数の形式そのまま（`web.gvs+<token>` 等の
/// client.context 付き形式を含む）。汎用の extractor-args 設定キーは持たない。
pub const SETTING_PO_TOKEN: &str = "ytdlp.po_token";
/// 設定キー: 画質式（`ytdl-format`）のユーザー上書き。
pub const SETTING_QUALITY_FORMAT: &str = "quality.format";
/// 設定キー: カスタム画質式の永続保持（プリセット切替後も再生タブから再選択可能にする）。
pub const SETTING_QUALITY_CUSTOM_FORMAT: &str = "quality.custom_format";

/// インスタンス起動時の画質式を解決する。
/// 優先順は「インスタンス別の指定 > `quality.format`」。
/// いずれも空文字・空白のみは未設定として扱い、下の段へ進む。
pub fn resolve_launch_format(
    explicit: Option<&str>,
    global_format: Option<String>,
) -> Option<String> {
    let normalize = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    if let Some(f) = explicit.and_then(normalize) {
        return Some(f);
    }
    global_format.and_then(|s| normalize(&s))
}

/// `ytdlp.po_token` の設定値を読む（FR-86、仕様決定 DK）。
/// 未設定・空・空白のみは None。読み取り失敗も未設定と同じ None として扱い、
/// 呼び出しを設定由来の引数なしで続行する（設定読み取り失敗で yt-dlp
/// 呼び出し自体を止めない。他キーの解決と同じ扱い）。
pub fn po_token_setting(db: &Db) -> Option<String> {
    db.setting_get(SETTING_PO_TOKEN)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// PO Token の設定値から yt-dlp `--extractor-args` に渡す値
/// `youtube:po_token=<設定値>` を構成する（FR-86、仕様決定 DK）。
/// 前後空白は削り、空は None とする。値はトリム後そのまま埋め込むため、
/// `<client>.<context>+<token>` 形式や `;` 以降の併記の解釈は yt-dlp 側に委ねる
/// （暫定解釈。visitor_data 等の併用が必要な場合は `T;visitor_data=V` の形の
/// 設定値で yt-dlp の引数構文へ逃がせる）。
pub fn po_token_extractor_arg(po_token: Option<&str>) -> Option<String> {
    let t = po_token.map(str::trim).filter(|s| !s.is_empty())?;
    Some(format!("youtube:po_token={t}"))
}

/// yt-dlp 起動引数へ追加する `--extractor-args` の組（FR-86、仕様決定 DK）。
/// PO Token 未設定なら空列を返し、既存の引数構成へそのまま `.args()` で併合できる。
pub fn po_token_args(po_token: Option<&str>) -> Vec<String> {
    match po_token_extractor_arg(po_token) {
        Some(arg) => vec!["--extractor-args".to_string(), arg],
        None => Vec::new(),
    }
}

#[derive(Debug, Error)]
pub enum YtError {
    #[error("yt-dlp の起動に失敗: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("yt-dlp が終了コード {code} で失敗: {stderr}")]
    Exit { code: i32, stderr: String },
    #[error("yt-dlp が時間内に応答しなかった")]
    Timeout,
    #[error("yt-dlp が見つからない。インストールするか設定 `ytdlp.path` でパスを指定してください")]
    NotFound,
    #[error("yt-dlp の出力の JSON 解析に失敗: {0}")]
    Json(#[from] serde_json::Error),
    #[error("yt-dlp の出力に channel_id が含まれていない")]
    NoChannelId,
    #[error("yt-dlp の出力が想定外の形式: {0}")]
    Malformed(String),
}

/// yt-dlp のバイナリパス解決器。
///
/// 解決順（Phase 1 で確定し、Issue #513 で管理ディレクトリを追加）:
/// 1. `settings.ytdlp_path`（`ytdlp.path` のユーザー指定）
/// 2. 同梱リソースの `yt-dlp`（配布フェーズで bundle に同梱する想定）
/// 3. アプリ管理ディレクトリの `bin/yt-dlp(.exe)`（`with_managed_bin_dir` 指定時のみ）
/// 4. PATH 上の `yt-dlp`（システムインストールのフォールバック）
///
/// deno も同じ解決器から「設定 `deno.path` → 管理ディレクトリ → PATH」の順で解決する。
#[derive(Clone)]
pub struct YtDlpResolver {
    /// 同梱リソース探索用のディレクトリ。Tauri の resource_dir を起動時に確定して保持する。
    resource_dir: Option<std::path::PathBuf>,
    /// アプリ管理ディレクトリ（`deps::managed` が検証付きで配置する `bin`）。未指定なら探索しない。
    managed_bin_dir: Option<PathBuf>,
    /// `PATH` 探索結果のみを対象とした TTL キャッシュ（設定・同梱リソース・管理ディレクトリは毎回参照）。
    path_cache: Arc<Mutex<Option<PathCacheEntry>>>,
}

impl YtDlpResolver {
    pub fn new(resource_dir: Option<std::path::PathBuf>) -> Self {
        Self {
            resource_dir,
            managed_bin_dir: None,
            path_cache: Arc::new(Mutex::new(None)),
        }
    }

    /// アプリ管理ディレクトリを解決順の 3 段目（同梱リソースの次、PATH の前）として設定する。
    /// None なら管理ディレクトリを探索しない（`new` と同じ従来の 3 段解決）。
    pub fn with_managed_bin_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.managed_bin_dir = dir;
        self
    }

    /// 設定済みのアプリ管理ディレクトリ。
    pub fn managed_bin_dir(&self) -> Option<&Path> {
        self.managed_bin_dir.as_deref()
    }

    /// 利用する yt-dlp を同期的に解決する（設定 → 同梱リソース → 管理ディレクトリ → ファイルシステム PATH 走査）。
    /// 子プロセスは一切起動しない。
    /// `ytdlp.path` 設定は毎回先頭で参照して設定変更を即時反映し、`PATH` 探索結果のみ
    /// TTL 60 秒＋`PATH`/`PATHEXT` ハッシュ一致＋実行時 `NotFound` 即無効化でキャッシュする。
    pub fn resolve_sync(&self, db: &Db) -> Option<String> {
        if let Ok(Some(path)) = db.setting_get(SETTING_YTDLP_PATH) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(dir) = &self.resource_dir {
            let bundled = dir.join(executable_file_name(YTDLP_PROGRAM));
            if is_executable_file(&bundled) {
                return Some(bundled.to_string_lossy().into_owned());
            }
        }
        if let Some(managed) = self
            .managed_bin_dir
            .as_deref()
            .and_then(|dir| managed_executable(dir, YTDLP_PROGRAM))
        {
            return Some(managed.to_string_lossy().into_owned());
        }
        let path_env = std::env::var_os("PATH");
        let pathext_env = std::env::var_os("PATHEXT");
        let cwd = std::env::current_dir().ok();
        self.resolve_path_cached(
            path_env.as_deref(),
            pathext_env.as_deref(),
            cwd.as_deref(),
            Instant::now(),
        )
    }

    fn resolve_path_cached(
        &self,
        path_env: Option<&OsStr>,
        pathext_env: Option<&OsStr>,
        cwd: Option<&Path>,
        now: Instant,
    ) -> Option<String> {
        let env_hash = hash_path_env(path_env, pathext_env, cwd);
        let epoch = YTDLP_PATH_CACHE_EPOCH.load(Ordering::Acquire);
        {
            let guard = lock(&self.path_cache);
            if let Some(entry) = guard.as_ref() {
                if entry.epoch == epoch
                    && entry.env_hash == env_hash
                    && now.saturating_duration_since(entry.cached_at) < YTDLP_PATH_CACHE_TTL
                {
                    return entry.resolved.clone();
                }
            }
        }
        let resolved = resolve_ytdlp_in_path(path_env, pathext_env, cwd)
            .map(|p| p.to_string_lossy().into_owned());
        if YTDLP_PATH_CACHE_EPOCH.load(Ordering::Acquire) == epoch {
            *lock(&self.path_cache) = Some(PathCacheEntry {
                epoch,
                env_hash,
                cached_at: now,
                resolved: resolved.clone(),
            });
        }
        resolved
    }

    /// 利用する yt-dlp を解決する。見つからなければ None。
    /// 戻り値は実行可能なパス。
    pub async fn resolve(&self, db: &Db) -> Option<String> {
        // 1. 設定による明示パス（Tokio ワーカースレッドの同期 DB ブロックを避ける）
        let db_owned = db.clone();
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.resolve_sync(&db_owned))
            .await
            .ok()
            .flatten()
    }

    /// `ytdlp_status` 用に解決パスとバージョンを得る。
    pub async fn status(&self, db: &Db) -> (Option<String>, Option<String>) {
        let path = self.resolve(db).await;
        let version = match &path {
            Some(p) => version(p).await.ok(),
            None => None,
        };
        (path, version)
    }

    /// deno を「設定 `deno.path` → 管理ディレクトリ → PATH」の順で同期的に解決する。
    /// 子プロセスは起動せず、ファイルシステムの存在確認だけを行う。
    pub fn resolve_deno_sync(&self, db: &Db) -> Option<ResolvedDeno> {
        let setting = db.setting_get(SETTING_DENO_PATH).ok().flatten();
        let path_env = std::env::var_os("PATH");
        let pathext_env = std::env::var_os("PATHEXT");
        let cwd = std::env::current_dir().ok();
        resolve_deno_from(
            setting.as_deref(),
            self.managed_bin_dir.as_deref(),
            path_env.as_deref(),
            pathext_env.as_deref(),
            cwd.as_deref(),
        )
    }

    /// `resolve_deno_sync` を Tokio のブロッキングスレッドで実行する。
    pub async fn resolve_deno(&self, db: &Db) -> Option<ResolvedDeno> {
        let db_owned = db.clone();
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.resolve_deno_sync(&db_owned))
            .await
            .ok()
            .flatten()
    }

    /// yt-dlp へ `--js-runtimes deno:<絶対パス>` で明示伝達すべき deno を同期的に解決する。
    /// 設定 `deno.path` の絶対パス、または管理ディレクトリの deno だけを返し、
    /// PATH 上の deno は yt-dlp 自身の既定探索に委ねるため走査しない。
    pub fn js_runtime_deno_sync(&self, db: &Db) -> Option<PathBuf> {
        let setting = db.setting_get(SETTING_DENO_PATH).ok().flatten();
        resolve_deno_from(
            setting.as_deref(),
            self.managed_bin_dir.as_deref(),
            None,
            None,
            None,
        )
        .and_then(|d| d.explicit_runtime_path().map(Path::to_path_buf))
    }

    /// `js_runtime_deno_sync` を Tokio のブロッキングスレッドで実行する。
    pub async fn js_runtime_deno(&self, db: &Db) -> Option<PathBuf> {
        let db_owned = db.clone();
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.js_runtime_deno_sync(&db_owned))
            .await
            .ok()
            .flatten()
    }
}

/// `yt-dlp --version` を実行してバージョン文字列を返す。
pub async fn version(path: &str) -> Result<String, YtError> {
    let out = run_checked(Command::new(path).arg("--version")).await?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `yt-dlp -U`（セルフアップデート）を実行して出力末尾を返す。
/// システム管理のパスでは権限不足で失敗し得る。決定記録どおり stdout/stderr の
/// 両方の出力を返し、失敗時もその出力をエラーメッセージに含める。
pub async fn update(path: &str) -> Result<String, YtError> {
    // --no-cookies: ユーザーの yt-dlp config で --cookies が指定されていると
    // 起動時に読み込み・終了時に保存を試み、書き込み不可なら save_cookies の
    // PermissionError で -U 自体が失敗扱いになるため、更新経路では無効化する
    let out = run_checked(Command::new(path).arg("-U").arg("--no-cookies")).await?;
    Ok(combined_output(&out))
}

/// stdout + stderr をまとめて返す。`-U` は進捗を stdout に出すので失敗時も
/// stdout を捨てない（決定記録「出力をそのまま UI に返す」）。
/// 各ストリームを別々に 500 文字へ切り詰め、長い stdout に stderr の診断が
/// 潰されないようにする。
fn combined_output(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut s: String = stdout.trim().chars().take(500).collect();
    let err: String = stderr.trim().chars().take(500).collect();
    if !err.is_empty() {
        if !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&err);
    }
    s
}

/// チャンネル URL（@handle 等）からチャンネル ID を解決する。
/// `--flat-playlist --playlist-end 1 --dump-single-json` で最小限の取得に留める。
/// 返される JSON の `channel_id` を読む（プレイリスト型応答を想定）。
/// `po_token` は設定 `ytdlp.po_token` の値（FR-86、仕様決定 DK）。
/// `js_runtime_deno` は `YtDlpResolver::js_runtime_deno` の解決結果（Issue #513）。
pub async fn channel_id(
    path: &str,
    url: &str,
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Result<String, YtError> {
    let out = run_checked(
        Command::new(path)
            .arg(url)
            .arg("--flat-playlist")
            .arg("--playlist-end")
            .arg("1")
            .arg("--dump-single-json")
            .args(po_token_args(po_token))
            .args(js_runtime_args(js_runtime_deno)),
    )
    .await?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    v.get("channel_id")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
        .ok_or(YtError::NoChannelId)
}

/// `video_channel_ref` が単一 yt-dlp JSON 応答から同時抽出するメタ情報（仕様決定 U・DY）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoChannelInfo {
    pub candidates: Vec<String>,
    pub channel_title: Option<String>,
    pub title: Option<String>,
}

/// 再生中動画のチャンネル参照候補と表示用メタを単一 yt-dlp 呼び出しから取る
/// （FR-12、仕様決定 U・DY）。
/// `channel_id` → `uploader_id` → `channel_url` の順に `subscribe_channel` が
/// 受理できる参照候補を抽出し、あわせて `channel` → `uploader` からチャンネル名、
/// `title` から動画題名を同時抽出する。
/// 動画視聴ページは単一項目のプレイリストとして `--flat-playlist` で軽く取る。
/// `po_token` は設定 `ytdlp.po_token` の値（FR-86、仕様決定 DK）。
/// `js_runtime_deno` は `YtDlpResolver::js_runtime_deno` の解決結果（Issue #513）。
pub async fn video_channel_ref(
    path: &str,
    video_id: &str,
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Result<VideoChannelInfo, YtError> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let out = run_checked(
        Command::new(path)
            .arg(&url)
            .arg("--flat-playlist")
            .arg("--dump-single-json")
            .args(po_token_args(po_token))
            .args(js_runtime_args(js_runtime_deno)),
    )
    .await?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    select_video_channel_info(&v)
}

/// yt-dlp の `--dump-single-json` 応答から `VideoChannelInfo` を選択する（仕様決定 U・DY）。
/// `entries` 配列を含むプレイリスト形式応答ではトップレベルのプレイリスト所有者情報を
/// 動画へ誤帰属させないよう `entries[0]` のみを判定し、単一動画 JSON ではトップレベルを判定する。
/// 参照候補が無い場合でも、対象動画に `channel_title` が取れていれば履歴検索用メタとして返す。
fn select_video_channel_info(v: &serde_json::Value) -> Result<VideoChannelInfo, YtError> {
    if let Some(entries) = v.get("entries").and_then(|e| e.as_array()) {
        if let Some(first) = entries.first() {
            let info = extract_video_channel_info(first);
            if !info.candidates.is_empty() || info.channel_title.is_some() {
                return Ok(info);
            }
        }
        return Err(YtError::NoChannelId);
    }
    let top = extract_video_channel_info(v);
    if !top.candidates.is_empty() || top.channel_title.is_some() {
        return Ok(top);
    }
    Err(YtError::NoChannelId)
}

fn non_empty_yt_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "None")
        .map(str::to_string)
}

/// yt-dlp のメタ JSON から参照候補・チャンネル名（`channel` → `uploader`）・題名を抽出する。
fn extract_video_channel_info(v: &serde_json::Value) -> VideoChannelInfo {
    VideoChannelInfo {
        candidates: channel_ref_candidates(v),
        channel_title: non_empty_yt_str(v, "channel").or_else(|| non_empty_yt_str(v, "uploader")),
        title: non_empty_yt_str(v, "title"),
    }
}

/// メタ JSON から `channel_id` → `uploader_id` → `channel_url` の順に
/// 購読解決へ渡せる候補を拾う。`uploader_id` が `@` なしで来た場合は
/// `@` を補う（暫定: ハンドルとみなす）。yt-dlp が文字列 "None" を
/// 出力することがあるため空扱いする（実測確認済み、ytsearch と同じ罠）。
fn channel_ref_candidates(v: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(cid) = non_empty_yt_str(v, "channel_id") {
        out.push(cid);
    }
    if let Some(up) = non_empty_yt_str(v, "uploader_id") {
        // UC 形の uploader_id はチャンネル ID として扱う（yt-dlp が
        // uploader_id に UC ID を出すことがある。`@UC...` と解釈すると
        // 存在しないハンドルへ解決してしまう）
        out.push(if is_uc_channel_id(&up) || up.starts_with('@') {
            up
        } else {
            format!("@{up}")
        });
    }
    if let Some(url) = non_empty_yt_str(v, "channel_url") {
        out.push(url);
    }
    out
}

/// チャンネルタブの投稿一覧（FR-21・FR-55、仕様決定 AN・CF のバックフィル）。
/// `/videos`・`/streams`・`/shorts` タブを flat-playlist で `start..=end`
/// （1 始まり）の範囲取得する。戻り値は `(video_id, title, thumbnail_url)` の列。
/// 投稿日はチャンネルタブの flat エントリに載らないため取らない
/// （videos.published_at は NULL で投入され、フィード一覧では末尾側に並ぶ）。
/// `po_token` は設定 `ytdlp.po_token` の値（FR-86、仕様決定 DK）。
/// `js_runtime_deno` は `YtDlpResolver::js_runtime_deno` の解決結果（Issue #513）。
pub async fn channel_tab_entries(
    path: &str,
    channel_id: &str,
    tab: &str,
    start: u32,
    end: u32,
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Result<Vec<(String, String, Option<String>)>, YtError> {
    let url = format!("https://www.youtube.com/channel/{channel_id}/{tab}");
    let out = run_checked(
        Command::new(path)
            .arg(&url)
            .arg("--flat-playlist")
            .arg("--playlist-start")
            .arg(start.to_string())
            .arg("--playlist-end")
            .arg(end.to_string())
            .arg("--dump-single-json")
            .args(po_token_args(po_token))
            .args(js_runtime_args(js_runtime_deno)),
    )
    .await?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    parse_channel_tab(&v)
}

/// チャンネルタブ応答のパース。`entries` が配列のプレイリスト応答だけを
/// 正常として受理する（空配列はタブ末尾の正常な 0 件）。
/// `entries` 欠落や配列でない応答はタブとして解析できていないため
/// エラーにし、取得成功扱いで取得位置を据え置いたまま繰り返さない
/// （FR-21「取得不能は状態として明示し、空データを正常と誤認させない」）
fn parse_channel_tab(
    v: &serde_json::Value,
) -> Result<Vec<(String, String, Option<String>)>, YtError> {
    let Some(entries) = v.get("entries") else {
        return Err(YtError::Malformed("entries キーがありません".to_string()));
    };
    let Some(entries) = entries.as_array() else {
        return Err(YtError::Malformed(
            "entries が配列ではありません".to_string(),
        ));
    };
    let mut items = Vec::new();
    for e in entries {
        let Some(id) = e.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let title = e
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        items.push((id.to_string(), title, pick_thumbnail(e, id)));
    }
    Ok(items)
}

/// YouTube プレイリストのメタと項目一覧（FR-10、仕様決定 R）。
/// `--flat-playlist --dump-single-json` で取り、項目を `VideoRef` へ変換する。
/// 戻り値は `(プレイリスト名, 登録順の VideoRef 列)`。
/// 項目は動画 ID の取れたものだけを返し、ID の無いエントリは飛ばす。
/// `po_token` は設定 `ytdlp.po_token` の値（FR-86、仕様決定 DK）。
/// `js_runtime_deno` は `YtDlpResolver::js_runtime_deno` の解決結果（Issue #513）。
pub async fn playlist_meta(
    path: &str,
    url: &str,
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Result<(Option<String>, Vec<crate::model::VideoRef>), YtError> {
    let out = run_checked(
        Command::new(path)
            .arg(url)
            .arg("--flat-playlist")
            .arg("--dump-single-json")
            .args(po_token_args(po_token))
            .args(js_runtime_args(js_runtime_deno)),
    )
    .await?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    Ok(parse_playlist_meta(&v))
}

/// プレイリスト JSON のパース。`entries[]` を順に `VideoRef` へ写す。
/// `channel_id` は UC 形だけ採用し、チャンネル名は `channel` → `uploader` の順で拾う。
fn parse_playlist_meta(v: &serde_json::Value) -> (Option<String>, Vec<crate::model::VideoRef>) {
    let title = v.get("title").and_then(|x| x.as_str()).map(str::to_string);
    let mut items = Vec::new();
    if let Some(entries) = v.get("entries").and_then(|e| e.as_array()) {
        for e in entries {
            let Some(id) = e.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            let channel_id = e
                .get("channel_id")
                .and_then(|x| x.as_str())
                .filter(|s| crate::model::is_channel_id(s))
                .map(str::to_string);
            let channel_title = e
                .get("channel")
                .or_else(|| e.get("uploader"))
                .and_then(|x| x.as_str())
                .map(str::to_string);
            items.push(crate::model::VideoRef {
                video_id: id.to_string(),
                title: e
                    .get("title")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                channel_id,
                channel_title,
                thumbnail_url: pick_thumbnail(e, id),
            });
        }
    }
    (title, items)
}

/// PATH 環境変数をファイルシステム走査して `yt-dlp` 実行ファイルのフルパスを解決する。
/// 空の PATH 要素は CWE-427 防止のためスキップし、相対要素は `cwd` 基準で解決する。
pub(crate) fn resolve_ytdlp_in_path(
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    resolve_program_in_path(YTDLP_PROGRAM, path_env, pathext_env, cwd)
}

/// コマンド出力を Win32 Job Object 登録およびタイムアウト付きで実行する。
/// `kill_on_drop(true)` と Job Object によりタイムアウト時・異常終了時とも確実に終了する
/// （ドロップだけではプロセスが残る）。
async fn run_with_timeout(cmd: &mut Command) -> Result<std::process::Output, YtError> {
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::util::CREATE_NO_WINDOW);
    match tokio::time::timeout(PROCESS_TIMEOUT, crate::util::job_object::output_in_job(cmd)).await {
        Ok(res) => res.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                invalidate_ytdlp_path_cache();
            }
            YtError::Spawn(e)
        }),
        Err(_) => Err(YtError::Timeout),
    }
}

/// `run_with_timeout` を実行し、終了コードが非 0 なら `YtError::Exit` を返す。
async fn run_checked(cmd: &mut Command) -> Result<std::process::Output, YtError> {
    let out = run_with_timeout(cmd).await?;
    if !out.status.success() {
        return Err(YtError::Exit {
            code: out.status.code().unwrap_or(-1),
            stderr: combined_output(&out),
        });
    }
    Ok(out)
}

/// `yt-dlp "ytsearch<N>:<query>" --dump-json --flat-playlist` による検索（設計書 §5）。
/// flat エントリはチャンネル一覧表示と同等の軽量メタだけを持つ。
/// `limit` は取得する最大件数。
/// `po_token` は設定 `ytdlp.po_token` の値（FR-86、仕様決定 DK）。
/// `js_runtime_deno` は `YtDlpResolver::js_runtime_deno` の解決結果（Issue #513）。
pub async fn search(
    path: &str,
    query: &str,
    limit: u32,
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Result<Vec<crate::model::SearchResult>, YtError> {
    let out = run_checked(
        Command::new(path)
            .arg(format!("ytsearch{limit}:{query}"))
            .arg("--dump-json")
            .arg("--flat-playlist")
            .arg("--no-warnings")
            .args(po_token_args(po_token))
            .args(js_runtime_args(js_runtime_deno)),
    )
    .await?;
    Ok(parse_search_jsonl(&out.stdout))
}

/// 動画 ID からサムネイル URL を組み立てる。
/// flat エントリが `thumbnails` を持たない場合のフォールバックとして使う。
/// `i.ytimg.com` の静的 URL パターンで、CSP img-src の許可範囲内。
fn video_thumbnail(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

/// `thumbnails` 配列から最後尾（高解像度側）の URL を取る。無ければフォールバック。
fn pick_thumbnail(entry: &serde_json::Value, video_id: &str) -> Option<String> {
    entry
        .get("thumbnails")
        .and_then(|t| t.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(|u| u.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(video_thumbnail(video_id)))
}

/// UC プレフィックス付きチャンネル ID（`UC` + 22 文字）かどうか。
/// マイグレーション v4 以降、DB 内の channel_id はこの形に正規化されている。
fn is_uc_channel_id(s: &str) -> bool {
    s.len() == 24 && s.starts_with("UC")
}

/// `--dump-json --flat-playlist` の行単位 JSONL を `SearchResult` へ変換する。
/// パース不能な行は捨てる（1 行の腐敗で全体を失敗させない暫定仕様）。
fn parse_search_jsonl(bytes: &[u8]) -> Vec<crate::model::SearchResult> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in bytes.split(|&b| b == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(|s| s.as_str()) else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        // flat エントリの id は動画 ID。プレイリスト等は _type=url で url 側を見るべきだが、
        // ytsearch のエントリは動画なので id のみ採用する。
        let title = v
            .get("title")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        // channel_id は UC ID、uploader_id は @handle のことがある（実測確認）。
        // ブロック・購読の判定が UC 前提なので、UC 形の値だけを採用する。
        let channel_id = ["channel_id", "uploader_id"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(|s| s.as_str()))
            .find(|s| is_uc_channel_id(s))
            .map(|s| s.to_string());
        // @handle はブロックキーに使えないが subscribe_channel の入力には使えるため、
        // UC ID が取れなかった結果でも購読導線を残せるよう別フィールドで露出する。
        let uploader_id = v
            .get("uploader_id")
            .and_then(|s| s.as_str())
            .filter(|s| s.starts_with('@'))
            .map(|s| s.to_string());
        let channel_title = v
            .get("channel")
            .or_else(|| v.get("uploader"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());
        out.push(crate::model::SearchResult {
            video_id: id.to_string(),
            title,
            channel_id,
            uploader_id,
            channel_title,
            duration_sec: v.get("duration").and_then(|d| d.as_i64()),
            view_count: v.get("view_count").and_then(|c| c.as_i64()),
            thumbnail_url: pick_thumbnail(&v, id),
        });
    }
    out
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod path_cache_tests {
    use super::*;

    fn create_dummy_ytdlp(dir: &Path) -> PathBuf {
        let name = if cfg!(windows) {
            "yt-dlp.exe"
        } else {
            "yt-dlp"
        };
        let path = dir.join(name);
        std::fs::write(&path, b"dummy").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        path
    }

    /// CORE-OPT-09A: PATH キャッシュの TTL・環境変数ハッシュ変更・実行時 NotFound 無効化を検証する。
    #[tokio::test]
    async fn ytdlp_path_cache_respects_ttl_env_hash_and_not_found_invalidation() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let bin1 = create_dummy_ytdlp(dir1.path());
        let bin2 = create_dummy_ytdlp(dir2.path());

        let resolver = YtDlpResolver::new(None);
        let t0 = Instant::now();
        let path1 = std::ffi::OsString::from(dir1.path());
        let pathext = std::ffi::OsString::from(".EXE;.CMD;.BAT");

        let first = resolver.resolve_path_cached(Some(&path1), Some(&pathext), None, t0);
        assert_eq!(first, Some(bin1.to_string_lossy().into_owned()));

        // 実体を消しても TTL 内・同一 PATH/PATHEXT ならキャッシュがヒットする
        std::fs::remove_file(&bin1).unwrap();
        let cached = resolver.resolve_path_cached(
            Some(&path1),
            Some(&pathext),
            None,
            t0 + Duration::from_secs(30),
        );
        assert_eq!(cached, Some(bin1.to_string_lossy().into_owned()));

        // TTL (60s) 超過で再探索され、削除済みの None が返る
        let expired = resolver.resolve_path_cached(
            Some(&path1),
            Some(&pathext),
            None,
            t0 + YTDLP_PATH_CACHE_TTL,
        );
        assert_eq!(expired, None);

        // PATH が変われば即座に再探索される
        let path2 = std::ffi::OsString::from(dir2.path());
        let switched = resolver.resolve_path_cached(
            Some(&path2),
            Some(&pathext),
            None,
            t0 + YTDLP_PATH_CACHE_TTL + Duration::from_secs(1),
        );
        assert_eq!(switched, Some(bin2.to_string_lossy().into_owned()));

        // 存在しないバイナリ実行で NotFound が発生すると即座にキャッシュが無効化される
        std::fs::remove_file(&bin2).unwrap();
        let err = version("__definitely_missing_ytdlp_binary_for_cache_test__")
            .await
            .unwrap_err();
        assert!(matches!(err, YtError::Spawn(e) if e.kind() == std::io::ErrorKind::NotFound));
        let invalidated = resolver.resolve_path_cached(
            Some(&path2),
            Some(&pathext),
            None,
            t0 + YTDLP_PATH_CACHE_TTL + Duration::from_secs(2),
        );
        assert_eq!(invalidated, None);
    }

    /// CORE-OPT-09A: `ytdlp.path` 設定変更はキャッシュを介さず即座に反映される。
    #[test]
    fn ytdlp_setting_change_bypasses_path_cache_immediately() {
        let db = Db::connect_in_memory().unwrap();
        let resolver = YtDlpResolver::new(None);
        db.setting_set(SETTING_YTDLP_PATH, "/custom/yt-dlp-a")
            .unwrap();
        assert_eq!(
            resolver.resolve_sync(&db).as_deref(),
            Some("/custom/yt-dlp-a")
        );
        db.setting_set(SETTING_YTDLP_PATH, "/custom/yt-dlp-b")
            .unwrap();
        assert_eq!(
            resolver.resolve_sync(&db).as_deref(),
            Some("/custom/yt-dlp-b")
        );
    }
}
