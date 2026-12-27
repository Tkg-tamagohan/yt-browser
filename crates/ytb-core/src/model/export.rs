//! エクスポート/インポート用のデータダンプ DTO。

use serde::{Deserialize, Serialize};

use super::Category;

/// データダンプのフォーマット版（FR-62、仕様決定 CM）。
/// 読み込み側はこの版だけを受理し、未知の版はエラーで拒否する。
pub const EXPORT_FORMAT_VERSION: u32 = 1;

/// `data_export` が書き出す JSON のルート（FR-62、仕様決定 CM）。
/// `channels` / `categories` / `settings` / `playlists`（＋項目）を
/// まとめて持つ（設計書 §3.1 のエクスポート形式）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportDump {
    /// フォーマット版。`EXPORT_FORMAT_VERSION` と一致するファイルだけを受理する。
    pub version: u32,
    pub exported_at: String,
    pub channels: Vec<ExportChannel>,
    pub categories: Vec<Category>,
    /// settings テーブルのキー/値ペア。
    pub settings: Vec<ExportSetting>,
    pub playlists: Vec<ExportPlaylist>,
}

/// `channels` テーブル 1 行分のダンプ（全列を保持する）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportChannel {
    pub channel_id: String,
    pub title: String,
    pub thumbnail_url: Option<String>,
    pub category_id: Option<i64>,
    pub subscribed_at: String,
    pub last_polled_at: Option<String>,
    pub rss_etag: Option<String>,
    pub rss_last_modified: Option<String>,
    pub backfill_videos_pos: i64,
    pub backfill_streams_pos: i64,
    pub backfill_shorts_pos: i64,
    /// 所属サービス識別子（`"youtube"` | `"twitch"`）。旧 v1 ダンプは省略可（`channel_id` から補完）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// サービス内ハンドル（Twitch の場合は小文字 `login`）。旧 v1 ダンプは省略可。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
}

/// `settings` テーブル 1 行分のダンプ。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSetting {
    pub key: String,
    pub value: String,
}

/// `playlists` 1 行分とその項目のダンプ。
/// 項目は表示メタ（タイトル等）も一緒に持ち、復元時に `videos` 台帳へ
/// 補完登録して一覧の JOIN 表示が成立するようにする（暫定解釈）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportPlaylist {
    pub id: i64,
    pub name: String,
    pub sort_order: i64,
    pub items: Vec<ExportPlaylistItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_list_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
}

/// `playlist_items` 1 行分のダンプ（表示メタ付き）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportPlaylistItem {
    pub video_id: String,
    pub position: i64,
    /// `videos` 台帳の表示メタ。無い環境へ復元するときの補完用。
    pub title: Option<String>,
    pub channel_id: Option<String>,
    pub channel_title: Option<String>,
    pub thumbnail_url: Option<String>,
}
