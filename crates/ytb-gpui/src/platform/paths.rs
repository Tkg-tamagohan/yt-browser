//! Windows データパス解決（Tauri 版互換 + `YB_DATA_DIR` + `isolated_perf`）。

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use ytb_core::deps::managed::managed_bin_dir_from;

/// 既存インストールと互換性を保つアプリケーション識別子（データ・ログディレクトリ名に使用）。
/// C-04 整合チェックが本ファイル内のリテラルを参照するため定義を維持し、
/// `ytb_core::deps::managed::APP_IDENTIFIER` との一致を単体テストで固定する。
pub const APP_IDENTIFIER: &str = "io.github.tkg-tamagohan.yt-browser";

/// アプリが使用する各ディレクトリ群と隔離モード情報。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub socket_dir: PathBuf,
    pub thumb_cache_dir: PathBuf,
    /// アプリ管理バイナリ（`yt-dlp` / `deno`）の配置ディレクトリ。
    pub managed_bin_dir: PathBuf,
    /// `YB_PERF_LOG=1` かつ `YB_PERF_DATA_DIR` が指定された隔離ベンチマーク実行か。
    pub isolated_perf: bool,
    /// `YB_DATA_DIR` で開発用データディレクトリへ明示分離されているか。
    pub custom_data_dir: bool,
}

/// 現在の環境変数から `AppPaths` を解決する。
pub fn resolve_app_paths() -> Result<AppPaths, String> {
    resolve_app_paths_from(
        ytb_core::util::perf::enabled(),
        std::env::var_os("YB_PERF_DATA_DIR"),
        std::env::var_os("YB_DATA_DIR"),
        std::env::var_os("APPDATA"),
        std::env::var_os("LOCALAPPDATA"),
    )
}

fn absolutize_env_dir(raw: Option<&OsStr>, name: &str) -> Result<Option<PathBuf>, String> {
    let Some(val) = raw.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    std::path::absolute(val)
        .map(Some)
        .map_err(|e| format!("{name} の絶対パス化に失敗しました: {e}"))
}

/// テスト可能な純粋パス解決ロジック。
pub fn resolve_app_paths_from(
    perf_enabled: bool,
    perf_data_dir: Option<OsString>,
    yb_data_dir: Option<OsString>,
    appdata: Option<OsString>,
    local_appdata: Option<OsString>,
) -> Result<AppPaths, String> {
    let config_dir = appdata.filter(|v| !v.is_empty()).map(PathBuf::from);
    let local_dir = local_appdata
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    if perf_enabled {
        if let Some(perf_dir) = absolutize_env_dir(perf_data_dir.as_deref(), "YB_PERF_DATA_DIR")? {
            let log_dir = perf_dir.join("logs");
            let socket_dir = perf_dir.join("run");
            let thumb_cache_dir = perf_dir.join("cache").join("thumbs");
            let managed_bin_dir = managed_bin_dir_from(
                perf_enabled,
                Some(perf_dir.as_os_str()),
                None,
                local_appdata.as_deref(),
                &perf_dir,
            );
            return Ok(AppPaths {
                data_dir: perf_dir,
                log_dir,
                config_dir,
                socket_dir,
                thumb_cache_dir,
                managed_bin_dir,
                isolated_perf: true,
                custom_data_dir: false,
            });
        }
    }

    if let Some(custom_dir) = absolutize_env_dir(yb_data_dir.as_deref(), "YB_DATA_DIR")? {
        let log_dir = custom_dir.join("logs");
        let socket_dir = custom_dir.join("run");
        let thumb_cache_dir = custom_dir.join("cache").join("thumbs");
        let managed_bin_dir = managed_bin_dir_from(
            false,
            None,
            Some(custom_dir.as_os_str()),
            local_appdata.as_deref(),
            &custom_dir,
        );
        return Ok(AppPaths {
            data_dir: custom_dir,
            log_dir,
            config_dir,
            socket_dir,
            thumb_cache_dir,
            managed_bin_dir,
            isolated_perf: false,
            custom_data_dir: true,
        });
    }

    let base_appdata = config_dir.clone().ok_or_else(|| {
        "APPDATA 環境変数が未設定のためデータディレクトリを解決できません".to_string()
    })?;
    let data_dir = base_appdata.join(APP_IDENTIFIER);
    let local_app_dir = local_dir
        .map(|d| d.join(APP_IDENTIFIER))
        .unwrap_or_else(|| data_dir.clone());
    let log_dir = local_app_dir.join("logs");
    let thumb_cache_dir = local_app_dir.join("cache").join("thumbs");
    let socket_dir = data_dir.join("run");
    let managed_bin_dir = managed_bin_dir_from(
        perf_enabled,
        perf_data_dir.as_deref(),
        yb_data_dir.as_deref(),
        local_appdata.as_deref(),
        &data_dir,
    );

    Ok(AppPaths {
        data_dir,
        log_dir,
        config_dir: Some(base_appdata),
        socket_dir,
        thumb_cache_dir,
        managed_bin_dir,
        isolated_perf: false,
        custom_data_dir: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_identifier_matches_core_constant() {
        assert_eq!(APP_IDENTIFIER, ytb_core::deps::managed::APP_IDENTIFIER);
    }

    #[test]
    fn default_paths_match_tauri_layout() {
        let paths = resolve_app_paths_from(
            false,
            None,
            None,
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            Some(OsString::from(r"C:\Users\dev\AppData\Local")),
        )
        .unwrap();
        assert_eq!(
            paths.data_dir,
            PathBuf::from(r"C:\Users\dev\AppData\Roaming\io.github.tkg-tamagohan.yt-browser")
        );
        assert_eq!(
            paths.log_dir,
            PathBuf::from(r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\logs")
        );
        assert_eq!(
            paths.thumb_cache_dir,
            PathBuf::from(
                r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\cache\thumbs"
            )
        );
        assert_eq!(
            paths.managed_bin_dir,
            PathBuf::from(r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin")
        );
        assert_eq!(
            paths.config_dir,
            Some(PathBuf::from(r"C:\Users\dev\AppData\Roaming"))
        );
        assert!(!paths.isolated_perf);
        assert!(!paths.custom_data_dir);

        let without_local = resolve_app_paths_from(
            false,
            None,
            None,
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            None,
        )
        .unwrap();
        assert_eq!(
            without_local.thumb_cache_dir,
            PathBuf::from(
                r"C:\Users\dev\AppData\Roaming\io.github.tkg-tamagohan.yt-browser\cache\thumbs"
            )
        );
        assert_eq!(
            without_local.managed_bin_dir,
            PathBuf::from(r"C:\Users\dev\AppData\Roaming\io.github.tkg-tamagohan.yt-browser\bin")
        );
    }

    #[test]
    fn yb_data_dir_isolates_dev_db_and_logs() {
        let paths = resolve_app_paths_from(
            false,
            None,
            Some(OsString::from(r"C:\tmp\ytb-dev")),
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            Some(OsString::from(r"C:\Users\dev\AppData\Local")),
        )
        .unwrap();
        assert_eq!(paths.data_dir, PathBuf::from(r"C:\tmp\ytb-dev"));
        assert_eq!(paths.log_dir, PathBuf::from(r"C:\tmp\ytb-dev\logs"));
        assert_eq!(
            paths.thumb_cache_dir,
            PathBuf::from(r"C:\tmp\ytb-dev\cache\thumbs")
        );
        assert_eq!(paths.managed_bin_dir, PathBuf::from(r"C:\tmp\ytb-dev\bin"));
        assert!(!paths.isolated_perf);
        assert!(paths.custom_data_dir);
    }

    #[test]
    fn isolated_perf_takes_precedence_only_when_perf_enabled() {
        let disabled = resolve_app_paths_from(
            false,
            Some(OsString::from(r"C:\tmp\perf")),
            Some(OsString::from(r"C:\tmp\dev")),
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            None,
        )
        .unwrap();
        assert!(!disabled.isolated_perf);
        assert_eq!(disabled.data_dir, PathBuf::from(r"C:\tmp\dev"));
        assert_eq!(disabled.managed_bin_dir, PathBuf::from(r"C:\tmp\dev\bin"));

        let enabled = resolve_app_paths_from(
            true,
            Some(OsString::from(r"C:\tmp\perf")),
            Some(OsString::from(r"C:\tmp\dev")),
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            None,
        )
        .unwrap();
        assert!(enabled.isolated_perf);
        assert_eq!(enabled.data_dir, PathBuf::from(r"C:\tmp\perf"));
        assert_eq!(enabled.log_dir, PathBuf::from(r"C:\tmp\perf\logs"));
        assert_eq!(
            enabled.thumb_cache_dir,
            PathBuf::from(r"C:\tmp\perf\cache\thumbs")
        );
        assert_eq!(enabled.managed_bin_dir, PathBuf::from(r"C:\tmp\perf\bin"));
    }

    #[test]
    fn relative_env_dirs_are_absolutized() {
        let rel_dev = PathBuf::from("nonexistent_rel_dev").join("sub");
        let expected_dev = std::path::absolute(&rel_dev).unwrap();
        let dev_paths = resolve_app_paths_from(
            false,
            None,
            Some(rel_dev.into_os_string()),
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            Some(OsString::from(r"C:\Users\dev\AppData\Local")),
        )
        .unwrap();
        assert!(dev_paths.data_dir.is_absolute());
        assert!(dev_paths.managed_bin_dir.is_absolute());
        assert_eq!(dev_paths.data_dir, expected_dev);
        assert_eq!(dev_paths.log_dir, expected_dev.join("logs"));
        assert_eq!(dev_paths.socket_dir, expected_dev.join("run"));
        assert_eq!(
            dev_paths.thumb_cache_dir,
            expected_dev.join("cache").join("thumbs")
        );
        assert_eq!(dev_paths.managed_bin_dir, expected_dev.join("bin"));

        let rel_perf = PathBuf::from("nonexistent_rel_perf").join("run1");
        let expected_perf = std::path::absolute(&rel_perf).unwrap();
        let perf_paths = resolve_app_paths_from(
            true,
            Some(rel_perf.into_os_string()),
            Some(OsString::from("relative_ignored_dev")),
            Some(OsString::from(r"C:\Users\dev\AppData\Roaming")),
            None,
        )
        .unwrap();
        assert!(perf_paths.isolated_perf);
        assert!(perf_paths.data_dir.is_absolute());
        assert!(perf_paths.managed_bin_dir.is_absolute());
        assert_eq!(perf_paths.data_dir, expected_perf);
        assert_eq!(perf_paths.managed_bin_dir, expected_perf.join("bin"));
    }
}
