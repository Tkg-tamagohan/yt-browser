//! UI 非依存の共通ワークフロー（`ytb-gpui` 等のシェル層が呼び出すオーケストレーション層）。
//!
//! 3 層一方向依存（上位層 → ドメイン層 → 下位共有層）に従い、
//! `workflow` は既存ドメインモジュール（`mpv`・`yt`・`ytapi`・`innertube`・`feed`・`filter`）
//! と下位共有層（`db`・`model`・`util`・`ports`）を一方向に組み合わせる。
//! 兄弟サブモジュール間の相互参照は持たない。

pub mod bookmark;
pub mod channel;
pub mod chat;
pub mod diag;
pub mod discovery;
pub mod feed;
pub mod filter;
pub mod library;
pub mod livewait;
pub mod player;
pub mod playlist;
pub mod queue;
pub mod system;
pub mod twitch;

use thiserror::Error;

use crate::db::Db;
use crate::model::{VideoRef, MAX_PLAYLIST_NAME_LEN};

/// 動画フィールド文字列（タイトル等）の上限文字数。
pub const MAX_VIDEO_FIELD_LEN: usize = 1024;

/// 共通ワークフローが返す構造化エラー。
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Db(#[from] crate::db::DbError),
    #[error(transparent)]
    Mpv(#[from] crate::mpv::MpvError),
    #[error(transparent)]
    Yt(#[from] crate::yt::YtError),
    #[error(transparent)]
    Feed(#[from] crate::feed::FeedError),
    #[error(transparent)]
    InnerTube(#[from] crate::innertube::InnerTubeError),
    #[error(transparent)]
    Diag(#[from] crate::diag::DiagError),
    #[error(transparent)]
    TwitchAuth(#[from] crate::twitch::auth::TwitchAuthError),
    #[error(transparent)]
    TwitchSession(#[from] crate::twitch_session::TwitchSessionError),
    #[error("{0}")]
    Internal(String),
}

impl WorkflowError {
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

/// `settings://changed` イベント送出時に暗号化対象のローカル機微設定キーを空文字へ伏せる。
pub(crate) fn mask_setting_event_value(key: &str, value: String) -> String {
    if crate::db::export::is_encrypted_local_setting(key) {
        String::new()
    } else {
        value
    }
}

/// 同期 DB 呼び出しを `tokio::task::spawn_blocking` 上で実行する共通ヘルパ。
pub(crate) async fn run_db<T, F>(db: &Db, f: F) -> Result<T, WorkflowError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> Result<T, WorkflowError> + Send + 'static,
{
    let db = db.clone();
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| WorkflowError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// 入力（YouTube / Twitch の URL または正規化済みメディア ID）を永続化 ID へ正規化する。
pub fn parse_video_id(input: &str) -> Result<String, WorkflowError> {
    let trimmed = input.trim();
    if trimmed.chars().any(char::is_control) {
        return Err(WorkflowError::invalid_input(
            "YouTube / Twitch の動画 URL または有効なメディア ID を入力してください",
        ));
    }
    if let Some(id) = crate::model::MediaId::parse(trimmed) {
        return Ok(id.to_string());
    }
    if let Some(id) = crate::model::MediaId::parse_url(trimmed) {
        return Ok(id.to_string());
    }
    Err(WorkflowError::invalid_input(
        "YouTube / Twitch の動画 URL または有効なメディア ID を入力してください",
    ))
}

/// プレイリスト名の検証（トリム・非空・長さ）。
pub fn validate_playlist_name(name: &str) -> Result<String, WorkflowError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(WorkflowError::invalid_input("プレイリスト名が空です"));
    }
    if name.chars().count() > MAX_PLAYLIST_NAME_LEN {
        return Err(WorkflowError::invalid_input(format!(
            "プレイリスト名が長すぎます（{MAX_PLAYLIST_NAME_LEN} 文字上限）"
        )));
    }
    Ok(name.to_string())
}

/// `VideoRef` の入力検証と動画 ID 正規化。
pub fn validate_video_ref(v: &VideoRef) -> Result<String, WorkflowError> {
    let id = parse_video_id(&v.video_id)?;
    if v.title.chars().count() > MAX_VIDEO_FIELD_LEN {
        return Err(WorkflowError::invalid_input("タイトルが長すぎます"));
    }
    Ok(id)
}
