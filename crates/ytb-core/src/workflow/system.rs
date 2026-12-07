//! DB・設定・依存コマンド・YouTube Data API のシステム系共通ワークフロー。
//!
//! 3 層一方向依存（上位層 → ドメイン層 → 下位共有層）を維持し、
//! Tauri / GPUI 双方から共用する。

use std::sync::Arc;

use crate::db::Db;
use crate::model::{
    DbStatus, DepStatus, SettingChanged, YtApiStatus, YtApiTestOutcome, MAX_SETTING_KEY_LEN,
    MAX_SETTING_VALUE_LEN,
};
use crate::mpv::PlayerManager;
use crate::ports::{emit_event, EventSink};
use crate::yt::YtDlpResolver;
use crate::ytapi::YtApi;

use super::{run_db, WorkflowError};

/// 設定キーの非空・上限長を検証する。
pub fn validate_setting_key(key: &str) -> Result<(), WorkflowError> {
    if key.is_empty() {
        return Err(WorkflowError::invalid_input("key が空です"));
    }
    if key.len() > MAX_SETTING_KEY_LEN {
        return Err(WorkflowError::invalid_input(format!(
            "key が長すぎます（{MAX_SETTING_KEY_LEN} 文字上限）"
        )));
    }
    Ok(())
}

/// 設定値の上限長を検証する。
pub fn validate_setting_value(value: &str) -> Result<(), WorkflowError> {
    if value.len() > MAX_SETTING_VALUE_LEN {
        return Err(WorkflowError::invalid_input(format!(
            "value が長すぎます（{MAX_SETTING_VALUE_LEN} バイト上限）"
        )));
    }
    Ok(())
}

/// DB の生存確認とスキーマバージョン取得。
pub async fn db_status(db: &Db) -> Result<DbStatus, WorkflowError> {
    let schema_version = run_db(db, |db| Ok(db.schema_version()?)).await?;
    Ok(DbStatus { schema_version })
}

/// 設定値の取得。
pub async fn settings_get(db: &Db, key: &str) -> Result<Option<String>, WorkflowError> {
    validate_setting_key(key)?;
    let key_owned = key.to_string();
    run_db(db, move |db| Ok(db.setting_get(&key_owned)?)).await
}

/// 設定値の保存と副作用適用（API キー即時ホットリロード・PiP アスペクト追従即時反映・
/// 秘匿設定を空文字へ伏せた `settings://changed` 送出）。
pub async fn settings_set(
    db: &Db,
    players: &Arc<PlayerManager>,
    ytapi: &Arc<YtApi>,
    sink: &dyn EventSink,
    key: &str,
    value: &str,
) -> Result<(), WorkflowError> {
    validate_setting_key(key)?;
    validate_setting_value(value)?;

    let key_db = key.to_string();
    let value_db = value.to_string();
    run_db(db, move |db| {
        db.setting_set(&key_db, &value_db)?;
        Ok(())
    })
    .await?;

    // YouTube Data API キーの変更を即座にホットリロードする（FR-97、仕様決定 EC）。
    // トリム後文字列が変わった場合のみ遮断器・ラッチをリセットする。
    if key == crate::ytapi::SETTING_YOUTUBE_API_KEY {
        ytapi.on_key_changed(Some(value));
    }

    // PiP 追従の切替は稼働中のインスタンスへ即時反映する（仕様決定 AL）。
    // emit より先に配っておくと、画面の再読み取り表示と窓の実態が揃う。
    if key == crate::mpv::SETTING_PIP_FIT_ASPECT {
        players
            .set_pip_fit_all(crate::mpv::pip_fit_aspect_enabled(Some(value.to_string())))
            .await;
    }

    // コミット済みの値を載せて変更を通知する。秘匿設定はイベント経路への露出を
    // 防ぐため空文字へ伏せる（設計書 §3.2、FR-97）。
    let emit_value =
        if key == crate::ytapi::SETTING_YOUTUBE_API_KEY || key == crate::yt::SETTING_PO_TOKEN {
            String::new()
        } else {
            value.to_string()
        };
    emit_event(
        sink,
        "settings://changed",
        &SettingChanged {
            key: key.to_string(),
            value: emit_value,
        },
    );
    Ok(())
}

/// YouTube Data API v3 の現在状態を返す（FR-97、仕様決定 EC）。
pub fn ytapi_status(ytapi: &YtApi) -> YtApiStatus {
    ytapi.status()
}

/// YouTube Data API v3 の接続テスト（`videos.list` 1 unit）を実行する（FR-97、仕様決定 EC）。
pub async fn ytapi_test_connection(ytapi: &YtApi, api_key: Option<&str>) -> YtApiTestOutcome {
    ytapi.test_connection(api_key).await
}

/// 依存コマンド（`mpv`・`yt-dlp`・`deno`）の検出状況・バージョン・解決パスを返す（FR-74）。
pub async fn deps_status(db: &Db, resolver: &YtDlpResolver) -> Vec<DepStatus> {
    crate::deps::collect_deps_status(db, resolver).await
}

/// 初回起動の依存検出画面をまだ表示していないか（`setup.deps_shown` が on 系でないか）を返す（FR-75）。
pub async fn setup_deps_pending(db: &Db) -> Result<bool, WorkflowError> {
    let raw = run_db(db, |db| {
        Ok(db.setting_get(crate::deps::SETTING_SETUP_DEPS_SHOWN)?)
    })
    .await?;
    Ok(!crate::deps::setup_deps_shown_enabled(raw))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crate::db::Db;
    use crate::model::{SettingChanged, YtApiAvailability};
    use crate::mpv::PlayerManager;
    use crate::ports::{EventSink, NoopMonitorProvider};
    use crate::yt::YtDlpResolver;
    use crate::ytapi::YtApi;

    use super::*;

    #[derive(Default)]
    struct CaptureSink {
        events: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl CaptureSink {
        fn take(&self) -> Vec<(String, serde_json::Value)> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    impl EventSink for CaptureSink {
        fn emit_json(&self, event: &str, payload: serde_json::Value) {
            self.events
                .lock()
                .unwrap()
                .push((event.to_string(), payload));
        }
    }

    fn test_fixtures() -> (Db, Arc<PlayerManager>, Arc<YtApi>, Arc<CaptureSink>) {
        let db = Db::connect_in_memory().expect("in-memory db");
        let sink = Arc::new(CaptureSink::default());
        let monitors = Arc::new(NoopMonitorProvider);
        let http = crate::util::http::HttpClients::new()
            .expect("http clients")
            .standard;
        let players = Arc::new(PlayerManager::new(
            sink.clone(),
            monitors,
            db.clone(),
            PathBuf::from("."),
            YtDlpResolver::new(None),
            None,
            None,
            http.clone(),
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        ));
        let ytapi = Arc::new(YtApi::new(None));
        (db, players, ytapi, sink)
    }

    /// SYS-01: `db_status` が現在スキーマバージョンを返す。
    #[tokio::test]
    async fn sys_01_db_status_returns_schema_version() {
        let (db, _, _, _) = test_fixtures();
        let status = db_status(&db).await.expect("db_status");
        assert!(status.schema_version >= 1);
    }

    /// SYS-02: `settings_set` と `settings_get` が設定を永続化し `settings://changed` を送出する。
    #[tokio::test]
    async fn sys_02_settings_set_and_get_emits_changed() {
        let (db, players, ytapi, sink) = test_fixtures();
        settings_set(&db, &players, &ytapi, sink.as_ref(), "ui.theme", "light")
            .await
            .expect("settings_set");
        let got = settings_get(&db, "ui.theme").await.expect("settings_get");
        assert_eq!(got.as_deref(), Some("light"));

        let events = sink.take();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "settings://changed");
        let payload: SettingChanged = serde_json::from_value(events[0].1.clone()).unwrap();
        assert_eq!(payload.key, "ui.theme");
        assert_eq!(payload.value, "light");
    }

    /// SYS-03: 空キー・上限超過キー・上限超過値が `InvalidInput` で拒否され DB とイベントに影響しない。
    #[tokio::test]
    async fn sys_03_settings_validation_rejects_invalid_key_and_value() {
        let (db, players, ytapi, sink) = test_fixtures();

        let err_empty = settings_get(&db, "").await.unwrap_err();
        assert!(matches!(err_empty, WorkflowError::InvalidInput(_)));

        let long_key = "k".repeat(MAX_SETTING_KEY_LEN + 1);
        let err_key = settings_set(&db, &players, &ytapi, sink.as_ref(), &long_key, "v")
            .await
            .unwrap_err();
        assert!(matches!(err_key, WorkflowError::InvalidInput(_)));

        let long_val = "x".repeat(MAX_SETTING_VALUE_LEN + 1);
        let err_val = settings_set(&db, &players, &ytapi, sink.as_ref(), "ui.theme", &long_val)
            .await
            .unwrap_err();
        assert!(matches!(err_val, WorkflowError::InvalidInput(_)));

        assert_eq!(settings_get(&db, "ui.theme").await.unwrap(), None);
        assert!(sink.take().is_empty());
    }

    /// SYS-04: `youtube.api_key` 保存時は即時ホットリロードし、`settings://changed` では値を空文字へ伏せる。
    #[tokio::test]
    async fn sys_04_youtube_api_key_hot_reloads_and_masks_event() {
        let (db, players, ytapi, sink) = test_fixtures();
        assert_eq!(ytapi_status(&ytapi).state, YtApiAvailability::Unset);

        let fake_key = ["test", "ApiKey", "1234567890"].concat();
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::ytapi::SETTING_YOUTUBE_API_KEY,
            &fake_key,
        )
        .await
        .expect("set api key");

        assert_eq!(ytapi_status(&ytapi).state, YtApiAvailability::Active);
        assert_eq!(
            settings_get(&db, crate::ytapi::SETTING_YOUTUBE_API_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some(fake_key.as_str())
        );

        let events = sink.take();
        assert_eq!(events.len(), 1);
        let payload: SettingChanged = serde_json::from_value(events[0].1.clone()).unwrap();
        assert_eq!(payload.key, crate::ytapi::SETTING_YOUTUBE_API_KEY);
        assert_eq!(payload.value, "");

        // 空文字保存で未設定状態へ即座に戻る
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::ytapi::SETTING_YOUTUBE_API_KEY,
            "",
        )
        .await
        .expect("clear api key");
        assert_eq!(ytapi_status(&ytapi).state, YtApiAvailability::Unset);
    }

    /// SYS-05: `ytdlp.po_token` 保存時は DB に保持しつつ、`settings://changed` では値を空文字へ伏せる。
    #[tokio::test]
    async fn sys_05_po_token_masks_event_value() {
        let (db, players, ytapi, sink) = test_fixtures();
        let fake_token = ["po", "Token", "Sample", "98765"].concat();
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::yt::SETTING_PO_TOKEN,
            &fake_token,
        )
        .await
        .expect("set po_token");

        assert_eq!(
            settings_get(&db, crate::yt::SETTING_PO_TOKEN)
                .await
                .unwrap()
                .as_deref(),
            Some(fake_token.as_str())
        );

        let events = sink.take();
        assert_eq!(events.len(), 1);
        let payload: SettingChanged = serde_json::from_value(events[0].1.clone()).unwrap();
        assert_eq!(payload.key, crate::yt::SETTING_PO_TOKEN);
        assert_eq!(payload.value, "");
    }

    /// SYS-06: `pip.fit_aspect` 保存時に稼働中プレイヤー反映経路を経て平文イベントを送出する。
    #[tokio::test]
    async fn sys_06_pip_fit_aspect_saves_and_emits() {
        let (db, players, ytapi, sink) = test_fixtures();
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::mpv::SETTING_PIP_FIT_ASPECT,
            "off",
        )
        .await
        .expect("set pip.fit_aspect");

        assert_eq!(
            settings_get(&db, crate::mpv::SETTING_PIP_FIT_ASPECT)
                .await
                .unwrap()
                .as_deref(),
            Some("off")
        );
        let events = sink.take();
        assert_eq!(events.len(), 1);
        let payload: SettingChanged = serde_json::from_value(events[0].1.clone()).unwrap();
        assert_eq!(payload.key, crate::mpv::SETTING_PIP_FIT_ASPECT);
        assert_eq!(payload.value, "off");
    }

    /// SYS-07: `setup_deps_pending` が未設定 / off で `true`、on で `false` を返す。
    #[tokio::test]
    async fn sys_07_setup_deps_pending_reflects_setting() {
        let (db, players, ytapi, sink) = test_fixtures();
        assert!(setup_deps_pending(&db).await.unwrap());

        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::deps::SETTING_SETUP_DEPS_SHOWN,
            "on",
        )
        .await
        .unwrap();
        assert!(!setup_deps_pending(&db).await.unwrap());

        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::deps::SETTING_SETUP_DEPS_SHOWN,
            "off",
        )
        .await
        .unwrap();
        assert!(setup_deps_pending(&db).await.unwrap());
    }

    /// SYS-08: `deps_status` が mpv / yt-dlp / deno の 3 エントリを返す。
    #[tokio::test]
    async fn sys_08_deps_status_returns_three_tools() {
        let (db, _, _, _) = test_fixtures();
        let resolver = YtDlpResolver::new(None);
        let list = deps_status(&db, &resolver).await;
        let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["mpv", "yt-dlp", "deno"]);
    }
}
