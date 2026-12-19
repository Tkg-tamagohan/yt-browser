//! yt-dlp・deno のアプリ管理導入（検証付き取得・更新、Issue #513）。
//!
//! 3 層一方向依存ルールに従いドメイン層 `deps` に置き、`yt`（同層の下位部品として探索と引数構築のみ）と
//! 下位共有層 `util::http::HttpClients` だけを参照する。`yt` からこのモジュールへの参照は持たない。
//!
//! # セキュリティ不変条件（フェイルクローズ）
//! - 取得は利用者の明示操作から呼ばれる [`install_managed_tool`] だけで行い、起動時の自動取得経路は持たない。
//! - HTTP 取得は [`HttpClients::no_redirect`] を用いた手動リダイレクトループで行い、初期 URL と全ホップで
//!   HTTPS・認証情報なし・明示ポートなし・許可ホスト（各ツールの公式 GitHub Releases パスと公式アセット CDN）限定・
//!   最大リダイレクト回数・応答サイズ上限・タイムアウトを強制する。
//! - 公式チェックサム（yt-dlp は `SHA2-256SUMS`、deno は `<asset>.sha256sum`）を厳格に解析し、
//!   未知形式・欠落・重複・不一致はすべて拒否する。SHA-256 が完全一致した場合だけ配置へ進む。
//! - 一時ファイルは管理ディレクトリ内へ `create_new` で作り、RAII ガードで失敗・キャンセル・不一致時に即削除する。
//! - deno の ZIP は単一の対象エントリだけを受理し、危険なエントリ名（`..`・絶対パス・ドライブ指定・
//!   バックスラッシュ）・シンボリックリンク・余分なエントリ・展開サイズ上限超過を拒否する。
//! - 配置は同一ディレクトリ内の `rename` による置換で行い、実行中ロックや共有違反で置換できない場合は
//!   一時ファイルを削除して [`ManagedInstallError::ReplaceBusy`]（更新拒否、再試行を促す）を返す。

use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::LOCATION;
use reqwest::StatusCode;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use url::Url;

use crate::util::http::HttpClients;
use crate::util::lock;
use crate::yt::{executable_file_name, DENO_PROGRAM, YTDLP_PROGRAM};

/// アプリ識別子（データ・ログ・管理ディレクトリ名に使う。`ytb-gpui` の `platform::paths` と同じ値）。
pub const APP_IDENTIFIER: &str = "io.github.tkg-tamagohan.yt-browser";

/// 管理ディレクトリ名（`<base>/bin`）。
pub const MANAGED_BIN_DIR_NAME: &str = "bin";

/// 手動リダイレクトの最大追跡回数。
pub const MAX_REDIRECTS: usize = 10;

/// チェックサムファイルの応答サイズ上限（64 KiB）。
pub const MAX_CHECKSUM_BYTES: u64 = 64 * 1024;

/// yt-dlp 単体実行ファイルの応答サイズ上限（64 MiB。公式 `yt-dlp.exe` は 20 MiB 前後）。
pub const MAX_YTDLP_BYTES: u64 = 64 * 1024 * 1024;

/// deno ZIP の応答サイズ上限（192 MiB。公式 Windows 版 ZIP は 50 MiB 前後）。
pub const MAX_DENO_ARCHIVE_BYTES: u64 = 192 * 1024 * 1024;

/// deno ZIP からの展開サイズ上限（512 MiB。公式 `deno.exe` は 150 MiB 前後）。
pub const MAX_DENO_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// チェックサム取得のタイムアウト。
const CHECKSUM_TIMEOUT: Duration = Duration::from_secs(30);

/// 実行ファイル・アーカイブ取得のタイムアウト（本文受信完了まで）。
const BINARY_TIMEOUT: Duration = Duration::from_secs(600);

/// 進捗イベントを間引く単位（256 KiB ごと、および受信完了時に通知する）。
const PROGRESS_STEP_BYTES: u64 = 256 * 1024;

/// 取得に用いる User-Agent。
const INSTALL_USER_AGENT: &str = concat!("yt-browser/", env!("CARGO_PKG_VERSION"));

/// 管理ディレクトリ内の一時ファイル名の接頭辞（`<接頭辞><ツール名>-<乱数>.<拡張子>`）。
const TEMP_FILE_PREFIX: &str = ".ytb-managed-";

/// GitHub Releases 公式アセット CDN ホスト一覧（`updater` と同じ集合）。
const ALLOWED_ASSET_CDN_HOSTS: &[&str] = &[
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// yt-dlp 公式リリースのパス接頭辞（`github.com` 許可時の制約）。
const YTDLP_RELEASES_PREFIX: &str = "/yt-dlp/yt-dlp/releases/";

/// deno 公式リリースのパス接頭辞（`github.com` 許可時の制約）。
const DENO_RELEASES_PREFIX: &str = "/denoland/deno/releases/";

/// 一時ファイル名生成用のプロセス内単調カウンタ。
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 配置先パスごとの導入処理中フラグ（同一配置先への同時導入を拒否する）。
static INSTALLS_IN_PROGRESS: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// 管理ディレクトリを解決する純粋関数（`ytb-gpui` の `platform::paths::resolve_app_paths_from` と同じ優先順）。
///
/// - `perf_enabled` かつ `perf_data_dir`（`YB_PERF_DATA_DIR`）が空でない: `<perf_data_dir>/bin`
/// - `yb_data_dir`（`YB_DATA_DIR`）が空でない: `<yb_data_dir>/bin`
/// - `local_appdata`（`LOCALAPPDATA`）が空でない: `<local_appdata>/<APP_IDENTIFIER>/bin`
/// - いずれも無い: `<data_dir>/bin`
///
/// 隔離実行（ベンチマーク・開発検証）では本番ユーザー環境の管理ディレクトリへ一切触れない。
pub fn managed_bin_dir_from(
    perf_enabled: bool,
    perf_data_dir: Option<&OsStr>,
    yb_data_dir: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
    data_dir: &Path,
) -> PathBuf {
    let non_empty = |v: Option<&OsStr>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    if perf_enabled {
        if let Some(perf_dir) = non_empty(perf_data_dir) {
            return perf_dir.join(MANAGED_BIN_DIR_NAME);
        }
    }
    if let Some(custom_dir) = non_empty(yb_data_dir) {
        return custom_dir.join(MANAGED_BIN_DIR_NAME);
    }
    if let Some(local) = non_empty(local_appdata) {
        return local.join(APP_IDENTIFIER).join(MANAGED_BIN_DIR_NAME);
    }
    data_dir.join(MANAGED_BIN_DIR_NAME)
}

/// 現在の環境変数から管理ディレクトリを解決する（`data_dir` は `LOCALAPPDATA` 未設定時の基点）。
pub fn managed_bin_dir(data_dir: &Path) -> PathBuf {
    managed_bin_dir_from(
        crate::util::perf::enabled(),
        std::env::var_os("YB_PERF_DATA_DIR").as_deref(),
        std::env::var_os("YB_DATA_DIR").as_deref(),
        std::env::var_os("LOCALAPPDATA").as_deref(),
        data_dir,
    )
}

/// 管理導入の対象ツール。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ManagedTool {
    YtDlp,
    Deno,
}

impl ManagedTool {
    /// 実行ファイル基底名（`yt-dlp` / `deno`）。
    pub fn program(self) -> &'static str {
        match self {
            Self::YtDlp => YTDLP_PROGRAM,
            Self::Deno => DENO_PROGRAM,
        }
    }

    /// 管理ディレクトリ内での配置ファイル名（Windows は `.exe` 付き）。
    pub fn installed_file_name(self) -> String {
        executable_file_name(self.program())
    }

    /// 管理ディレクトリ内での配置先パス。
    pub fn installed_path(self, bin_dir: &Path) -> PathBuf {
        bin_dir.join(self.installed_file_name())
    }
}

/// 導入処理の段階。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedInstallPhase {
    /// 公式チェックサムの取得と解析。
    FetchingChecksum,
    /// 実行ファイル（またはアーカイブ）の取得。
    Downloading,
    /// SHA-256 照合。
    Verifying,
    /// アーカイブからの展開（deno のみ）。
    Extracting,
    /// 管理ディレクトリへの置換配置。
    Installing,
}

/// UI 非依存の構造化進捗イベント（上位層はこれを受けて表示・診断を行う）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedInstallEvent {
    /// 段階の開始。
    Phase {
        tool: ManagedTool,
        phase: ManagedInstallPhase,
    },
    /// 取得済みバイト数（`total` は `Content-Length` が無ければ None）。
    Progress {
        tool: ManagedTool,
        downloaded: u64,
        total: Option<u64>,
    },
    /// 配置完了。
    Completed { tool: ManagedTool, path: PathBuf },
    /// 失敗（一時ファイルは削除済み）。`error` は表示・診断用の文言。
    Failed { tool: ManagedTool, error: String },
}

/// 導入処理のキャンセル指示（UI 側から共有して `cancel` を呼ぶ）。
#[derive(Clone, Debug)]
pub struct InstallCancel(Arc<InstallCancelInner>);

#[derive(Debug)]
struct InstallCancelInner {
    cancelled: AtomicBool,
    notify: watch::Sender<bool>,
}

impl Default for InstallCancel {
    fn default() -> Self {
        let (notify, _) = watch::channel(false);
        Self(Arc::new(InstallCancelInner {
            cancelled: AtomicBool::new(false),
            notify,
        }))
    }
}

impl InstallCancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// キャンセルを指示する。待機中の HTTP 受信を即座に起床し、進行中の展開・配置を境界で中断して一時ファイルを削除する。
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        let _ = self.0.notify.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    async fn wait_cancelled(&self) {
        let mut rx = self.0.notify.subscribe();
        if self.is_cancelled() || *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() || self.is_cancelled() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

/// 外部 `InstallCancel` と、Future 破棄時にのみ立つ内部中断フラグを組み合わせた実行単位キャンセル。
/// 呼び出し元の `InstallCancel` を汚染せずに、`spawn_blocking` 内の展開・配置へ中断を伝える。
#[derive(Clone)]
struct RunCancel {
    external: InstallCancel,
    dropped: InstallCancel,
}

impl RunCancel {
    fn new(external: &InstallCancel) -> (Self, DropCancelGuard) {
        let dropped = InstallCancel::new();
        let guard = DropCancelGuard {
            dropped: dropped.clone(),
            armed: true,
        };
        (
            Self {
                external: external.clone(),
                dropped,
            },
            guard,
        )
    }

    #[cfg(test)]
    fn from_external(external: &InstallCancel) -> Self {
        Self {
            external: external.clone(),
            dropped: InstallCancel::new(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.external.is_cancelled() || self.dropped.is_cancelled()
    }

    async fn wait_cancelled(&self) {
        tokio::select! {
            biased;
            () = self.external.wait_cancelled() => {}
            () = self.dropped.wait_cancelled() => {}
        }
    }
}

/// `install_with_config` が完走前に drop されたとき、内部中断フラグだけを立てる RAII ガード。
struct DropCancelGuard {
    dropped: InstallCancel,
    armed: bool,
}

impl DropCancelGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DropCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.dropped.cancel();
        }
    }
}

/// 管理導入のエラー型。いずれの場合も一時ファイルは削除済みで、既存の配置は変更しない。
#[derive(Debug, Error)]
pub enum ManagedInstallError {
    #[error("この OS・CPU 向けの公式バイナリは管理導入の対象外です: {0}")]
    UnsupportedPlatform(String),
    #[error("同じ配置先への導入が既に進行中です: {0}")]
    AlreadyInProgress(String),
    #[error("許可されていない取得 URL です: {0}")]
    DisallowedUrl(String),
    #[error("リダイレクト回数が上限（{0} 回）を超えました")]
    TooManyRedirects(usize),
    #[error("リダイレクト応答に有効な Location ヘッダがありません")]
    MissingRedirectLocation,
    #[error("HTTP 通信に失敗しました: {0}")]
    Http(String),
    #[error("配布サーバーがエラー応答を返しました (HTTP {0})")]
    HttpStatus(u16),
    #[error("応答サイズが上限（{limit} バイト）を超過しました")]
    ResponseTooLarge { limit: u64 },
    #[error("公式チェックサムの形式が不正です: {0}")]
    InvalidChecksum(String),
    #[error("公式チェックサムに対象アセット（{0}）の記載がありません")]
    ChecksumMissing(String),
    #[error("SHA-256 が公式チェックサムと一致しません（{asset}）")]
    ChecksumMismatch { asset: String },
    #[error("アーカイブの形式が不正です: {0}")]
    InvalidArchive(String),
    #[error("アーカイブに安全でないエントリ名が含まれています: {0}")]
    UnsafeArchiveEntry(String),
    #[error("アーカイブに想定外のエントリが含まれています: {0}")]
    UnexpectedArchiveEntry(String),
    #[error("アーカイブに対象エントリ（{0}）がありません")]
    MissingArchiveEntry(String),
    #[error("展開サイズが上限（{limit} バイト）を超過しました")]
    ExtractedTooLarge { limit: u64 },
    #[error("導入がキャンセルされました")]
    Cancelled,
    #[error(
        "実行中または他のプロセスが使用中のため {path} を置き換えられません。終了してから再試行してください"
    )]
    ReplaceBusy { path: String },
    #[error("ファイル操作に失敗しました: {0}")]
    Io(String),
}

/// 公式チェックサムの形式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChecksumFormat {
    /// `sha256sum` 形式の複数行一覧（yt-dlp `SHA2-256SUMS`）。
    Sha256Sums,
    /// 単一アセット用（deno `<asset>.sha256sum`。PowerShell `Get-FileHash` の一覧形式または `sha256sum` 1 行）。
    SingleAsset,
}

/// 取得物の形態。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Payload {
    /// 実行ファイル単体。
    Raw,
    /// ZIP 内の単一エントリ。
    Zip { entry: String },
}

/// 取得対象のリリースアセット定義。
#[derive(Clone, Debug)]
struct ReleaseAsset {
    asset_name: String,
    binary_url: String,
    checksum_url: String,
    checksum_format: ChecksumFormat,
    payload: Payload,
    max_download_bytes: u64,
    max_extracted_bytes: u64,
}

/// URL 検証ポリシー。本番では [`UrlPolicy::Production`] だけを使い、
/// テスト時のみ明示構成で loopback `http` モックを許容する。
#[derive(Clone, Copy, Debug)]
enum UrlPolicy {
    Production {
        github_prefix: &'static str,
    },
    #[cfg(test)]
    LoopbackTestOnly {
        allowed_port: u16,
    },
}

/// 取得の上限値群。
#[derive(Clone, Copy, Debug)]
struct FetchLimits {
    max_redirects: usize,
    checksum_timeout: Duration,
    binary_timeout: Duration,
}

impl FetchLimits {
    const PRODUCTION: Self = Self {
        max_redirects: MAX_REDIRECTS,
        checksum_timeout: CHECKSUM_TIMEOUT,
        binary_timeout: BINARY_TIMEOUT,
    };
}

/// 公式リリースのアセット名を現在の OS・CPU から決める。
fn ytdlp_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("windows", "x86") => Some("yt-dlp_x86.exe"),
        ("windows", "aarch64") => Some("yt-dlp_arm64.exe"),
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("macos", _) => Some("yt-dlp_macos"),
        _ => None,
    }
}

fn deno_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("deno-x86_64-pc-windows-msvc.zip"),
        ("linux", "x86_64") => Some("deno-x86_64-unknown-linux-gnu.zip"),
        ("linux", "aarch64") => Some("deno-aarch64-unknown-linux-gnu.zip"),
        ("macos", "x86_64") => Some("deno-x86_64-apple-darwin.zip"),
        ("macos", "aarch64") => Some("deno-aarch64-apple-darwin.zip"),
        _ => None,
    }
}

/// 公式リリース（最新版）のアセット定義を返す。`base` は `.../releases/latest/download/` 形式。
fn release_asset_with_base(
    tool: ManagedTool,
    base: &str,
) -> Result<ReleaseAsset, ManagedInstallError> {
    let platform = || format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    match tool {
        ManagedTool::YtDlp => {
            let name = ytdlp_asset_name()
                .ok_or_else(|| ManagedInstallError::UnsupportedPlatform(platform()))?;
            Ok(ReleaseAsset {
                asset_name: name.to_string(),
                binary_url: format!("{base}{name}"),
                checksum_url: format!("{base}SHA2-256SUMS"),
                checksum_format: ChecksumFormat::Sha256Sums,
                payload: Payload::Raw,
                max_download_bytes: MAX_YTDLP_BYTES,
                max_extracted_bytes: 0,
            })
        }
        ManagedTool::Deno => {
            let name = deno_asset_name()
                .ok_or_else(|| ManagedInstallError::UnsupportedPlatform(platform()))?;
            Ok(ReleaseAsset {
                asset_name: name.to_string(),
                binary_url: format!("{base}{name}"),
                checksum_url: format!("{base}{name}.sha256sum"),
                checksum_format: ChecksumFormat::SingleAsset,
                payload: Payload::Zip {
                    entry: executable_file_name(DENO_PROGRAM),
                },
                max_download_bytes: MAX_DENO_ARCHIVE_BYTES,
                max_extracted_bytes: MAX_DENO_EXTRACTED_BYTES,
            })
        }
    }
}

fn production_release(tool: ManagedTool) -> Result<(ReleaseAsset, UrlPolicy), ManagedInstallError> {
    let (base, prefix) = match tool {
        ManagedTool::YtDlp => (
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/",
            YTDLP_RELEASES_PREFIX,
        ),
        ManagedTool::Deno => (
            "https://github.com/denoland/deno/releases/latest/download/",
            DENO_RELEASES_PREFIX,
        ),
    };
    let asset = release_asset_with_base(tool, base)?;
    Ok((
        asset,
        UrlPolicy::Production {
            github_prefix: prefix,
        },
    ))
}

/// 公式リリースの最新版を検証付きで取得し、管理ディレクトリ `bin_dir` へ配置する。
///
/// 利用者の明示操作（導入・更新ボタン等）からのみ呼ぶこと。成功時は配置先パスを返す。
/// `on_event` には段階・進捗・完了・失敗の構造化イベントを順に通知する。
/// 失敗・キャンセル時は一時ファイルを削除し、既存の配置ファイルは変更しない。
pub async fn install_managed_tool(
    http: &HttpClients,
    tool: ManagedTool,
    bin_dir: &Path,
    on_event: &(dyn Fn(ManagedInstallEvent) + Send + Sync),
    cancel: &InstallCancel,
) -> Result<PathBuf, ManagedInstallError> {
    let prepared = production_release(tool);
    let result = match prepared {
        Ok((asset, policy)) => {
            install_with_config(
                http,
                tool,
                &asset,
                bin_dir,
                policy,
                FetchLimits::PRODUCTION,
                on_event,
                cancel,
            )
            .await
        }
        Err(e) => Err(e),
    };
    report_result(tool, result, on_event)
}

/// 結果を完了・失敗イベントとして通知してから返す。
fn report_result(
    tool: ManagedTool,
    result: Result<PathBuf, ManagedInstallError>,
    on_event: &(dyn Fn(ManagedInstallEvent) + Send + Sync),
) -> Result<PathBuf, ManagedInstallError> {
    match &result {
        Ok(path) => on_event(ManagedInstallEvent::Completed {
            tool,
            path: path.clone(),
        }),
        Err(e) => {
            tracing::warn!(tool = tool.program(), error = %e, "管理導入に失敗");
            on_event(ManagedInstallEvent::Failed {
                tool,
                error: e.to_string(),
            });
        }
    }
    result
}

/// 同一配置先への同時導入を防ぐ RAII ガード。
struct InProgressGuard {
    dest: PathBuf,
}

impl InProgressGuard {
    fn acquire(dest: &Path) -> Result<Self, ManagedInstallError> {
        let mut guard = lock(&INSTALLS_IN_PROGRESS);
        let set = guard.get_or_insert_with(HashSet::new);
        if !set.insert(dest.to_path_buf()) {
            return Err(ManagedInstallError::AlreadyInProgress(
                dest.display().to_string(),
            ));
        }
        Ok(Self {
            dest: dest.to_path_buf(),
        })
    }
}

impl Drop for InProgressGuard {
    fn drop(&mut self) {
        if let Some(set) = lock(&INSTALLS_IN_PROGRESS).as_mut() {
            set.remove(&self.dest);
        }
    }
}

/// 失敗・早期 return・キャンセル（future の破棄）時に一時ファイルを確実に削除する RAII ガード。
///
/// Windows ではファイルハンドルが開いたままだと削除に失敗するため、
/// ファイルハンドルは本ガードより後に宣言（先に drop）するか、明示的に `drop` すること。
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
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

#[allow(clippy::too_many_arguments)]
async fn install_with_config(
    http: &HttpClients,
    tool: ManagedTool,
    asset: &ReleaseAsset,
    bin_dir: &Path,
    policy: UrlPolicy,
    limits: FetchLimits,
    on_event: &(dyn Fn(ManagedInstallEvent) + Send + Sync),
    cancel: &InstallCancel,
) -> Result<PathBuf, ManagedInstallError> {
    let (run_cancel, mut drop_cancel_guard) = RunCancel::new(cancel);
    check_cancel(&run_cancel)?;
    let dest = tool.installed_path(bin_dir);
    let in_progress = Arc::new(InProgressGuard::acquire(&dest)?);
    tokio::fs::create_dir_all(bin_dir)
        .await
        .map_err(|e| io_error("管理ディレクトリの作成", &e))?;
    // 前回の異常終了で残った同ツールの一時ファイルを掃除する（同一配置先の同時導入は上で拒否済み）
    remove_stale_temp_files(bin_dir, tool);

    // 1. 公式チェックサムの取得と解析
    on_event(ManagedInstallEvent::Phase {
        tool,
        phase: ManagedInstallPhase::FetchingChecksum,
    });
    let checksum_resp = fetch_with_manual_redirects(
        http,
        &asset.checksum_url,
        policy,
        limits.max_redirects,
        limits.checksum_timeout,
        MAX_CHECKSUM_BYTES,
        &run_cancel,
    )
    .await?;
    let checksum_body = read_body_bounded(checksum_resp, MAX_CHECKSUM_BYTES, &run_cancel).await?;
    let expected = match asset.checksum_format {
        ChecksumFormat::Sha256Sums => parse_sha256sums(&checksum_body, &asset.asset_name)?,
        ChecksumFormat::SingleAsset => {
            parse_single_asset_checksum(&checksum_body, &asset.asset_name)?
        }
    };
    check_cancel(&run_cancel)?;

    // 2. 本体の取得（SHA-256 を逐次計算しながら一時ファイルへ書き出す）
    on_event(ManagedInstallEvent::Phase {
        tool,
        phase: ManagedInstallPhase::Downloading,
    });
    let resp = fetch_with_manual_redirects(
        http,
        &asset.binary_url,
        policy,
        limits.max_redirects,
        limits.binary_timeout,
        asset.max_download_bytes,
        &run_cancel,
    )
    .await?;
    let download_ext = match asset.payload {
        Payload::Raw => "part",
        Payload::Zip { .. } => "zip.part",
    };
    let (download_guard, actual) = download_to_temp(
        resp,
        bin_dir,
        tool,
        download_ext,
        asset.max_download_bytes,
        on_event,
        &run_cancel,
    )
    .await?;

    // 3. SHA-256 照合（不一致ならガードが一時ファイルを削除する）
    on_event(ManagedInstallEvent::Phase {
        tool,
        phase: ManagedInstallPhase::Verifying,
    });
    if actual != expected {
        return Err(ManagedInstallError::ChecksumMismatch {
            asset: asset.asset_name.clone(),
        });
    }
    check_cancel(&run_cancel)?;

    // 4. 展開（ZIP のみ）。ブロッキング完了まで排他と ZIP ガードを保持し、
    //    Future 破棄時もハンドルを閉じてから一時ファイルを確実に削除する。
    let executable_guard = match &asset.payload {
        Payload::Raw => download_guard,
        Payload::Zip { entry } => {
            on_event(ManagedInstallEvent::Phase {
                tool,
                phase: ManagedInstallPhase::Extracting,
            });
            let out_path = new_temp_path(bin_dir, tool, "part");
            let entry = entry.clone();
            let max = asset.max_extracted_bytes;
            let cancel_flag = run_cancel.clone();
            let in_progress_for_task = Arc::clone(&in_progress);
            tokio::task::spawn_blocking(move || {
                let _in_progress = in_progress_for_task;
                let _download_guard = download_guard;
                extract_single_entry(_download_guard.path(), &entry, &out_path, max, &cancel_flag)
            })
            .await
            .map_err(|e| ManagedInstallError::Io(format!("展開タスクの失敗: {e}")))??
        }
    };
    check_cancel(&run_cancel)?;

    // 5. 置換配置（ブロッキング完了まで排他を保持し、rename 直前にも中断判定する）
    on_event(ManagedInstallEvent::Phase {
        tool,
        phase: ManagedInstallPhase::Installing,
    });
    let dest_for_task = dest.clone();
    let cancel_flag = run_cancel.clone();
    let in_progress_for_task = Arc::clone(&in_progress);
    tokio::task::spawn_blocking(move || {
        let _in_progress = in_progress_for_task;
        install_verified_file(executable_guard, &dest_for_task, &cancel_flag)
    })
    .await
    .map_err(|e| ManagedInstallError::Io(format!("配置タスクの失敗: {e}")))??;
    drop_cancel_guard.disarm();
    Ok(dest)
}

fn check_cancel(cancel: &RunCancel) -> Result<(), ManagedInstallError> {
    if cancel.is_cancelled() {
        Err(ManagedInstallError::Cancelled)
    } else {
        Ok(())
    }
}

fn io_error(context: &str, e: &std::io::Error) -> ManagedInstallError {
    ManagedInstallError::Io(format!("{context}: {e}"))
}

/// エラー文言・ログ用に URL からクエリとフラグメント（署名付き CDN URL のトークン等）を除く。
fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let end = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
    trimmed[..end].to_string()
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
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    }
}

/// 生 URL パス部にパストラバーサル記号（`..`・`\`・`%2e`・`%5c`）が混入していないか検査する。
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
fn validate_url(raw: &str, policy: UrlPolicy) -> Result<Url, ManagedInstallError> {
    let trimmed = raw.trim();
    let shown = redact_url(trimmed);
    if trimmed.is_empty() {
        return Err(ManagedInstallError::DisallowedUrl(
            "URL が空です".to_string(),
        ));
    }
    if has_suspicious_path_traversal(trimmed) {
        return Err(ManagedInstallError::DisallowedUrl(format!(
            "パストラバーサル表現を含む URL は許可されません: {shown}"
        )));
    }
    let url = Url::parse(trimmed)
        .map_err(|e| ManagedInstallError::DisallowedUrl(format!("URL 解析失敗 ({shown}): {e}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ManagedInstallError::DisallowedUrl(
            "認証情報を含む URL は許可されません".to_string(),
        ));
    }
    match policy {
        UrlPolicy::Production { github_prefix } => {
            if url.scheme() != "https" {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "HTTPS 以外のスキームは許可されません: {shown}"
                )));
            }
            if url.port().is_some() || raw_url_has_explicit_port(trimmed) {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "明示ポート指定のある URL は許可されません: {shown}"
                )));
            }
            let Some(host) = url.host_str() else {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "ホスト名が欠落しています: {shown}"
                )));
            };
            let host_lower = host.to_ascii_lowercase();
            if host_lower == "github.com" {
                if !url.path().starts_with(github_prefix) {
                    return Err(ManagedInstallError::DisallowedUrl(format!(
                        "github.com の許可パス外です: {shown}"
                    )));
                }
            } else if !ALLOWED_ASSET_CDN_HOSTS.contains(&host_lower.as_str()) {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "許可されていないホストです: {host_lower}"
                )));
            }
            Ok(url)
        }
        #[cfg(test)]
        UrlPolicy::LoopbackTestOnly { allowed_port } => {
            if url.scheme() != "http" {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "テストポリシーでは http のみ許可します: {shown}"
                )));
            }
            if url.host_str() != Some("127.0.0.1") {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "テストポリシーで許可されていないホストです: {shown}"
                )));
            }
            if url.port() != Some(allowed_port) {
                return Err(ManagedInstallError::DisallowedUrl(format!(
                    "テストポリシーで許可されていないポートです: {shown}"
                )));
            }
            Ok(url)
        }
    }
}

/// `HttpClients::no_redirect` を用いた手動リダイレクトループで最終応答を得る。
async fn fetch_with_manual_redirects(
    http: &HttpClients,
    initial_url: &str,
    policy: UrlPolicy,
    max_redirects: usize,
    timeout: Duration,
    max_bytes: u64,
    cancel: &RunCancel,
) -> Result<reqwest::Response, ManagedInstallError> {
    let mut current_raw = initial_url.to_string();
    for hops in 0..=max_redirects {
        check_cancel(cancel)?;
        let current_url = validate_url(&current_raw, policy)?;
        let send_fut = http
            .no_redirect
            .get(current_url.as_str())
            .header(reqwest::header::USER_AGENT, INSTALL_USER_AGENT)
            .timeout(timeout)
            .send();
        let resp = tokio::select! {
            biased;
            () = cancel.wait_cancelled() => return Err(ManagedInstallError::Cancelled),
            res = send_fut => res.map_err(|e| ManagedInstallError::Http(e.without_url().to_string()))?,
        };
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
                return Err(ManagedInstallError::TooManyRedirects(max_redirects));
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ManagedInstallError::MissingRedirectLocation)?;
            // 絶対 URL は生文字列のまま次ホップで検証し（`Url::join` は明示 443 を正規化するため）、
            // 相対 URL は現在 URL 基準で解決する
            if loc.contains("://") {
                current_raw = loc.to_string();
            } else {
                let next = current_url.join(loc).map_err(|e| {
                    ManagedInstallError::DisallowedUrl(format!("リダイレクト先解析失敗: {e}"))
                })?;
                current_raw = next.to_string();
            }
            continue;
        }
        if !status.is_success() {
            return Err(ManagedInstallError::HttpStatus(status.as_u16()));
        }
        if let Some(len) = resp.content_length() {
            if len > max_bytes {
                return Err(ManagedInstallError::ResponseTooLarge { limit: max_bytes });
            }
        }
        return Ok(resp);
    }
    Err(ManagedInstallError::TooManyRedirects(max_redirects))
}

/// 応答本文をサイズ上限付きでバイト列へ読み込む（チェックサム用の小さな本文に限る）。
async fn read_body_bounded(
    mut resp: reqwest::Response,
    max_bytes: u64,
    cancel: &RunCancel,
) -> Result<Vec<u8>, ManagedInstallError> {
    let mut buf = Vec::new();
    loop {
        check_cancel(cancel)?;
        let next = tokio::select! {
            biased;
            () = cancel.wait_cancelled() => return Err(ManagedInstallError::Cancelled),
            res = resp.chunk() => res.map_err(|e| ManagedInstallError::Http(e.without_url().to_string()))?,
        };
        let Some(chunk) = next else {
            break;
        };
        check_cancel(cancel)?;
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(ManagedInstallError::ResponseTooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// 応答本文を管理ディレクトリ内の一時ファイルへ書き出しつつ SHA-256 を計算する。
/// 失敗・キャンセル・上限超過時はガードの drop で一時ファイルを削除する。
async fn download_to_temp(
    mut resp: reqwest::Response,
    bin_dir: &Path,
    tool: ManagedTool,
    ext: &str,
    max_bytes: u64,
    on_event: &(dyn Fn(ManagedInstallEvent) + Send + Sync),
    cancel: &RunCancel,
) -> Result<(TempFileGuard, [u8; 32]), ManagedInstallError> {
    let total = resp.content_length();
    let (guard, mut file) = create_temp_file(bin_dir, tool, ext).await?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut downloaded: u64 = 0;
    let mut next_report = PROGRESS_STEP_BYTES;
    on_event(ManagedInstallEvent::Progress {
        tool,
        downloaded: 0,
        total,
    });
    loop {
        check_cancel(cancel)?;
        let next = tokio::select! {
            biased;
            () = cancel.wait_cancelled() => return Err(ManagedInstallError::Cancelled),
            res = resp.chunk() => res.map_err(|e| ManagedInstallError::Http(e.without_url().to_string()))?,
        };
        let Some(chunk) = next else {
            break;
        };
        check_cancel(cancel)?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > max_bytes {
            return Err(ManagedInstallError::ResponseTooLarge { limit: max_bytes });
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| io_error("一時ファイルへの書き込み", &e))?;
        if downloaded >= next_report {
            next_report = downloaded.saturating_add(PROGRESS_STEP_BYTES);
            on_event(ManagedInstallEvent::Progress {
                tool,
                downloaded,
                total,
            });
        }
    }
    if let Some(expected_len) = total {
        if downloaded != expected_len {
            return Err(ManagedInstallError::Http(format!(
                "受信サイズが Content-Length と一致しません（{downloaded} / {expected_len} バイト）"
            )));
        }
    }
    file.flush()
        .await
        .map_err(|e| io_error("一時ファイルのフラッシュ", &e))?;
    file.sync_all()
        .await
        .map_err(|e| io_error("一時ファイルの同期", &e))?;
    drop(file);
    on_event(ManagedInstallEvent::Progress {
        tool,
        downloaded,
        total,
    });
    let digest = hasher.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Ok((guard, out))
}

/// 安全なランダム名の一時ファイルパスを生成する（区切り文字・トラバーサル記号を構造上含まない）。
fn new_temp_path(bin_dir: &Path, tool: ManagedTool, ext: &str) -> PathBuf {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u32(std::process::id());
    let part1 = h1.finish();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(part1 ^ 0x9e37_79b9_7f4a_7c15);
    h2.write_u64(seq.wrapping_add(1));
    let part2 = h2.finish();
    bin_dir.join(format!(
        "{TEMP_FILE_PREFIX}{}-{part1:016x}{part2:016x}.{ext}",
        tool.program()
    ))
}

/// 既存ファイル上書き・シンボリックリンク悪用を防ぐため `create_new` で一時ファイルを作る。
async fn create_temp_file(
    bin_dir: &Path,
    tool: ManagedTool,
    ext: &str,
) -> Result<(TempFileGuard, tokio::fs::File), ManagedInstallError> {
    for _ in 0..8 {
        let candidate = new_temp_path(bin_dir, tool, ext);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => return Ok((TempFileGuard::new(candidate), file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_error("一時ファイルの作成", &e)),
        }
    }
    Err(ManagedInstallError::Io(
        "一時ファイル名の衝突が続いたため作成できません".to_string(),
    ))
}

/// 管理ディレクトリに残った同ツールの一時ファイルを削除する（失敗は無視する）。
fn remove_stale_temp_files(bin_dir: &Path, tool: ManagedTool) {
    let prefix = format!("{TEMP_FILE_PREFIX}{}-", tool.program());
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 16 進 64 文字の SHA-256 表記をバイト列へ変換する（大文字・小文字とも受理）。
fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, &[hi, lo]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(hi)? << 4) | nibble(lo)?;
    }
    Some(out)
}

/// チェックサム本文をテキストへ変換する（UTF-8 BOM・UTF-16LE BOM に対応し、それ以外の非 UTF-8 は拒否）。
fn decode_checksum_text(body: &[u8]) -> Result<String, ManagedInstallError> {
    if let Some(rest) = body.strip_prefix(&[0xFF, 0xFE]) {
        if rest.len() % 2 != 0 {
            return Err(ManagedInstallError::InvalidChecksum(
                "UTF-16 のバイト長が奇数です".to_string(),
            ));
        }
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16(&units).map_err(|_| {
            ManagedInstallError::InvalidChecksum("UTF-16 として不正です".to_string())
        });
    }
    let body = body.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(body);
    String::from_utf8(body.to_vec())
        .map_err(|_| ManagedInstallError::InvalidChecksum("UTF-8 として不正です".to_string()))
}

/// `sha256sum` 形式の 1 行（`<hex64><空白><空白または*><ファイル名>`）を解析する。
fn parse_sha256sum_line(line: &str) -> Option<([u8; 32], &str)> {
    let hex = line.get(..64)?;
    let digest = decode_sha256_hex(hex)?;
    let rest = &line[64..];
    let name = rest
        .strip_prefix("  ")
        .or_else(|| rest.strip_prefix(" *"))?;
    if name.is_empty() || name.trim() != name {
        return None;
    }
    Some((digest, name))
}

/// yt-dlp `SHA2-256SUMS`（`sha256sum` 形式の複数行）から対象アセットの SHA-256 を取り出す。
/// 解析できない行が 1 行でもあれば未知形式として拒否し、対象の欠落・重複も拒否する。
fn parse_sha256sums(body: &[u8], asset_name: &str) -> Result<[u8; 32], ManagedInstallError> {
    let text = decode_checksum_text(body)?;
    let mut found: Option<[u8; 32]> = None;
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let (digest, name) = parse_sha256sum_line(line).ok_or_else(|| {
            ManagedInstallError::InvalidChecksum(format!("{} 行目を解析できません", idx + 1))
        })?;
        if name == asset_name {
            if found.is_some() {
                return Err(ManagedInstallError::InvalidChecksum(format!(
                    "{asset_name} の記載が重複しています"
                )));
            }
            found = Some(digest);
        }
    }
    found.ok_or_else(|| ManagedInstallError::ChecksumMissing(asset_name.to_string()))
}

/// deno `<asset>.sha256sum` から SHA-256 を取り出す。
///
/// 受理する形式は次の 2 つだけで、それ以外は未知形式として拒否する。
/// - PowerShell `Get-FileHash` の一覧形式（`Algorithm : SHA256` / `Hash : <hex64>` / `Path : <パス>` を各 1 回）。
///   `Path` の末尾ファイル名が対象アセット名と一致することを要求する。
/// - `sha256sum` 形式の 1 行（ファイル名が対象アセット名と一致すること）。
fn parse_single_asset_checksum(
    body: &[u8],
    asset_name: &str,
) -> Result<[u8; 32], ManagedInstallError> {
    let text = decode_checksum_text(body)?;
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .collect();
    let invalid = |msg: &str| ManagedInstallError::InvalidChecksum(msg.to_string());
    if lines.len() == 1 && !lines[0].contains(" : ") {
        let (digest, name) = parse_sha256sum_line(lines[0])
            .ok_or_else(|| invalid("sha256sum 形式として不正です"))?;
        if name != asset_name {
            return Err(ManagedInstallError::ChecksumMissing(asset_name.to_string()));
        }
        return Ok(digest);
    }

    let mut algorithm: Option<&str> = None;
    let mut hash: Option<&str> = None;
    let mut path: Option<&str> = None;
    for line in &lines {
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("Get-FileHash 一覧形式として不正な行があります"))?;
        let slot = match key.trim() {
            "Algorithm" => &mut algorithm,
            "Hash" => &mut hash,
            "Path" => &mut path,
            _ => return Err(invalid("Get-FileHash 一覧形式に未知の項目があります")),
        };
        if slot.is_some() {
            return Err(invalid("Get-FileHash 一覧形式の項目が重複しています"));
        }
        *slot = Some(value.trim());
    }
    let (Some(algorithm), Some(hash), Some(path)) = (algorithm, hash, path) else {
        return Err(invalid("Get-FileHash 一覧形式の必須項目が欠けています"));
    };
    if !algorithm.eq_ignore_ascii_case("SHA256") {
        return Err(invalid("SHA256 以外のアルゴリズムです"));
    }
    let file_name = path.rsplit(['\\', '/']).next().unwrap_or("");
    if file_name != asset_name {
        return Err(ManagedInstallError::ChecksumMissing(asset_name.to_string()));
    }
    decode_sha256_hex(hash).ok_or_else(|| invalid("SHA-256 の 16 進表記が不正です"))
}

/// ZIP エントリ名が安全な相対パスか判定する（`..`・`.`・空要素・絶対パス・ドライブ指定・
/// バックスラッシュ・NUL・制御文字を含むものは拒否）。
fn is_safe_entry_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    !trimmed.is_empty()
        && trimmed
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// 検証済み ZIP から単一の対象エントリだけを `out_path` へ展開する（ブロッキング処理）。
///
/// すべてのエントリ名を先に検査し、危険な名前・シンボリックリンク・ディレクトリ・対象以外のファイル・
/// 対象の重複があれば展開前に拒否する。展開時は宣言サイズと実際の読み出しサイズの双方で上限を強制する。
/// 成功時は武装したままの [`TempFileGuard`] を返し、呼び出し元の破棄や失敗時にも `out_path` が残らないようにする。
fn extract_single_entry(
    zip_path: &Path,
    entry_name: &str,
    out_path: &Path,
    max_bytes: u64,
    cancel: &RunCancel,
) -> Result<TempFileGuard, ManagedInstallError> {
    check_cancel(cancel)?;
    let file = std::fs::File::open(zip_path).map_err(|e| io_error("アーカイブを開く", &e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ManagedInstallError::InvalidArchive(e.to_string()))?;
    let mut target: Option<usize> = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| ManagedInstallError::InvalidArchive(e.to_string()))?;
        let name = entry
            .name()
            .map_err(|e| ManagedInstallError::InvalidArchive(e.to_string()))?
            .into_owned();
        if !is_safe_entry_name(&name) || entry.enclosed_name().is_none() {
            return Err(ManagedInstallError::UnsafeArchiveEntry(name));
        }
        if entry.is_symlink() || entry.is_dir() || !entry.is_file() || name != entry_name {
            return Err(ManagedInstallError::UnexpectedArchiveEntry(name));
        }
        if target.replace(i).is_some() {
            return Err(ManagedInstallError::UnexpectedArchiveEntry(format!(
                "{name}（重複）"
            )));
        }
    }
    let index =
        target.ok_or_else(|| ManagedInstallError::MissingArchiveEntry(entry_name.to_string()))?;
    let mut entry = archive
        .by_index(index)
        .map_err(|e| ManagedInstallError::InvalidArchive(e.to_string()))?;
    if entry.size() > max_bytes {
        return Err(ManagedInstallError::ExtractedTooLarge { limit: max_bytes });
    }

    let mut guard = TempFileGuard::new(out_path.to_path_buf());
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out_path)
        .map_err(|e| {
            // create_new 失敗時は他者のファイルを消さない
            guard.disarm();
            io_error("展開先一時ファイルの作成", &e)
        })?;
    let result = (|| {
        let mut limited = (&mut entry).take(max_bytes.saturating_add(1));
        let mut buf = vec![0u8; 64 * 1024];
        let mut written: u64 = 0;
        loop {
            check_cancel(cancel)?;
            let n = limited
                .read(&mut buf)
                .map_err(|e| ManagedInstallError::InvalidArchive(e.to_string()))?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            if written > max_bytes {
                return Err(ManagedInstallError::ExtractedTooLarge { limit: max_bytes });
            }
            out.write_all(&buf[..n])
                .map_err(|e| io_error("展開先への書き込み", &e))?;
        }
        out.sync_all().map_err(|e| io_error("展開先の同期", &e))
    })();
    drop(out);
    result?;
    check_cancel(cancel)?;
    Ok(guard)
}

/// 置換失敗が実行中ロック・共有違反によるものか判定する。
fn is_busy_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    // Windows: ERROR_ACCESS_DENIED(5) / ERROR_SHARING_VIOLATION(32) / ERROR_LOCK_VIOLATION(33)
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// 検証済み一時ファイルを配置先へ置換配置する（ブロッキング処理）。
///
/// 同一ディレクトリ内の `rename` で置き換え、Windows では既存ファイルを置換する。
/// `rename` 直前にも中断判定を行い、キャンセル・破棄済みなら配置先を触れず一時ファイルを削除する。
/// 失敗時はガードの drop で一時ファイルを削除し、実行中ロック・共有違反なら
/// [`ManagedInstallError::ReplaceBusy`] を返す（既存の配置ファイルは変更しない）。
fn install_verified_file(
    mut temp: TempFileGuard,
    dest: &Path,
    cancel: &RunCancel,
) -> Result<(), ManagedInstallError> {
    check_cancel(cancel)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755))
            .map_err(|e| io_error("実行権限の付与", &e))?;
        check_cancel(cancel)?;
    }
    match std::fs::rename(temp.path(), dest) {
        Ok(()) => {
            temp.disarm();
            Ok(())
        }
        Err(e) if is_busy_error(&e) => Err(ManagedInstallError::ReplaceBusy {
            path: dest.display().to_string(),
        }),
        Err(e) => Err(io_error("配置先への置換", &e)),
    }
}

#[cfg(test)]
mod tests;
