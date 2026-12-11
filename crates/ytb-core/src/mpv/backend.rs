//! 再生バックエンド設定（`player.backend`）と `ytb-player` バイナリ解決。
//!
//! 初期既定値は `"ytb-player"`（未設定・空・不正値も `"ytb-player"` へフォールバック、
//! `"mpv"` は設定で選択可能を維持）。
//! `"ytb-player"` 選択時は暗黙の `mpv` フォールバックを行わず、未検出・起動失敗時に
//! `MpvError::BackendNotFound` / `BackendSpawn` / `BackendSocketTimeout` で停止する。

use super::MpvError;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

/// 設定キー: 再生バックエンド（`"ytb-player"` 既定 / `"mpv"`）。
pub const SETTING_PLAYER_BACKEND: &str = "player.backend";

/// `ytb-player` バイナリの明示上書き環境変数。
/// 非空指定時に未存在・ディレクトリ・実行不可であれば即座にエラーとし、
/// 他候補（同階層・target・PATH）へフォールバックしない。
pub const ENV_YTB_PLAYER_PATH: &str = "YTB_PLAYER_PATH";

#[cfg(windows)]
const YTB_PLAYER_BIN: &str = "ytb-player.exe";
#[cfg(not(windows))]
const YTB_PLAYER_BIN: &str = "ytb-player";

/// 再生ワーカーのバックエンド種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayerBackend {
    Mpv,
    #[default]
    YtbPlayer,
}

impl PlayerBackend {
    /// 設定保存値としての正規文字列表現。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::YtbPlayer => "ytb-player",
        }
    }

    /// 診断ログのファイル名プレフィックス（`mpv-` / `ytb-player-`）。
    pub(crate) fn log_prefix(self) -> &'static str {
        match self {
            Self::Mpv => "mpv-",
            Self::YtbPlayer => "ytb-player-",
        }
    }
}

impl fmt::Display for PlayerBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `player.backend` の受理値判定（設定保存・インポート検証用）。
pub fn is_valid_player_backend(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.eq_ignore_ascii_case("mpv") || trimmed.eq_ignore_ascii_case("ytb-player")
}

/// `player.backend` の保存値を解釈する。
/// 未設定・空・不正値は初期既定の `PlayerBackend::YtbPlayer` へフォールバックする。
pub fn player_backend(value: Option<String>) -> PlayerBackend {
    match value.as_deref().map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("mpv") => PlayerBackend::Mpv,
        _ => PlayerBackend::YtbPlayer,
    }
}

/// 選択されたバックエンドの実行ファイルパスを解決する。
/// `Mpv` は従来の `"mpv"`（PATH 解決）、`YtbPlayer` は規定の解決順で探索し、
/// 未検出時は `mpv` へフォールバックせず `MpvError::BackendNotFound` を返す。
pub fn resolve_worker_program(backend: PlayerBackend) -> Result<PathBuf, MpvError> {
    match backend {
        PlayerBackend::Mpv => Ok(PathBuf::from("mpv")),
        PlayerBackend::YtbPlayer => resolve_ytb_player_path(),
    }
}

/// `ytb-player` バイナリを規定順で解決する:
/// 1. `YTB_PLAYER_PATH`（非空指定時に不正なら即エラー）
/// 2. `current_exe()` と同階層の `ytb-player[.exe]`
/// 3. `#[cfg(debug_assertions)]` 限定で `target/release/ytb-player[.exe]` → `target/debug/ytb-player[.exe]`
/// 4. `PATH` 上の `ytb-player[.exe]`
pub fn resolve_ytb_player_path() -> Result<PathBuf, MpvError> {
    let env_override = std::env::var_os(ENV_YTB_PLAYER_PATH);
    let current_exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    let path_env = std::env::var_os("PATH");
    resolve_ytb_player_path_with(
        env_override.as_deref(),
        current_exe.as_deref(),
        cwd.as_deref(),
        path_env.as_deref(),
        cfg!(debug_assertions),
    )
}

/// `OsStr` の前後 ASCII 空白を除き、非空なら `PathBuf` として返す。
/// 非 UTF-8 の `OsStr` は空でない限りそのまま `PathBuf` として保持し、
/// `YTB_PLAYER_PATH` 指定時に `None` へ落としてフォールバックしないようにする。
fn non_empty_env_path(raw: &OsStr) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    match raw.to_str() {
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        }
        None => Some(PathBuf::from(raw)),
    }
}

/// 相対パスを `cwd` 基準で解決し、`Command::new` が単一要素名を `PATH` 探索として
/// 誤解釈するのを防ぐ。`cwd` が `None` で単一要素名の場合は `./<name>` とする。
fn anchor_relative_path(path: PathBuf, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    if let Some(cwd_dir) = cwd {
        cwd_dir.join(path)
    } else if path.components().count() == 1 {
        Path::new(".").join(path)
    } else {
        path
    }
}

/// テスト用に環境依存値を差し替え可能な `ytb-player` パス解決本体。
pub(crate) fn resolve_ytb_player_path_with(
    env_override: Option<&OsStr>,
    current_exe: Option<&Path>,
    cwd: Option<&Path>,
    path_env: Option<&OsStr>,
    allow_dev_target: bool,
) -> Result<PathBuf, MpvError> {
    // 1. YTB_PLAYER_PATH（明示指定時はフォールバック禁止）
    if let Some(raw_path) = env_override.and_then(non_empty_env_path) {
        let candidate = anchor_relative_path(raw_path, cwd);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        return Err(MpvError::BackendNotFound {
            backend: PlayerBackend::YtbPlayer,
            detail: format!(
                "{ENV_YTB_PLAYER_PATH} に指定された実行ファイルが見つからないか実行できません: {}",
                candidate.display()
            ),
        });
    }

    // 2. current_exe() と同階層
    if let Some(exe_dir) = current_exe.and_then(Path::parent) {
        let sibling = exe_dir.join(YTB_PLAYER_BIN);
        if is_executable_file(&sibling) {
            return Ok(sibling);
        }
    }

    // 3. debug_assertions 限定: target/release → target/debug
    if allow_dev_target {
        for target_dir in dev_target_dirs(current_exe, cwd) {
            for profile in ["release", "debug"] {
                let candidate = target_dir.join(profile).join(YTB_PLAYER_BIN);
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    // 4. PATH（空要素は CWE-427 防止のためスキップし、相対要素は cwd 基準で解決する）
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let base = if dir.is_relative() {
                match cwd {
                    Some(cwd_dir) => cwd_dir.join(&dir),
                    None => dir,
                }
            } else {
                dir
            };
            let candidate = base.join(YTB_PLAYER_BIN);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(MpvError::BackendNotFound {
        backend: PlayerBackend::YtbPlayer,
        detail: format!(
            "{YTB_PLAYER_BIN} が見つかりませんでした（{ENV_YTB_PLAYER_PATH}・アプリ同階層・PATH を確認してください）"
        ),
    })
}

/// 開発ビルド向けの `target` ディレクトリ候補を列挙する。
/// `current_exe` の祖先に `target` があればそれを優先し、次に `cwd/target` を試す。
fn dev_target_dirs(current_exe: Option<&Path>, cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(exe) = current_exe {
        for anc in exe.ancestors().skip(1) {
            if anc.file_name().and_then(OsStr::to_str) == Some("target") {
                dirs.push(anc.to_path_buf());
                break;
            }
        }
    }
    if let Some(cwd_dir) = cwd {
        let cwd_target = cwd_dir.join("target");
        if !dirs.iter().any(|d| d == &cwd_target) {
            dirs.push(cwd_target);
        }
    }
    dirs
}

/// 実行可能な通常ファイルであるかを確認する（ディレクトリや非存在は false）。
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// バックエンド種別に応じた起動失敗エラーを生成する。
/// `Mpv` は既存エラー型互換のため `MpvError::Spawn` を維持する。
pub(crate) fn spawn_error_for(backend: PlayerBackend, source: std::io::Error) -> MpvError {
    match backend {
        PlayerBackend::Mpv => MpvError::Spawn(source),
        PlayerBackend::YtbPlayer => MpvError::BackendSpawn { backend, source },
    }
}

/// バックエンド種別に応じたソケット待機タイムアウトエラーを生成する。
/// `Mpv` は既存エラー型互換のため `MpvError::SocketTimeout` を維持する。
pub(crate) fn socket_timeout_error_for(backend: PlayerBackend) -> MpvError {
    match backend {
        PlayerBackend::Mpv => MpvError::SocketTimeout,
        PlayerBackend::YtbPlayer => MpvError::BackendSocketTimeout { backend },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_stub_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn player_backend_defaults_and_parses() {
        assert_eq!(PlayerBackend::default(), PlayerBackend::YtbPlayer);
        assert_eq!(player_backend(None), PlayerBackend::YtbPlayer);
        assert_eq!(
            player_backend(Some(String::new())),
            PlayerBackend::YtbPlayer
        );
        assert_eq!(player_backend(Some("mpv".into())), PlayerBackend::Mpv);
        assert_eq!(player_backend(Some(" MPV ".into())), PlayerBackend::Mpv);
        assert_eq!(
            player_backend(Some("ytb-player".into())),
            PlayerBackend::YtbPlayer
        );
        assert_eq!(
            player_backend(Some(" YTB-PLAYER ".into())),
            PlayerBackend::YtbPlayer
        );
        assert_eq!(
            player_backend(Some("unknown".into())),
            PlayerBackend::YtbPlayer
        );
        assert!(is_valid_player_backend("mpv"));
        assert!(is_valid_player_backend("ytb-player"));
        assert!(!is_valid_player_backend("vlc"));
    }

    #[test]
    fn env_override_takes_priority_and_never_falls_back_on_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let env_bin = dir.path().join("custom").join(YTB_PLAYER_BIN);
        let sibling_dir = dir.path().join("app");
        let sibling_bin = sibling_dir.join(YTB_PLAYER_BIN);
        let fake_exe = sibling_dir.join("ytb-gpui.exe");
        create_stub_executable(&env_bin);
        create_stub_executable(&sibling_bin);

        // 1. 有効な YTB_PLAYER_PATH は同階層より優先される
        let resolved = resolve_ytb_player_path_with(
            Some(env_bin.as_os_str()),
            Some(&fake_exe),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(resolved, env_bin);

        // 2. 存在しない YTB_PLAYER_PATH は同階層が存在してもフォールバックせず即エラー
        let missing = dir.path().join("missing-ytb-player");
        let err = resolve_ytb_player_path_with(
            Some(missing.as_os_str()),
            Some(&fake_exe),
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            MpvError::BackendNotFound {
                backend: PlayerBackend::YtbPlayer,
                ..
            }
        ));

        // 3. ディレクトリ指定の YTB_PLAYER_PATH も即エラー（フォールバックしない）
        let err_dir = resolve_ytb_player_path_with(
            Some(sibling_dir.as_os_str()),
            Some(&fake_exe),
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err_dir,
            MpvError::BackendNotFound {
                backend: PlayerBackend::YtbPlayer,
                ..
            }
        ));
    }

    #[test]
    fn relative_env_override_and_empty_path_entries_and_non_utf8_override() {
        let dir = tempfile::tempdir().unwrap();
        let cwd_bin = dir.path().join(YTB_PLAYER_BIN);
        create_stub_executable(&cwd_bin);

        // 単一要素の相対 YTB_PLAYER_PATH は cwd 基準で解決され、ディレクトリ要素付きパスを返す
        let resolved = resolve_ytb_player_path_with(
            Some(OsStr::new(YTB_PLAYER_BIN)),
            None,
            Some(dir.path()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(resolved, cwd_bin);

        // PATH の空要素（""）は CWD 拾い上げ（CWE-427）を避けてスキップされる
        let path_with_empty = std::env::join_paths([Path::new(""), Path::new("")]).unwrap();
        let err = resolve_ytb_player_path_with(
            None,
            None,
            Some(dir.path()),
            Some(path_with_empty.as_os_str()),
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            MpvError::BackendNotFound {
                backend: PlayerBackend::YtbPlayer,
                ..
            }
        ));

        // 非 UTF-8 の YTB_PLAYER_PATH も None に潰さず即エラーで停止する
        #[cfg(windows)]
        let bad_os = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xD800])
        };
        #[cfg(unix)]
        let bad_os = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xFF])
        };
        let sibling_dir = dir.path().join("app");
        let sibling_bin = sibling_dir.join(YTB_PLAYER_BIN);
        create_stub_executable(&sibling_bin);
        let fake_exe = sibling_dir.join("ytb-gpui");
        let err_non_utf8 = resolve_ytb_player_path_with(
            Some(bad_os.as_os_str()),
            Some(&fake_exe),
            Some(dir.path()),
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err_non_utf8,
            MpvError::BackendNotFound {
                backend: PlayerBackend::YtbPlayer,
                ..
            }
        ));
    }

    #[test]
    fn resolution_order_sibling_then_dev_target_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("bin");
        let fake_exe = app_dir.join("ytb-gpui");
        let target_release = dir
            .path()
            .join("target")
            .join("release")
            .join(YTB_PLAYER_BIN);
        let target_debug = dir.path().join("target").join("debug").join(YTB_PLAYER_BIN);
        let path_dir = dir.path().join("path_bin");
        let path_bin = path_dir.join(YTB_PLAYER_BIN);

        create_stub_executable(&path_bin);
        let path_env = std::env::join_paths([&path_dir]).unwrap();

        // PATH のみ存在
        let r = resolve_ytb_player_path_with(
            Some(OsStr::new("   ")),
            Some(&fake_exe),
            Some(dir.path()),
            Some(path_env.as_os_str()),
            true,
        )
        .unwrap();
        assert_eq!(r, path_bin);

        // target/debug 追加 → allow_dev_target=true なら PATH より優先、false なら PATH
        create_stub_executable(&target_debug);
        let r = resolve_ytb_player_path_with(
            None,
            Some(&fake_exe),
            Some(dir.path()),
            Some(path_env.as_os_str()),
            true,
        )
        .unwrap();
        assert_eq!(r, target_debug);
        let r_rel = resolve_ytb_player_path_with(
            None,
            Some(&fake_exe),
            Some(dir.path()),
            Some(path_env.as_os_str()),
            false,
        )
        .unwrap();
        assert_eq!(r_rel, path_bin);

        // target/release 追加 → target/debug より優先
        create_stub_executable(&target_release);
        let r = resolve_ytb_player_path_with(
            None,
            Some(&fake_exe),
            Some(dir.path()),
            Some(path_env.as_os_str()),
            true,
        )
        .unwrap();
        assert_eq!(r, target_release);

        // 同階層追加 → target/release より優先
        let sibling_bin = app_dir.join(YTB_PLAYER_BIN);
        create_stub_executable(&sibling_bin);
        let r = resolve_ytb_player_path_with(
            None,
            Some(&fake_exe),
            Some(dir.path()),
            Some(path_env.as_os_str()),
            true,
        )
        .unwrap();
        assert_eq!(r, sibling_bin);
    }

    #[test]
    fn missing_everywhere_returns_backend_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let fake_exe = dir.path().join("bin").join("ytb-gpui");
        let err = resolve_ytb_player_path_with(None, Some(&fake_exe), Some(dir.path()), None, true)
            .unwrap_err();
        assert!(matches!(
            err,
            MpvError::BackendNotFound {
                backend: PlayerBackend::YtbPlayer,
                ..
            }
        ));
    }
}
