//! プレイヤー系コマンド（設計書 §3.1）。

use super::parse_video_id;
use std::sync::Arc;

use crate::error::UiError;
use tauri::{AppHandle, Manager, State};
use ytb_core::db::Db;
use ytb_core::model::{AudioDevice, PlayerAction, PlayerState, QueueArmItem};
use ytb_core::mpv::{list_audio_devices, PlayerManager};
use ytb_core::workflow;

/// `play_video`（設計書 §3.1）。`video_id` は URL 各形式も受け取り正規化する。
/// `resume` が true のとき、未完了の履歴位置から再開する。
/// `pip` は省略時に設定 `pip.default`（未設定は PiP 既定）で解決し、
/// 明示の `true` / `false` は強制 PiP / 強制通常窓として既定に優先する
/// （設計書 §4.5、仕様決定 AJ）。
/// `format` はインスタンス別の画質式。起動時画質の解決順は
/// 「インスタンス別指定 > PiP なら `pip.quality.format` > `quality.format`」
/// （仕様決定 W・X、実装レベル細目「PiP 画質の解決順」）。
#[tauri::command]
pub async fn play_video(
    video_id: String,
    resume: bool,
    pip: Option<bool>,
    format: Option<String>,
    start_sec: Option<f64>,
    players: State<'_, Arc<PlayerManager>>,
    db: State<'_, Db>,
) -> Result<u32, UiError> {
    workflow::player::play_video(
        &video_id,
        resume,
        pip,
        format.as_deref(),
        start_sec,
        players.inner(),
        db.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `player_switch`（FR-26）。稼働中インスタンスの再生内容を別動画へ
/// 読み替える。実行中のプレイリストキューへ「ここから連続再生」で
/// 再開始したとき、新しいインスタンスを起こさず同じ mpv へ引き継ぐ
/// （セッション引き継ぎ。窓位置を保つ）。開始位置の解決順は
/// `play_video` と同じ（明示 `start_sec` > URL の `t=`/`start=` >
/// `resume` が true なら履歴位置 > 0）。
#[tauri::command]
pub async fn player_switch(
    instance_id: u32,
    video_id: String,
    resume: bool,
    start_sec: Option<f64>,
    players: State<'_, Arc<PlayerManager>>,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    workflow::player::player_switch(
        instance_id,
        &video_id,
        resume,
        start_sec,
        players.inner(),
        db.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `player_list`。稼働中インスタンスのスナップショット一覧を返す。
/// ページ再読み込み後にカードを復元するため、イベントだけでは
/// 再通知されない一時停止中インスタンスの状態もここで拾う。
#[tauri::command]
pub fn player_list(players: State<'_, Arc<PlayerManager>>) -> Vec<PlayerState> {
    players.list()
}

/// `player_control`（設計書 §3.1）。操作は `PlayerAction` のタグ付き列挙で受け取る。
#[tauri::command]
pub async fn player_control(
    instance_id: u32,
    action: PlayerAction,
    players: State<'_, Arc<PlayerManager>>,
) -> Result<(), UiError> {
    players
        .control(instance_id, &action)
        .await
        .map_err(UiError::from)
}

/// `audio_device_list`（FR-32、仕様決定 BA）。mpv が列挙する
/// 音声出力デバイスを `{name, description}` 列で返す。
/// mpv が見つからない場合はエラー、列挙失敗・パース不能は空列として返し
/// フロント側の直接入力フォールバックに委ねる。
#[tauri::command]
pub async fn audio_device_list() -> Result<Vec<AudioDevice>, UiError> {
    Ok(list_audio_devices().await?)
}

/// `player_screenshot`（FR-38、仕様決定 BN）。再生中のフレームを字幕込み
/// PNG でアプリデータ配下 `screenshots/` へ保存し、保存先のフルパスを返す。
/// ファイル名は `ytb-<videoId>-<yyyymmddHHMMSS>.png`（ローカル時刻）。
/// 「フォルダを開く」はフロント側が opener プラグインで行う。
#[tauri::command]
pub async fn player_screenshot(
    instance_id: u32,
    app: AppHandle,
    players: State<'_, Arc<PlayerManager>>,
    db: State<'_, Db>,
) -> Result<String, UiError> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| UiError::internal(format!("アプリデータディレクトリを取得できません: {e}")))?
        .join("screenshots");
    let path =
        workflow::player::player_screenshot(instance_id, &dir, players.inner(), db.inner()).await?;
    Ok(path.to_string_lossy().into_owned())
}

/// `player_close`（設計書 §3.1）。
#[tauri::command]
pub async fn player_close(
    instance_id: u32,
    players: State<'_, Arc<PlayerManager>>,
) -> Result<(), UiError> {
    players.close(instance_id).await.map_err(UiError::from)
}

/// `player_set_queue`（設計書 §3.1、FR-10、仕様決定 S・AD・BK）。
/// 連続再生の武装キューを登録する。`items` は今後再生する項目
/// （`uid`＋`video_id` の対）の順序列。`video_id` は URL 各形式も
/// 受け取り正規化する。`uid` はフロント側のキュー項目 ID で、
/// 継続時に `player://ended` の `continued_uid` としてそのまま返す
/// （BG-10、仕様決定 BK。uid 照合により同一動画の連続登録でも
/// キュー位置がずれない）。`loop_all` が true のとき取り出し分を
/// 末尾へ戻して巡回する。空列は武装の解除。
/// `base_seq` はフロントが計画した時点の取り出し世代。指定時は世代が
/// 一致するときだけ置き換え、食い違い（その間に別項目を取り出した）では
/// 適用せず false を返す。戻り値は「置き換えを適用したか」。
#[tauri::command]
pub async fn player_set_queue(
    instance_id: u32,
    items: Vec<QueueArmItem>,
    loop_all: bool,
    base_seq: Option<u64>,
    players: State<'_, Arc<PlayerManager>>,
) -> Result<bool, UiError> {
    let items = items
        .into_iter()
        .map(|i| {
            parse_video_id(&i.video_id).map(|video_id| QueueArmItem {
                uid: i.uid,
                video_id,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    players
        .set_queue(instance_id, items, loop_all, base_seq)
        .await
        .map_err(UiError::from)
}
