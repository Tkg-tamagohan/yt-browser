//! Windows データパス解決（Tauri 版互換 + `YB_DATA_DIR` + `isolated_perf`）。

use std::ffi::OsString;
use std::path::PathBuf;

/// 既存インストールと互換性を保つアプリケーション識別子（データ・ログディレクトリ名に使用）。
pub const APP_IDENTIFIER: &str = "io.github.tkg-tamagohan.yt-browser";

/// アプリが使用する各ディレクトリ群と隔離モード情報。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub socket_dir: PathBuf,
    pub thumb_cache_dir: PathBuf,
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

/// テスト可能な純粋パス解決ロジック。
pub fn resolve_app_paths_from(
    perf_enabled: bool,
    perf_data_dir: Option<OsString>,
    yb_data_dir: Option<OsString>,
    appdata: Option<OsString>,
    local_appdata: Option<OsString>,
) -> Result<AppPaths, String> {
    let config_dir = appdata.filter(|v| !v.is_empty()).map(PathBuf::from);
    let local_dir = local_appdata.filter(|v| !v.is_empty()).map(PathBuf::from);

    if perf_enabled {
        if let Some(perf_dir) = perf_data_dir.filter(|v| !v.is_empty()).map(PathBuf::from) {
            let log_dir = perf_dir.join("logs");
            let socket_dir = perf_dir.join("run");
            let thumb_cache_dir = perf_dir.join("cache").join("thumbs");
            return Ok(AppPaths {
                data_dir: perf_dir,
                log_dir,
                config_dir,
                socket_dir,
                thumb_cache_dir,
                isolated_perf: true,
                custom_data_dir: false,
            });
        }
    }

    if let Some(custom_dir) = yb_data_dir.filter(|v| !v.is_empty()).map(PathBuf::from) {
        let log_dir = custom_dir.join("logs");
        let socket_dir = custom_dir.join("run");
        let thumb_cache_dir = custom_dir.join("cache").join("thumbs");
        return Ok(AppPaths {
            data_dir: custom_dir,
            log_dir,
            config_dir,
            socket_dir,
            thumb_cache_dir,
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

    Ok(AppPaths {
        data_dir,
        log_dir,
        config_dir: Some(base_appdata),
        socket_dir,
        thumb_cache_dir,
        isolated_perf: false,
        custom_data_dir: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
