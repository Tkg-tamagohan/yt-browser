//! yt-dlp・deno 実行ファイルの探索と、yt-dlp へ JS ランタイム（deno）を伝える引数の構築（Issue #513）。
//!
//! 本モジュールは `yt` ドメイン内の下位部品として、親モジュール（`yt/mod.rs`）を一切参照しない。
//! `deps` から `yt` への一方向依存（C-07）を保つため、管理ディレクトリの解決や取得処理は
//! `deps::managed` 側に置き、ここでは「与えられたディレクトリ・設定値・PATH からの探索」と
//! 「引数文字列の構築」だけを純粋関数として提供する。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// 設定キー: deno のパスをユーザーが明示する場合の上書き設定（Issue #513）。
/// 空・空白のみは未設定として扱い、管理ディレクトリ → PATH の順へ進む。
pub const SETTING_DENO_PATH: &str = "deno.path";

/// yt-dlp の実行ファイル基底名。
pub const YTDLP_PROGRAM: &str = "yt-dlp";
/// deno の実行ファイル基底名。
pub const DENO_PROGRAM: &str = "deno";

/// 現在の OS での実行ファイル名（Windows は `.exe` を付ける）を返す。
pub fn executable_file_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

/// deno の解決元（Issue #513: `deno.path` → 管理ディレクトリ → PATH）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenoSource {
    /// 設定 `deno.path` の明示指定。
    Setting,
    /// アプリ管理ディレクトリ（`bin/deno(.exe)`）。
    Managed,
    /// PATH 上の deno。
    Path,
}

/// 解決済み deno の所在と解決元。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedDeno {
    pub path: PathBuf,
    pub source: DenoSource,
}

impl ResolvedDeno {
    /// yt-dlp へ `--js-runtimes deno:<path>` で明示伝達すべき絶対パスを返す。
    ///
    /// PATH 由来の deno は yt-dlp 自身の既定探索（`--js-runtimes` 既定値 `deno`）で見つかるため
    /// 明示伝達せず、`--js-runtimes` 未対応の旧版 yt-dlp でも従来どおり動作させる。
    /// 設定由来でも相対パスやコマンド名だけの指定は yt-dlp 側の探索に委ねる。
    pub fn explicit_runtime_path(&self) -> Option<&Path> {
        match self.source {
            DenoSource::Setting | DenoSource::Managed if self.path.is_absolute() => {
                Some(self.path.as_path())
            }
            _ => None,
        }
    }
}

/// deno を「設定 → 管理ディレクトリ → PATH」の順で解決する純粋関数（子プロセスは起動しない）。
///
/// - `setting`: 設定 `deno.path` の生値。前後空白を除いて空なら未設定。
///   設定値は存在確認をせずそのまま採用する（`ytdlp.path` と同じく明示指定を優先する）。
/// - `managed_bin_dir`: アプリ管理ディレクトリ。`bin/deno(.exe)` が実行可能なら採用する。
/// - `path_env` / `pathext_env` / `cwd`: PATH 走査に使う環境（`resolve_program_in_path` と同じ規則）。
pub fn resolve_deno_from(
    setting: Option<&str>,
    managed_bin_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    cwd: Option<&Path>,
) -> Option<ResolvedDeno> {
    if let Some(explicit) = setting.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ResolvedDeno {
            path: PathBuf::from(explicit),
            source: DenoSource::Setting,
        });
    }
    if let Some(path) = managed_bin_dir.and_then(|dir| managed_executable(dir, DENO_PROGRAM)) {
        return Some(ResolvedDeno {
            path,
            source: DenoSource::Managed,
        });
    }
    resolve_program_in_path(DENO_PROGRAM, path_env, pathext_env, cwd).map(|path| ResolvedDeno {
        path,
        source: DenoSource::Path,
    })
}

/// 管理ディレクトリ直下の実行ファイル（`<dir>/<base>(.exe)`）が実行可能なら、そのパスを返す。
pub fn managed_executable(dir: &Path, base: &str) -> Option<PathBuf> {
    let candidate = dir.join(executable_file_name(base));
    is_executable_file(&candidate).then_some(candidate)
}

/// yt-dlp の `--js-runtimes` に渡す値 `deno:<絶対パス>` を構築する。
///
/// 絶対パスでない・制御文字や二重引用符を含むパスは None とし、引数を付けない
/// （yt-dlp 既定の PATH 探索へ委ねる）。yt-dlp は値を最初の `:` で分割するため、
/// ドライブレターのコロンを含む Windows パスもそのまま渡せる。
pub fn js_runtime_arg(deno: Option<&Path>) -> Option<String> {
    let path = deno?;
    if !path.is_absolute() {
        return None;
    }
    let text = path.to_str()?;
    if text.is_empty() || text.chars().any(|c| c.is_control() || c == '"') {
        return None;
    }
    Some(format!("deno:{text}"))
}

/// yt-dlp 起動引数へ追加する `--js-runtimes deno:<絶対パス>` の組。
/// 伝達不要（None・不正パス）なら空列を返し、既存の引数構成へそのまま併合できる。
pub fn js_runtime_args(deno: Option<&Path>) -> Vec<String> {
    match js_runtime_arg(deno) {
        Some(arg) => vec!["--js-runtimes".to_string(), arg],
        None => Vec::new(),
    }
}

/// mpv / ytb-player の `--ytdl-raw-options` へ並べる `js-runtimes="deno:<絶対パス>"` 要素を構築する。
///
/// 値は二重引用符で囲み、カンマ・空白・バックスラッシュ・コロンを含む Windows パスを
/// mpv のキー値リスト解析（引用符内は終端の引用符まで生の文字列）と ytb-player の
/// `expand_ytdl_raw_options` の双方で 1 要素として往復できる形にする。
/// 二重引用符を含むパスは安全に囲めないため `js_runtime_arg` の段階で None になる。
pub fn js_runtime_raw_option(deno: Option<&Path>) -> Option<String> {
    js_runtime_arg(deno).map(|arg| format!("js-runtimes=\"{arg}\""))
}

/// PATH 環境変数をファイルシステム走査して `base` 実行ファイルのフルパスを解決する。
/// 空の PATH 要素は CWE-427 防止のためスキップし、相対要素は `cwd` 基準で解決する。
pub(crate) fn resolve_program_in_path(
    base: &str,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let paths = path_env?;
    let candidates = program_candidate_names(base, pathext_env);
    for dir in std::env::split_paths(paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let base_dir = if dir.is_relative() {
            match cwd {
                Some(cwd_dir) => cwd_dir.join(&dir),
                None => dir,
            }
        } else {
            dir
        };
        for name in &candidates {
            let candidate = base_dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn program_candidate_names(base: &str, pathext_env: Option<&OsStr>) -> Vec<String> {
    #[cfg(windows)]
    {
        let raw = pathext_env
            .and_then(|v| v.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(".EXE;.CMD;.BAT");
        let mut names = Vec::new();
        for ext in raw.split(';') {
            let ext = ext.trim();
            if ext.is_empty() {
                continue;
            }
            let normalized = if ext.starts_with('.') {
                ext.to_ascii_lowercase()
            } else {
                format!(".{}", ext.to_ascii_lowercase())
            };
            if !matches!(normalized.as_str(), ".exe" | ".cmd" | ".bat" | ".com") {
                continue;
            }
            let name = format!("{base}{normalized}");
            if !names.contains(&name) {
                names.push(name);
            }
        }
        for ext in [".exe", ".cmd", ".bat"] {
            let fallback = format!("{base}{ext}");
            if !names.contains(&fallback) {
                names.push(fallback);
            }
        }
        names
    }
    #[cfg(not(windows))]
    {
        let _ = pathext_env;
        vec![base.to_string()]
    }
}

/// 通常ファイルかつ（Unix では）実行権限を持つかを判定する。
pub(crate) fn is_executable_file(path: &Path) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn create_dummy_executable(dir: &Path, base: &str) -> PathBuf {
        let path = dir.join(executable_file_name(base));
        std::fs::write(&path, b"dummy").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    /// DB-JR-01: deno の解決順は「設定 `deno.path` → 管理ディレクトリ → PATH」とし、
    /// 空白のみの設定は未設定として次段へ進む（Issue #513）。
    #[test]
    fn resolve_deno_from_follows_setting_managed_path_order() {
        let managed = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let managed_bin = create_dummy_executable(managed.path(), DENO_PROGRAM);
        let path_bin = create_dummy_executable(on_path.path(), DENO_PROGRAM);
        let path_env = std::ffi::OsString::from(on_path.path());
        let pathext = std::ffi::OsString::from(".EXE;.CMD;.BAT");

        // 1. 設定が最優先（存在確認はせずそのまま採用）
        let r = resolve_deno_from(
            Some("  C:\\custom dir\\deno.exe  "),
            Some(managed.path()),
            Some(&path_env),
            Some(&pathext),
            None,
        )
        .unwrap();
        assert_eq!(r.source, DenoSource::Setting);
        assert_eq!(r.path, PathBuf::from("C:\\custom dir\\deno.exe"));

        // 2. 設定が空白のみなら管理ディレクトリ
        let r = resolve_deno_from(
            Some("   "),
            Some(managed.path()),
            Some(&path_env),
            Some(&pathext),
            None,
        )
        .unwrap();
        assert_eq!(r.source, DenoSource::Managed);
        assert_eq!(r.path, managed_bin);

        // 3. 管理ディレクトリに無ければ PATH
        let empty = tempfile::tempdir().unwrap();
        let r = resolve_deno_from(
            None,
            Some(empty.path()),
            Some(&path_env),
            Some(&pathext),
            None,
        )
        .unwrap();
        assert_eq!(r.source, DenoSource::Path);
        assert_eq!(r.path, path_bin);

        // 4. どこにも無ければ None
        assert_eq!(
            resolve_deno_from(None, Some(empty.path()), None, Some(&pathext), None),
            None
        );
    }

    /// DB-JR-02: `--js-runtimes` へ明示伝達するのは設定・管理ディレクトリ由来の絶対パスだけとし、
    /// PATH 由来や相対指定は yt-dlp の既定探索へ委ねる（Issue #513）。
    #[test]
    fn explicit_runtime_path_only_for_absolute_setting_or_managed() {
        let abs = std::env::temp_dir()
            .join("deno-test-bin")
            .join(executable_file_name("deno"));
        for (source, expect) in [
            (DenoSource::Setting, true),
            (DenoSource::Managed, true),
            (DenoSource::Path, false),
        ] {
            let r = ResolvedDeno {
                path: abs.clone(),
                source,
            };
            assert_eq!(r.explicit_runtime_path().is_some(), expect, "{source:?}");
        }
        let relative = ResolvedDeno {
            path: PathBuf::from("deno"),
            source: DenoSource::Setting,
        };
        assert_eq!(relative.explicit_runtime_path(), None);
    }

    #[cfg(windows)]
    /// DB-JR-03: 空白・カンマ・バックスラッシュ・コロンを含む Windows パスの `--js-runtimes` 引数構築と、
    /// 相対パス・制御文字・二重引用符を含むパスの拒否（Issue #513）。
    #[test]
    fn js_runtime_args_quote_windows_paths() {
        let path = Path::new(r"C:\Program Files\a,b;c\deno dir\deno.exe");
        assert_eq!(
            js_runtime_args(Some(path)),
            vec![
                "--js-runtimes".to_string(),
                r"deno:C:\Program Files\a,b;c\deno dir\deno.exe".to_string()
            ]
        );
        assert_eq!(
            js_runtime_raw_option(Some(path)).as_deref(),
            Some(r#"js-runtimes="deno:C:\Program Files\a,b;c\deno dir\deno.exe""#)
        );
        // UNC パスも先頭の二重バックスラッシュを保つ
        assert_eq!(
            js_runtime_arg(Some(Path::new(r"\\server\share\deno.exe"))).as_deref(),
            Some(r"deno:\\server\share\deno.exe")
        );
        assert!(js_runtime_args(None).is_empty());
        assert!(js_runtime_args(Some(Path::new(r"deno.exe"))).is_empty());
        assert!(js_runtime_args(Some(Path::new("C:\\a\"b\\deno.exe"))).is_empty());
        assert!(js_runtime_args(Some(Path::new("C:\\a\nb\\deno.exe"))).is_empty());
        assert_eq!(
            js_runtime_raw_option(Some(Path::new("relative\\deno.exe"))),
            None
        );
    }

    #[cfg(not(windows))]
    /// DB-JR-04: 非 Windows でも絶対パスだけを `deno:<path>` として伝達し、
    /// 相対パス・二重引用符・制御文字を含むパスは拒否する（Issue #513）。
    #[test]
    fn js_runtime_args_quote_unix_paths() {
        let path = Path::new("/opt/deno dir/a,b:c/deno");
        assert_eq!(
            js_runtime_args(Some(path)),
            vec![
                "--js-runtimes".to_string(),
                "deno:/opt/deno dir/a,b:c/deno".to_string()
            ]
        );
        assert_eq!(
            js_runtime_raw_option(Some(path)).as_deref(),
            Some("js-runtimes=\"deno:/opt/deno dir/a,b:c/deno\"")
        );
        assert!(js_runtime_args(Some(Path::new("deno"))).is_empty());
        assert!(js_runtime_args(Some(Path::new("/opt/a\"b/deno"))).is_empty());
        assert!(js_runtime_args(Some(Path::new("/opt/a\nb/deno"))).is_empty());
    }
}
