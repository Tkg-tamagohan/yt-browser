//! DB・設定・yt-dlp のシステム系コマンド。

use tauri::{AppHandle, Emitter, State};

use crate::error::UiError;
use std::sync::Arc;
use ytb_core::db::Db;
use ytb_core::model::{
    DbSize, DbStatus, DepStatus, ExportDump, MonitorInfo, SettingChanged, YtDlpStatus,
    MAX_SETTING_KEY_LEN, MAX_SETTING_VALUE_LEN,
};
use ytb_core::yt::{self, YtDlpResolver};

/// `ui.shortcuts`（FR-79、仕様決定 DD）。アプリ側キーボード
/// ショートカットの有効化。on 系のみ有効で、未設定・その他の値は
/// off（既定）。値の解釈・既定キーマップ・対象操作はすべてフロント側
/// （shortcuts-logic.ts / shortcuts.svelte.ts）が持ち、バックエンドは
/// 汎用の settings_get / settings_set で受け渡すだけのため、ここには
/// キー名の定数だけを置く（設計書の設定キー表との照合対象として
/// scripts/check_consistency.py が要求するため宣言し、
/// Rust 側では参照しないので dead_code を抑止する）
#[allow(dead_code)]
pub const SETTING_UI_SHORTCUTS: &str = "ui.shortcuts";

fn validate_setting_key(key: &str) -> Result<(), UiError> {
    if key.is_empty() {
        return Err(UiError::invalid_input("key が空です"));
    }
    if key.len() > MAX_SETTING_KEY_LEN {
        return Err(UiError::invalid_input(format!(
            "key が長すぎます（{MAX_SETTING_KEY_LEN} 文字上限）"
        )));
    }
    Ok(())
}

/// DB の生存確認。起動直後のヘルスチェック用。
#[tauri::command]
pub async fn db_status(db: State<'_, Db>) -> Result<DbStatus, UiError> {
    let schema_version = super::run_db(db.inner(), |db| Ok(db.schema_version()?)).await?;
    Ok(DbStatus { schema_version })
}

#[tauri::command]
pub async fn settings_get(db: State<'_, Db>, key: String) -> Result<Option<String>, UiError> {
    validate_setting_key(&key)?;
    super::run_db(db.inner(), move |db| Ok(db.setting_get(&key)?)).await
}

#[tauri::command]
pub async fn settings_set(
    app: AppHandle,
    db: State<'_, Db>,
    players: State<'_, Arc<ytb_core::mpv::PlayerManager>>,
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
    key: String,
    value: String,
) -> Result<(), UiError> {
    validate_setting_key(&key)?;
    if value.len() > MAX_SETTING_VALUE_LEN {
        return Err(UiError::invalid_input(format!(
            "value が長すぎます（{MAX_SETTING_VALUE_LEN} バイト上限）"
        )));
    }
    let key_db = key.clone();
    let value_db = value.clone();
    super::run_db(db.inner(), move |db| {
        db.setting_set(&key_db, &value_db)?;
        Ok(())
    })
    .await?;
    // YouTube Data API キーの変更を即座にホットリロードする（FR-97、仕様決定 EC）。
    // トリム後文字列が変わった場合のみ遮断器・ラッチをリセットする。
    if key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY {
        ytapi.on_key_changed(Some(&value));
    }
    // PiP 追従の切替は稼働中のインスタンスへ即時反映する（仕様決定 AL）。
    // emit より先に配っておくと、画面の再読み取り表示と窓の実態が揃う
    if key == ytb_core::mpv::SETTING_PIP_FIT_ASPECT {
        players
            .set_pip_fit_all(ytb_core::mpv::pip_fit_aspect_enabled(Some(value.clone())))
            .await;
    }
    // コミット済みの値を載せて変更を通知する。秘匿設定はイベント経路への露出を
    // 防ぐため空文字へ伏せる（設計書 §3.2、FR-97）。
    let emit_value = if key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY
        || key == ytb_core::yt::SETTING_PO_TOKEN
    {
        String::new()
    } else {
        value
    };
    let _ = app.emit(
        "settings://changed",
        SettingChanged {
            key,
            value: emit_value,
        },
    );
    Ok(())
}

/// YouTube Data API v3 の現在状態（未設定 / 有効 / キー無効 / クォータ上限）を返す（FR-97、仕様決定 EC）。
#[tauri::command]
pub async fn ytapi_status(
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
) -> Result<ytb_core::model::YtApiStatus, UiError> {
    Ok(ytapi.status())
}

/// YouTube Data API v3 の接続テスト（`videos.list` 1 unit）を実行する（FR-97、仕様決定 EC）。
#[tauri::command]
pub async fn ytapi_test_connection(
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
    api_key: Option<String>,
) -> Result<ytb_core::model::YtApiTestOutcome, UiError> {
    Ok(ytapi.test_connection(api_key.as_deref()).await)
}

/// `monitor_list`（FR-31、仕様決定 AZ）。再生窓の起動ディスプレイ選択肢として
/// 接続中のモニターを列挙順で返す。列挙自体に失敗した環境では空列を返す。
#[tauri::command]
pub fn monitor_list(app: AppHandle) -> Vec<MonitorInfo> {
    let monitors = app.available_monitors().unwrap_or_default();
    // プライマリ判定は Monitor の等値比較が無いため、名前・位置・サイズの一致で推す
    let primary = app.primary_monitor().ok().flatten();
    monitors
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let pos = m.position();
            let size = m.size();
            let primary = primary
                .as_ref()
                .is_some_and(|p| p.name() == m.name() && p.position() == pos && p.size() == size);
            MonitorInfo {
                name: m.name().map(|n| n.to_string()),
                index: i as u32,
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                primary,
            }
        })
        .collect()
}

/// `windowing_system`（FR-41・FR-42、仕様決定 BQ・BR）。mpv 窓の移動・
/// 前面化が動作するかを UI がボタン可否の判定に使う表示環境の分類を返す。
/// 値は "windows" / "x11" / "wayland" / "other"。Wayland は恒久制限で非対応。
#[tauri::command]
pub fn windowing_system() -> &'static str {
    ytb_core::mpv::windowing_system()
}

/// yt-dlp の解決パスとバージョン（設計書 §5 の運用確認用）。
#[tauri::command]
pub async fn ytdlp_status(
    db: State<'_, Db>,
    resolver: State<'_, YtDlpResolver>,
) -> Result<YtDlpStatus, UiError> {
    let (path, version) = resolver.status(&db).await;
    Ok(YtDlpStatus { path, version })
}

/// `yt-dlp -U` による更新（設計書 §5 の更新機構）。
/// システム管理パスでは権限不足で失敗し得る。その場合もエラーをそのまま返す。
#[tauri::command]
pub async fn ytdlp_update(
    db: State<'_, Db>,
    resolver: State<'_, YtDlpResolver>,
) -> Result<String, UiError> {
    let path = resolver.resolve(&db).await.ok_or(yt::YtError::NotFound)?;
    Ok(yt::update(&path).await?)
}

/// `deps_status`（FR-74、仕様決定 CY）。mpv・yt-dlp・deno の検出状況・
/// バージョン・解決パスを返す。設定画面の診断節と初回起動の依存検出画面
/// （FR-75）が同じ一覧を表示する。
#[tauri::command]
pub async fn deps_status(
    db: State<'_, Db>,
    resolver: State<'_, YtDlpResolver>,
) -> Result<Vec<DepStatus>, UiError> {
    Ok(ytb_core::deps::collect_deps_status(&db, &resolver).await)
}

/// `setup_deps_pending`（FR-75、仕様決定 CZ）。初回起動の依存検出画面を
/// まだ表示していないか（`setup.deps_shown` が on 系でないか）を返す。
#[tauri::command]
pub async fn setup_deps_pending(db: State<'_, Db>) -> Result<bool, UiError> {
    let raw = super::run_db(db.inner(), |db| {
        Ok(db.setting_get(ytb_core::deps::SETTING_SETUP_DEPS_SHOWN)?)
    })
    .await?;
    Ok(!ytb_core::deps::setup_deps_shown_enabled(raw))
}

/// `data_export`（FR-62、仕様決定 CM）。`channels`/`categories`/`settings`/
/// `playlists`（＋項目）を JSON ダンプして `path` へ書き出す。
/// `path` はフロント側の保存ダイアログで選ばせた値をそのまま受け取る。
#[tauri::command]
pub async fn data_export(path: String, db: State<'_, Db>) -> Result<(), UiError> {
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(UiError::invalid_input("保存先パスが空です"));
    }
    let db = db.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), UiError> {
        let dump = db.export_dump()?;
        let json = serde_json::to_string_pretty(&dump)
            .map_err(|e| UiError::internal(format!("ダンプの直列化に失敗: {e}")))?;
        std::fs::write(&path, json)
            .map_err(|e| UiError::internal(format!("エクスポートファイルの書き込みに失敗: {e}")))?;
        Ok(())
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `data_import`（FR-62・FR-94、仕様決定 CM・DX）。`data_export` が書き出した JSON を
/// 読み込み、対象テーブルをダンプ内容で置き換える（ローカル保護 5 キーは保持）。
/// ファイルの読み取り・形式検証に失敗した場合は DB を変更しない。
/// インポート成功後は、稼働中プレイヤーの `pip.fit_aspect` 同期、変化した非保護設定の
/// `settings://changed` 差分送出、`FeedPoller::sync_after_import()`、
/// `MetaResolver::wake_now()` を実行する。
#[tauri::command]
pub async fn data_import(
    path: String,
    app: AppHandle,
    db: State<'_, Db>,
    players: State<'_, Arc<ytb_core::mpv::PlayerManager>>,
    feed_poller: State<'_, Arc<ytb_core::feed::FeedPoller>>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
    ytapi: State<'_, Arc<ytb_core::ytapi::YtApi>>,
) -> Result<(), UiError> {
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(UiError::invalid_input("読み込み元パスが空です"));
    }
    struct ImportOutcome {
        changed: Vec<(String, Option<String>)>,
        pip_fit_raw: Option<String>,
        ytapi_key: Option<String>,
    }
    let db_owned = db.inner().clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<ImportOutcome, UiError> {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| UiError::invalid_input(format!("インポートファイルを読めません: {e}")))?;
        let dump: ExportDump = serde_json::from_str(&text)
            .map_err(|e| UiError::invalid_input(format!("インポート形式が不正です: {e}")))?;
        let changed = db_owned.import_dump(&dump)?;
        let pip_fit_raw = db_owned.setting_get(ytb_core::mpv::SETTING_PIP_FIT_ASPECT)?;
        let ytapi_key = db_owned.setting_get(ytb_core::ytapi::SETTING_YOUTUBE_API_KEY)?;
        Ok(ImportOutcome {
            changed,
            pip_fit_raw,
            ytapi_key,
        })
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))??;

    ytapi.on_key_changed(outcome.ytapi_key.as_deref());
    // 稼働中プレイヤーの PiP アスペクト比追従を最新設定（未設定時は既定 true）へ同期する。
    // settings://changed 送出前に配って画面表示と窓の実態を揃える（settings_set と同順）。
    players
        .set_pip_fit_all(ytb_core::mpv::pip_fit_aspect_enabled(outcome.pip_fit_raw))
        .await;
    for (key, after) in outcome.changed {
        let _ = app.emit(
            "settings://changed",
            SettingChanged {
                key,
                value: after.unwrap_or_default(),
            },
        );
    }
    let poller = Arc::clone(feed_poller.inner());
    let _ = tokio::task::spawn_blocking(move || {
        poller.sync_after_import();
    })
    .await;
    meta_resolver.wake_now();
    Ok(())
}

/// `db_size`（FR-66、仕様決定 CQ）。DB 本体と WAL/SHM サイドファイルの
/// 合計バイト数を返す（設定画面の運用節の表示用）。
#[tauri::command]
pub async fn db_size(db: State<'_, Db>) -> Result<DbSize, UiError> {
    super::run_db(db.inner(), |db| Ok(db.db_size()?)).await
}

/// `db_vacuum`（FR-66、仕様決定 CQ）。`VACUUM` で DB ファイルを再構築する。
#[tauri::command]
pub async fn db_vacuum(db: State<'_, Db>) -> Result<(), UiError> {
    let db = db.inner().clone();
    tokio::task::spawn_blocking(move || db.db_vacuum())
        .await
        .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))??;
    Ok(())
}

/// `db_cleanup_orphans`（FR-66、仕様決定 CQ）。孤児行（参照切れの
/// videos / playlist_items / favorites / watch_later）を削除する。
/// 戻り値は削除した行数。
#[tauri::command]
pub async fn db_cleanup_orphans(db: State<'_, Db>) -> Result<u64, UiError> {
    let db = db.inner().clone();
    Ok(tokio::task::spawn_blocking(move || db.db_cleanup_orphans())
        .await
        .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))??)
}

/// `perf_mark` の戻り値（Phase 0 / Issue #236）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerfMarkResponse {
    pub enabled: bool,
    pub m6_items: Option<usize>,
    pub m6_runs: Option<usize>,
}

/// Phase 0 計測フック（Issue #236 / M3・M6）。
/// `YB_PERF_LOG=1` 指定時のみ起動・描画の経過ミリ秒を記録し、M6 自動計測設定を返す。
/// 未指定時は即座に `enabled: false` を返す。
#[tauri::command]
pub fn perf_mark(phase: String, client_ms: Option<f64>) -> PerfMarkResponse {
    if !crate::util::perf::enabled() {
        return PerfMarkResponse {
            enabled: false,
            m6_items: None,
            m6_runs: None,
        };
    }
    crate::util::perf::log_startup_phase(&phase, crate::util::perf::elapsed_ms(), client_ms);
    let m6_items = if phase == "dom_content_loaded" {
        std::env::var("YB_PERF_M6_ITEMS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
    } else {
        None
    };
    let m6_runs = m6_items.map(|_| {
        std::env::var("YB_PERF_M6_RUNS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(5)
    });
    PerfMarkResponse {
        enabled: true,
        m6_items,
        m6_runs,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_protected_settings_matches_domain_constants() {
        let expected = [
            ytb_core::yt::SETTING_PO_TOKEN,
            ytb_core::yt::SETTING_YTDLP_PATH,
            ytb_core::mpv::SETTING_MPV_EXTRA_ARGS,
            ytb_core::deps::SETTING_SETUP_DEPS_SHOWN,
            ytb_core::ytapi::SETTING_YOUTUBE_API_KEY,
        ];
        assert_eq!(ytb_core::db::export::LOCAL_PROTECTED_SETTINGS, expected);
    }
}
