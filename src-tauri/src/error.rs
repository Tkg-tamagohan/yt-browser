//! UI へ返すエラーの直列化形式（技術方針 L）。
//! モジュール境界の thiserror enum を commands 層で `{ code, message }` に畳み込む。

use serde::Serialize;

/// フロントエンドへ返すエラー。`{ code, message }` に直列化される。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiError {
    pub code: String,
    pub message: String,
}

impl UiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// 入力検証エラー。コマンド引数の検証に使う。
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }

    /// サーバ側の内部不整合。UI 側の分岐を持たない汎用エラー。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl From<ytb_core::db::DbError> for UiError {
    fn from(e: ytb_core::db::DbError) -> Self {
        Self::new("db", e.to_string())
    }
}

impl From<ytb_core::mpv::MpvError> for UiError {
    fn from(e: ytb_core::mpv::MpvError) -> Self {
        // コードは UI 側の分岐用に細分する（未導入/ソケット不成立/IPC/対象なし）
        let code = match &e {
            ytb_core::mpv::MpvError::Spawn(_) => "mpv_spawn",
            ytb_core::mpv::MpvError::SocketTimeout => "mpv_socket_timeout",
            ytb_core::mpv::MpvError::Ipc(_) => "mpv_ipc",
            ytb_core::mpv::MpvError::NoSuchInstance(_) => "mpv_no_instance",
            ytb_core::mpv::MpvError::InvalidGeometry(_) => "mpv_invalid_geometry",
            ytb_core::mpv::MpvError::NotPip(_) => "mpv_not_pip",
            ytb_core::mpv::MpvError::MpvTooOld(_) => "mpv_too_old",
            ytb_core::mpv::MpvError::WindowNotReady(_) => "mpv_window_not_ready",
            ytb_core::mpv::MpvError::UnsupportedWindowing(_) => "mpv_windowing_unsupported",
            ytb_core::mpv::MpvError::ForegroundFailed(_) => "mpv_foreground_failed",
        };
        Self::new(code, e.to_string())
    }
}

impl From<ytb_core::feed::FeedError> for UiError {
    fn from(e: ytb_core::feed::FeedError) -> Self {
        let code = match &e {
            ytb_core::feed::FeedError::NotFound => "feed_not_found",
            ytb_core::feed::FeedError::Db(_) => "db",
            _ => "feed",
        };
        Self::new(code, e.to_string())
    }
}

impl From<ytb_core::yt::YtError> for UiError {
    fn from(e: ytb_core::yt::YtError) -> Self {
        let code = match &e {
            ytb_core::yt::YtError::NotFound => "ytdlp_not_found",
            ytb_core::yt::YtError::Timeout => "ytdlp_timeout",
            _ => "ytdlp",
        };
        Self::new(code, e.to_string())
    }
}

impl From<ytb_core::diag::DiagError> for UiError {
    fn from(e: ytb_core::diag::DiagError) -> Self {
        Self::new("diag_export", e.to_string())
    }
}

impl From<ytb_core::innertube::InnerTubeError> for UiError {
    fn from(e: ytb_core::innertube::InnerTubeError) -> Self {
        let code = match &e {
            ytb_core::innertube::InnerTubeError::Http(_)
            | ytb_core::innertube::InnerTubeError::Json(_) => "innertube_http",
            ytb_core::innertube::InnerTubeError::Status(_) => "innertube_status",
            ytb_core::innertube::InnerTubeError::CfgMissing(_) => "innertube_cfg",
        };
        Self::new(code, e.to_string())
    }
}

impl From<ytb_core::workflow::WorkflowError> for UiError {
    fn from(e: ytb_core::workflow::WorkflowError) -> Self {
        match e {
            ytb_core::workflow::WorkflowError::InvalidInput(msg) => Self::invalid_input(msg),
            ytb_core::workflow::WorkflowError::Db(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::Mpv(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::Yt(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::Feed(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::InnerTube(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::Diag(e) => Self::from(e),
            ytb_core::workflow::WorkflowError::Internal(msg) => Self::internal(msg),
        }
    }
}
