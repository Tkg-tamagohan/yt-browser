//! DB・設定・依存コマンド・YouTube Data API のシステム系共通ワークフロー。
//!
//! 3 層一方向依存（上位層 → ドメイン層 → 下位共有層）を維持し、
//! Tauri / GPUI 双方から共用する。

use std::sync::Arc;

use crate::db::Db;
use crate::feed::FeedPoller;
use crate::metaresolve::MetaResolver;
use crate::model::{
    DbSize, DbStatus, DepStatus, ExportDump, SettingChanged, YtApiStatus, YtApiTestOutcome,
    MAX_SETTING_KEY_LEN, MAX_SETTING_VALUE_LEN,
};
use crate::mpv::PlayerManager;
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::yt::YtDlpResolver;
use crate::ytapi::YtApi;

use super::{run_db, WorkflowError};

/// `settings://changed` イベント送出時に暗号化対象のローカル機微設定キーを空文字へ伏せる。
fn mask_setting_event_value(key: &str, value: String) -> String {
    if crate::db::export::is_encrypted_local_setting(key) {
        String::new()
    } else {
        value
    }
}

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

/// 設定値の保存と副作用適用（API キー即時ホットリロード・先読み条件変更時の再評価・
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

    // 先読み条件（画質・PO Token・yt-dlp パス・deno パス・タイムアウト・バックエンド）の変更時は
    // 稼働中インスタンスの旧先読みを即時破棄して新条件で再評価する（Phase 4B-4 / Issue #352・#537）。
    if matches!(
        key,
        crate::yt::SETTING_QUALITY_FORMAT
            | crate::yt::SETTING_PO_TOKEN
            | crate::yt::SETTING_YTDLP_PATH
            | crate::yt::SETTING_DENO_PATH
            | crate::mpv::SETTING_MPV_NETWORK_TIMEOUT_MS
            | crate::mpv::SETTING_PLAYER_BACKEND
    ) {
        players.refresh_prefetch_all();
    }

    // SMTC 有効設定（Issue #514）の変更を稼働中全 `ytb-player` へ即時反映する。
    if key == crate::mpv::SETTING_PLAYER_SMTC {
        let enabled = crate::mpv::parse_default_on_bool(Some(value.to_string()));
        players.set_smtc_enabled_all(enabled).await;
    }

    // コミット済みの値を載せて変更を通知する。秘匿設定はイベント経路への露出を
    // 防ぐため空文字へ伏せる（設計書 §3.2、FR-97）。
    let emit_value = mask_setting_event_value(key, value.to_string());
    emit_event(
        sink,
        AppEvent::SettingsChanged(SettingChanged {
            key: key.to_string(),
            value: emit_value,
        }),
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

/// `data_export`（FR-62、仕様決定 CM）。`channels`/`categories`/`settings`/
/// `playlists`（＋項目）を JSON ダンプして `path` へ書き出す。
pub async fn data_export(path: &str, db: &Db) -> Result<(), WorkflowError> {
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(WorkflowError::invalid_input("保存先パスが空です"));
    }
    let db = db.clone();
    tokio::task::spawn_blocking(move || -> Result<(), WorkflowError> {
        let dump = db.export_dump()?;
        let json = serde_json::to_string_pretty(&dump)
            .map_err(|e| WorkflowError::internal(format!("ダンプの直列化に失敗: {e}")))?;
        std::fs::write(&path, json).map_err(|e| {
            WorkflowError::internal(format!("エクスポートファイルの書き込みに失敗: {e}"))
        })?;
        Ok(())
    })
    .await
    .map_err(|e| WorkflowError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `data_import`（FR-62・FR-94、仕様決定 CM・DX）。`data_export` が書き出した JSON を
/// 読み込み、対象テーブルをダンプ内容で置き換える（ローカル保護 6 キーは保持）。
/// インポート成功後は、`ytapi.on_key_changed`、稼働中プレイヤーの先読み再評価、
/// 変化した非保護設定の `settings://changed` 差分送出（秘匿キーは万一含まれても `""` 伏せ字化）、
/// `FeedPoller::sync_after_import()`、`MetaResolver::wake_now()` を実行する。
pub async fn data_import(
    path: &str,
    db: &Db,
    players: &Arc<PlayerManager>,
    feed_poller: &Arc<FeedPoller>,
    meta_resolver: &Arc<MetaResolver>,
    ytapi: &Arc<YtApi>,
    sink: &dyn EventSink,
) -> Result<(), WorkflowError> {
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(WorkflowError::invalid_input("読み込み元パスが空です"));
    }
    struct ImportOutcome {
        changed: Vec<(String, Option<String>)>,
        ytapi_key: Option<String>,
    }
    let db_owned = db.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<ImportOutcome, WorkflowError> {
        let text = std::fs::read_to_string(&path).map_err(|e| {
            WorkflowError::invalid_input(format!("インポートファイルを読めません: {e}"))
        })?;
        let dump: ExportDump = serde_json::from_str(&text)
            .map_err(|e| WorkflowError::invalid_input(format!("インポート形式が不正です: {e}")))?;
        let changed = db_owned.import_dump(&dump)?;
        let ytapi_key = db_owned.setting_get(crate::ytapi::SETTING_YOUTUBE_API_KEY)?;
        Ok(ImportOutcome { changed, ytapi_key })
    })
    .await
    .map_err(|e| WorkflowError::internal(format!("ワーカーが中断しました: {e}")))??;

    ytapi.on_key_changed(outcome.ytapi_key.as_deref());
    // インポートで画質・PO Token・yt-dlp パス・タイムアウト等が更新され得るため、
    // 稼働中インスタンスの旧条件先読みを即時破棄して再評価する。
    players.refresh_prefetch_all();
    for (key, after) in outcome.changed {
        if key == crate::mpv::SETTING_PLAYER_SMTC {
            let enabled = crate::mpv::parse_default_on_bool(after.clone());
            players.set_smtc_enabled_all(enabled).await;
        }
        let value = mask_setting_event_value(&key, after.unwrap_or_default());
        emit_event(
            sink,
            AppEvent::SettingsChanged(SettingChanged { key, value }),
        );
    }
    let poller = Arc::clone(feed_poller);
    let _ = tokio::task::spawn_blocking(move || {
        poller.sync_after_import();
    })
    .await;
    meta_resolver.wake_now();
    Ok(())
}

/// `db_size`（FR-66、仕様決定 CQ）。DB 本体と WAL/SHM サイドファイルの合計バイト数を返す。
pub async fn db_size(db: &Db) -> Result<DbSize, WorkflowError> {
    run_db(db, |db| Ok(db.db_size()?)).await
}

/// `db_vacuum`（FR-66、仕様決定 CQ）。`VACUUM` で DB ファイルを再構築する。
pub async fn db_vacuum(db: &Db) -> Result<(), WorkflowError> {
    run_db(db, |db| {
        db.db_vacuum()?;
        Ok(())
    })
    .await
}

/// `db_cleanup_orphans`（FR-66、仕様決定 CQ）。孤児行を削除し削除件数を返す。
pub async fn db_cleanup_orphans(db: &Db) -> Result<u64, WorkflowError> {
    run_db(db, |db| Ok(db.db_cleanup_orphans()?)).await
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
        events: Mutex<Vec<Arc<AppEvent>>>,
    }

    impl CaptureSink {
        fn take(&self) -> Vec<Arc<AppEvent>> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    impl EventSink for CaptureSink {
        fn emit(&self, event: Arc<AppEvent>) {
            self.events.lock().unwrap().push(event);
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
        assert_eq!(events[0].event_name(), "settings://changed");
        let AppEvent::SettingsChanged(payload) = events[0].as_ref() else {
            panic!("expected SettingsChanged, got {:?}", events[0]);
        };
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
        let AppEvent::SettingsChanged(payload) = events[0].as_ref() else {
            panic!("expected SettingsChanged, got {:?}", events[0]);
        };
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
        let AppEvent::SettingsChanged(payload) = events[0].as_ref() else {
            panic!("expected SettingsChanged, got {:?}", events[0]);
        };
        assert_eq!(payload.key, crate::yt::SETTING_PO_TOKEN);
        assert_eq!(payload.value, "");
    }

    /// SYS-06: `quality.format` 保存時に先読み再評価経路を経て平文イベントを送出する。
    #[tokio::test]
    async fn sys_06_quality_format_saves_and_emits() {
        let (db, players, ytapi, sink) = test_fixtures();
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::yt::SETTING_QUALITY_FORMAT,
            "bv*[height<=720]+ba/b",
        )
        .await
        .expect("set quality.format");

        assert_eq!(
            settings_get(&db, crate::yt::SETTING_QUALITY_FORMAT)
                .await
                .unwrap()
                .as_deref(),
            Some("bv*[height<=720]+ba/b")
        );
        let events = sink.take();
        assert_eq!(events.len(), 1);
        let AppEvent::SettingsChanged(payload) = events[0].as_ref() else {
            panic!("expected SettingsChanged, got {:?}", events[0]);
        };
        assert_eq!(payload.key, crate::yt::SETTING_QUALITY_FORMAT);
        assert_eq!(payload.value, "bv*[height<=720]+ba/b");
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

    /// SYS-08: `deps_status` が既定で ytb-player / yt-dlp / deno、mpv 選択時は mpv / yt-dlp / deno の 3 エントリを返す。
    #[tokio::test]
    async fn sys_08_deps_status_returns_three_tools() {
        let (db, _, _, _) = test_fixtures();
        let resolver = YtDlpResolver::new(None);
        let list = deps_status(&db, &resolver).await;
        let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["ytb-player", "yt-dlp", "deno"]);

        db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "mpv")
            .unwrap();
        let mpv_list = deps_status(&db, &resolver).await;
        let mpv_names: Vec<&str> = mpv_list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(mpv_names, vec!["mpv", "yt-dlp", "deno"]);
    }

    /// SYS-09: `data_export` と `data_import` の往復で設定・カテゴリが復元され、`settings://changed` 差分が送出される。
    #[tokio::test]
    async fn sys_09_data_export_and_import_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let export_path = dir.path().join("backup.json");
        let path_str = export_path.to_string_lossy().to_string();

        // エクスポート元 DB
        let src_db = Db::connect_in_memory().expect("src db");
        src_db.setting_set("ui.theme", "light").unwrap();
        src_db.setting_set("ui.language", "en").unwrap();
        src_db.category_create("Music").unwrap();
        data_export(&path_str, &src_db).await.expect("data_export");

        // インポート先 DB（保護キー youtube.api_key はローカル保持されること）
        let (dst_db, players, ytapi, sink) = test_fixtures();
        let local_key = ["local", "Protected", "Key99"].concat();
        dst_db
            .setting_set(crate::ytapi::SETTING_YOUTUBE_API_KEY, &local_key)
            .unwrap();
        let feed_poller = FeedPoller::new_test(dst_db.clone());
        let http = crate::util::http::HttpClients::new().unwrap().standard;
        let tube = Arc::new(crate::innertube::InnerTube::with_client(http));
        let meta_resolver = MetaResolver::new_test_no_net(dst_db.clone(), Arc::clone(&ytapi), tube);

        data_import(
            &path_str,
            &dst_db,
            &players,
            &feed_poller,
            &meta_resolver,
            &ytapi,
            sink.as_ref(),
        )
        .await
        .expect("data_import");

        assert_eq!(
            dst_db.setting_get("ui.theme").unwrap().as_deref(),
            Some("light")
        );
        assert_eq!(
            dst_db.setting_get("ui.language").unwrap().as_deref(),
            Some("en")
        );
        // ローカル保護キーは保持され、ytapi も有効化される
        assert_eq!(
            dst_db
                .setting_get(crate::ytapi::SETTING_YOUTUBE_API_KEY)
                .unwrap()
                .as_deref(),
            Some(local_key.as_str())
        );
        assert_eq!(ytapi_status(&ytapi).state, YtApiAvailability::Active);
        let cats = dst_db.category_list().unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].name, "Music");

        let events = sink.take();
        assert!(events.iter().any(|ev| {
            matches!(
                ev.as_ref(),
                AppEvent::SettingsChanged(SettingChanged { key, value })
                    if key == "ui.theme" && value == "light"
            )
        }));
    }

    /// SYS-10: `data_export` / `data_import` の空パスおよび不正 JSON は `InvalidInput` を返す。
    #[tokio::test]
    async fn sys_10_data_export_import_validation_errors() {
        let (db, players, ytapi, sink) = test_fixtures();
        let feed_poller = FeedPoller::new_test(db.clone());
        let http = crate::util::http::HttpClients::new().unwrap().standard;
        let tube = Arc::new(crate::innertube::InnerTube::with_client(http));
        let meta_resolver = MetaResolver::new_test_no_net(db.clone(), Arc::clone(&ytapi), tube);

        assert!(matches!(
            data_export("   ", &db).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            data_import(
                "   ",
                &db,
                &players,
                &feed_poller,
                &meta_resolver,
                &ytapi,
                sink.as_ref()
            )
            .await,
            Err(WorkflowError::InvalidInput(_))
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let bad_json = dir.path().join("broken.json");
        std::fs::write(&bad_json, "{ not valid json").unwrap();
        assert!(matches!(
            data_import(
                &bad_json.to_string_lossy(),
                &db,
                &players,
                &feed_poller,
                &meta_resolver,
                &ytapi,
                sink.as_ref()
            )
            .await,
            Err(WorkflowError::InvalidInput(_))
        ));
    }

    /// SYS-11: `mask_setting_event_value` フェイルセーフが `ENCRYPTED_LOCAL_SETTINGS` 全要素を
    /// 必ず空文字へ伏せ字化し、`player.smtc` や一般の非秘匿キーは通す。
    #[test]
    fn sys_11_mask_setting_event_value_redacts_secrets() {
        assert!(!crate::db::export::ENCRYPTED_LOCAL_SETTINGS.is_empty());
        for &key in crate::db::export::ENCRYPTED_LOCAL_SETTINGS {
            assert_eq!(
                mask_setting_event_value(key, "secret-value".to_string()),
                "",
                "暗号化対象キー {key} が伏せ字化されていません"
            );
        }
        assert_eq!(
            mask_setting_event_value(crate::mpv::SETTING_PLAYER_SMTC, "on".to_string()),
            "on"
        );
        assert_eq!(
            mask_setting_event_value(crate::mpv::SETTING_PLAYER_SMTC, "off".to_string()),
            "off"
        );
        assert_eq!(
            mask_setting_event_value("ui.theme", "dark".to_string()),
            "dark"
        );
    }

    /// SYS-12: `db_size`・`db_vacuum`・`db_cleanup_orphans` が正常に動作する。
    #[tokio::test]
    async fn sys_12_db_maintenance_workflows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("maint.db");
        let db = Db::connect(&db_path).expect("file db");
        db.setting_set("ui.theme", "dark").unwrap();

        let size = db_size(&db).await.expect("db_size");
        assert!(size.bytes > 0);
        db_vacuum(&db).await.expect("db_vacuum");
        let removed = db_cleanup_orphans(&db).await.expect("db_cleanup_orphans");
        assert_eq!(removed, 0);
    }

    /// SYS-13: `deno.path` 保存・クリア時に `settings://changed` を非マスク送出し、
    /// `players.refresh_prefetch_all()` で稼働中インスタンスの先読み条件が即時再評価される。
    #[tokio::test]
    async fn sys_13_deno_path_change_refreshes_prefetch_and_emits_changed() {
        use std::collections::BTreeMap;
        use std::time::{Duration, Instant};

        use crate::model::QueueArmItem;
        use crate::mpv::player::MpvPlayer;
        use crate::mpv::{
            IpcManifestPayload, IpcManifestStreamSource, PrefetchContext, PrefetchKey,
            PrefetchResolverHook, PrefetchedManifest,
        };

        let (db, players, ytapi, sink) = test_fixtures();
        let dir = tempfile::tempdir().expect("tempdir");
        let managed_bin = dir.path().join("managed_bin");
        std::fs::create_dir_all(&managed_bin).unwrap();
        let custom_deno = dir
            .path()
            .join(crate::yt::executable_file_name("custom_deno"));
        let managed_deno = managed_bin.join(crate::yt::executable_file_name("deno"));

        let seen: Arc<Mutex<Vec<PrefetchKey>>> = Arc::new(Mutex::new(Vec::new()));
        let hook: PrefetchResolverHook = {
            let seen = Arc::clone(&seen);
            Arc::new(move |key: PrefetchKey, _timeout_ms: u64| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let vid = key.video_id.clone();
                    seen.lock().unwrap().push(key);
                    Ok(PrefetchedManifest {
                        manifest: IpcManifestPayload {
                            video: IpcManifestStreamSource {
                                url: format!("https://rr1---sn-test.googlevideo.com/{vid}"),
                                headers: BTreeMap::new(),
                                ext: "mp4".to_string(),
                                protocol: "https".to_string(),
                                codec: "av01".to_string(),
                                width: Some(1920),
                                height: Some(1080),
                                fps: Some(30.0),
                            },
                            audio: None,
                            duration_seconds: Some(120.0),
                            is_live: Some(false),
                            subtitles: Vec::new(),
                            title: "Test".to_string(),
                            source_url: None,
                        },
                        expires_at: Instant::now() + Duration::from_secs(600),
                        vod_cacheable: true,
                        evicted: Arc::default(),
                    })
                })
            })
        };

        let ctx = PrefetchContext {
            db: db.clone(),
            ytdlp_resolver: YtDlpResolver::new(None).with_managed_bin_dir(Some(managed_bin)),
        };
        let player = MpvPlayer::new_for_prefetch_refresh_test(1, ctx, hook).await;
        players.insert_test_player(Arc::clone(&player));

        let wait_seen_len = |expected: usize| {
            let seen = Arc::clone(&seen);
            async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while seen.lock().unwrap().len() < expected {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("prefetch key should be resolved");
            }
        };

        // 1. キュー先頭をセットして初期先読み（js_runtime_deno=None）を完了させる
        player.set_queue(
            vec![QueueArmItem {
                uid: 1,
                video_id: "VID_NEXT".to_string(),
            }],
            false,
            None,
        );
        wait_seen_len(1).await;
        assert_eq!(seen.lock().unwrap()[0].js_runtime_deno, None);

        // 2. settings_set(deno.path, custom_deno) で即時再評価＋非マスクイベント送出
        let custom_str = custom_deno.display().to_string();
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::yt::SETTING_DENO_PATH,
            &custom_str,
        )
        .await
        .expect("settings_set deno.path");
        wait_seen_len(2).await;
        assert_eq!(
            seen.lock().unwrap()[1].js_runtime_deno,
            Some(custom_deno.clone())
        );
        let events = sink.take();
        assert!(events.iter().any(|ev| {
            matches!(
                ev.as_ref(),
                AppEvent::SettingsChanged(SettingChanged { key, value })
                    if key == crate::yt::SETTING_DENO_PATH && value == &custom_str
            )
        }));

        // 3. deno.path クリア後、管理下 deno が配置されていれば refresh_prefetch_all で再評価される
        std::fs::write(&managed_deno, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&managed_deno, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        settings_set(
            &db,
            &players,
            &ytapi,
            sink.as_ref(),
            crate::yt::SETTING_DENO_PATH,
            "",
        )
        .await
        .expect("clear deno.path");
        wait_seen_len(3).await;
        assert_eq!(
            seen.lock().unwrap()[2].js_runtime_deno,
            Some(managed_deno.clone())
        );

        players.remove_test_player(1);
    }
}
