//! Tauri invoke ハンドラ（設計書 §2, §3.1）。
//! 入力検証と UI 向けの直列化に徹し、実処理は各モジュールへ委譲する。
//! コマンド本体はドメイン別の子モジュールに置き、ここで再エクスポートする。

mod bookmark;
mod chat;
mod deep_link;
mod diag;
pub(crate) mod feed;
mod filter;
mod library;
mod livewait;
mod player;
mod queue;
mod search;
mod system;

pub use bookmark::*;
pub use chat::*;
pub use deep_link::*;
pub use diag::*;
pub use feed::*;
pub use filter::*;
pub use library::*;
pub use livewait::*;
pub use player::*;
pub use queue::*;
pub use search::*;
pub use system::*;

use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::model::normalize_video_id;

/// 同期 DB 呼び出しを `tokio::task::spawn_blocking` 上で実行し、
/// `JoinError` を `UiError::internal` へ変換する共通ヘルパ（Phase 3B / Issue #242）。
pub(super) async fn run_db<T, F>(db: &Db, f: F) -> Result<T, UiError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> Result<T, UiError> + Send + 'static,
{
    let db = db.clone();
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// 入力（URL 各形式または動画 ID）を動画 ID へ正規化する共通処理。
fn parse_video_id(input: &str) -> Result<String, UiError> {
    normalize_video_id(input).ok_or_else(|| {
        UiError::invalid_input("YouTube の動画 URL または 11 文字の動画 ID を入力してください")
    })
}

#[cfg(test)]
mod run_db_tests {
    use super::run_db;
    use ytb_core::db::Db;

    /// RC-07: `run_db` が正常結果を返し、ブロッキングタスクのパニック（`JoinError`）を
    /// `UiError::internal`（`code == "internal"`）へ変換することを検証する（Issue #242）。
    #[tokio::test]
    async fn run_db_returns_value_and_maps_join_error_to_internal() {
        let db = Db::connect_in_memory().unwrap();
        db.setting_set("run_db.test", "ok").unwrap();

        let val = run_db(&db, |db| Ok(db.setting_get("run_db.test")?))
            .await
            .unwrap();
        assert_eq!(val.as_deref(), Some("ok"));

        let err = run_db(&db, |_db| -> Result<(), crate::error::UiError> {
            panic!("intentional panic for JoinError mapping test");
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, "internal");
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::path::PathBuf;

    pub(crate) struct TempScript(pub(crate) PathBuf);

    impl Drop for TempScript {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(crate) fn write_fake_ytdlp(tag: &str, windows_body: &str, unix_body: &str) -> TempScript {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        #[cfg(windows)]
        let path = std::env::temp_dir().join(format!("ytb_fake_ytdlp_{tag}_{pid}_{nonce}.cmd"));
        #[cfg(not(windows))]
        let path = std::env::temp_dir().join(format!("ytb_fake_ytdlp_{tag}_{pid}_{nonce}.sh"));

        #[cfg(windows)]
        {
            let _ = unix_body;
            std::fs::write(&path, windows_body).unwrap();
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = windows_body;
            std::fs::write(&path, unix_body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        TempScript(path)
    }
}
