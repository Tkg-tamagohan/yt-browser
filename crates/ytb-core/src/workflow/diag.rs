//! 診断情報エクスポートの共通ワークフロー（FR-82、仕様決定 DG）。
//!
//! 3 層一方向依存（上位層 → ドメイン層 → 下位共有層）を維持し、
//! Tauri / GPUI 双方から共用する。

use std::path::Path;

use crate::diag::{export_bundle, DiagContext};

use super::WorkflowError;

/// `diag_export`（FR-82、仕様決定 DG）。アプリログ・設定・環境情報を
/// マスク済みで 1 つの zip にまとめて `path` へ書き出す。
pub async fn diag_export(path: &str, ctx: &DiagContext<'_>) -> Result<(), WorkflowError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(WorkflowError::invalid_input("保存先パスが空です"));
    }
    export_bundle(Path::new(trimmed), ctx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use crate::db::Db;
    use crate::yt::YtDlpResolver;

    use super::*;

    /// DG-01: 空または空白のみの保存先パスは `InvalidInput` を返す。
    #[tokio::test]
    async fn dg_01_diag_export_rejects_empty_path() {
        let db = Db::connect_in_memory().expect("in-memory db");
        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: None,
            data_dir: None,
            config_dir: None,
            home_dir: None,
            windowing: "windows",
            runtime_version: "gpui/test",
        };
        for bad in ["", "   ", "\t\n"] {
            assert!(
                matches!(
                    diag_export(bad, &ctx).await,
                    Err(WorkflowError::InvalidInput(_))
                ),
                "expected invalid input for {bad:?}"
            );
        }
    }

    /// DG-02: `diag_export` が指定パスへ `README.txt`・`environment.json`・`settings.json` を含む zip を書き出す。
    #[tokio::test]
    async fn dg_02_diag_export_writes_zip_bundle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("diag-test.zip");
        let db = Db::connect_in_memory().expect("in-memory db");
        db.setting_set("ui.theme", "dark").unwrap();
        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: Some(dir.path().join("logs")),
            data_dir: Some(dir.path().to_path_buf()),
            config_dir: None,
            home_dir: None,
            windowing: "windows",
            runtime_version: "gpui/test",
        };

        let path_with_ws = format!("  {}  ", zip_path.display());
        diag_export(&path_with_ws, &ctx).await.expect("diag_export");

        let file = std::fs::File::open(&zip_path).expect("open zip");
        let mut archive = zip::ZipArchive::new(file).expect("read zip");
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        names.sort();
        assert!(names.contains(&"README.txt".to_string()));
        assert!(names.contains(&"environment.json".to_string()));
        assert!(names.contains(&"settings.json".to_string()));

        let mut env_body = String::new();
        archive
            .by_name("environment.json")
            .unwrap()
            .read_to_string(&mut env_body)
            .unwrap();
        assert!(env_body.contains("gpui/test"));
    }
}
