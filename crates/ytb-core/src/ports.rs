//! UI ホスト（GPUI）と `ytb-core` ドメイン層を疎結合につなぐポート定義。
//!
//! 下位共有層に配置することで、ドメイン層の各モジュールが相互循環を起こさずに
//! イベント送出・デスクトップ通知・ポップアップ窓閉鎖・モニター列挙へアクセスできる。

use std::sync::Arc;

use crate::model::{
    ChatEvent, ChatReset, ChatStatus, FeedNewItems, FeedReadUpdated, FeedStatus, LiveWaitChanged,
    LiveWaitStatus, OpenUrlItem, PlayerEnded, PlayerState, Playlist, SegmentsPayload,
    SettingChanged, SkippedPayload,
};

/// アプリケーション全体で送受信する型付きイベント（CORE-OPT-10 / GPUI-POST-02）。
///
/// `Arc<AppEvent>` としてブロードキャストすることで、`serde_json::Value` の往復変換を排しつつ
/// 複数購読者（メイン窓・チャットポップアップ等）へゼロコピー共有する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTransportAction {
    /// 次のトラック / キュー項目へ進む要求。
    Next,
    /// 前のトラック / キュー項目へ戻る要求。
    Previous,
}

/// `ytb-player` 窓の UI 操作からホスト（`ytb-gpui`）へ委譲するアクション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerWindowAction {
    /// 現在フレームのスクリーンショット保存要求。
    Screenshot,
    /// 指定した yt-dlp 画質式への切替要求。
    SetQuality { format: String },
    /// ループモードの巡回要求（なし → 全体 → 1 項目 → なし）。
    CycleLoop,
    /// タイトル付き視聴リンクのクリップボードコピー要求。
    CopyLink,
    /// 現在再生位置へのブックマーク追加要求。
    AddBookmark,
    /// チャットポップアウトウィンドウの起動・前面化要求。
    ChatPopout,
}

/// アプリケーション全体で送受信する型付きイベント（CORE-OPT-10 / GPUI-POST-02）。
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// `app://open_url`: カスタムスキーム URL の配送。
    OpenUrl(OpenUrlItem),
    /// `player://state`: 再生インスタンスの現在状態スナップショット。
    PlayerState(PlayerState),
    /// `player://ended`: 再生終端（継続再生・エラー詳細・自動クローズ含む）。
    PlayerEnded(PlayerEnded),
    /// `player://closed`: 手動クローズによるインスタンス消滅。
    PlayerClosed { instance_id: u32 },
    /// `player://restarted`: ウォッチドッグによる mpv 自動再起動通知。
    PlayerRestarted {
        instance_id: u32,
        video_id: String,
        attempt: Option<u32>,
    },
    /// `player://media_action`: OS メディアコントロール（SMTC 等）からの次曲・前曲要求。
    PlayerMediaAction {
        instance_id: u32,
        action: MediaTransportAction,
    },
    /// `player://window_action`: 再生窓 UI からホスト（GPUI）へ委譲する操作要求。
    PlayerWindowAction {
        instance_id: u32,
        action: PlayerWindowAction,
    },
    /// `livewait://changed`: ライブ待機一覧の変更。
    LiveWaitChanged(LiveWaitChanged),
    /// `livewait://status`: ライブ待機の開始・終了・劣化通知。
    LiveWaitStatus(LiveWaitStatus),
    /// `library://playlists_changed`: プレイリスト作成・インポート等の変更通知。
    LibraryPlaylistsChanged(Option<Playlist>),
    /// `feed://new_items`: フィード新着件数通知。
    FeedNewItems(FeedNewItems),
    /// `feed://status`: フィード取得のステータス通知。
    FeedStatus(FeedStatus),
    /// `feed://kind_updated`: 動画種別（Shorts 等）の確定通知。
    FeedKindUpdated(FeedNewItems),
    /// `feed://read_updated`: 自動既読による既読状態更新通知。
    FeedReadUpdated(FeedReadUpdated),
    /// `sponsor://segments`: SponsorBlock 区間一覧の取得完了通知。
    SponsorSegments(SegmentsPayload),
    /// `sponsor://skipped`: SponsorBlock 区間のスキップまたは通知発火。
    SponsorSkipped(SkippedPayload),
    /// `chat://message`: ライブチャット／リプレイの新着バッチ。
    ChatMessage(Vec<ChatEvent>),
    /// `chat://status`: チャットポーラー／NG パターンの状態通知。
    ChatStatus(ChatStatus),
    /// `chat://reset`: リプレイシーク等に伴うチャットバッファ初期化通知。
    ChatReset(ChatReset),
    /// `chat://open_panel`: チャットポップアップからメイン窓パネルへ戻す要求。
    ChatOpenPanel { instance_id: u32, video_id: String },
    /// `settings://changed`: 設定変更の差分通知（秘匿キーは空文字へ伏せ字済み）。
    SettingsChanged(SettingChanged),
}

impl AppEvent {
    /// 診断・テスト向けの論理イベント名を返す。
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::OpenUrl(_) => "app://open_url",
            Self::PlayerState(_) => "player://state",
            Self::PlayerEnded(_) => "player://ended",
            Self::PlayerClosed { .. } => "player://closed",
            Self::PlayerRestarted { .. } => "player://restarted",
            Self::PlayerMediaAction { .. } => "player://media_action",
            Self::PlayerWindowAction { .. } => "player://window_action",
            Self::LiveWaitChanged(_) => "livewait://changed",
            Self::LiveWaitStatus(_) => "livewait://status",
            Self::LibraryPlaylistsChanged(_) => "library://playlists_changed",
            Self::FeedNewItems(_) => "feed://new_items",
            Self::FeedStatus(_) => "feed://status",
            Self::FeedKindUpdated(_) => "feed://kind_updated",
            Self::FeedReadUpdated(_) => "feed://read_updated",
            Self::SponsorSegments(_) => "sponsor://segments",
            Self::SponsorSkipped(_) => "sponsor://skipped",
            Self::ChatMessage(_) => "chat://message",
            Self::ChatStatus(_) => "chat://status",
            Self::ChatReset(_) => "chat://reset",
            Self::ChatOpenPanel { .. } => "chat://open_panel",
            Self::SettingsChanged(_) => "settings://changed",
        }
    }
}

/// アプリケーションイベントの送出先（GPUI イベントバス等を抽象化）。
pub trait EventSink: Send + Sync {
    /// 型付きイベントを `Arc<AppEvent>` として送出する。
    fn emit(&self, event: Arc<AppEvent>);

    /// バックグラウンド要因（ライブ待機の自動再生や deep link 等）により
    /// UI ホストのサスペンド復帰が必要なときに呼ぶ。既定実装は何もしない。
    fn wake_host(&self) {}
}

/// 型付きイベントを `Arc<AppEvent>` へ包んで `EventSink::emit` へ送出するヘルパ。
pub fn emit_event(sink: &dyn EventSink, event: AppEvent) {
    sink.emit(Arc::new(event));
}

/// テストやヘッドレス実行向けの何もしない `EventSink`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: Arc<AppEvent>) {}
}

/// デスクトップ通知の送出ポート（`feed` の新着通知で利用）。
pub trait NotifierPort: Send + Sync {
    /// タイトルと本文で OS 通知を 1 件送出する。失敗は実装側でログに留める。
    fn notify(&self, title: &str, body: &str);
}

/// テストやヘッドレス実行向けの何もしない `NotifierPort`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotifier;

impl NotifierPort for NoopNotifier {
    fn notify(&self, _title: &str, _body: &str) {}
}

/// チャットポップアップ窓の閉鎖ポート（`chat::popup` / `chat::poller` で利用）。
pub trait PopupWindowPort: Send + Sync {
    /// 指定動画のチャットポップアップ窓が開いていれば閉じる。存在しなければ何もしない。
    fn close_popup(&self, video_id: &str);
}

/// テストやヘッドレス実行向けの何もしない `PopupWindowPort`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPopupWindow;

impl PopupWindowPort for NoopPopupWindow {
    fn close_popup(&self, _video_id: &str) {}
}

/// 接続中モニターの一覧取得ポート（`mpv::manager` の `--screen` 解決・再生窓整列で利用）。
pub trait MonitorProvider: Send + Sync {
    /// 現在接続中モニターの表示名一覧を返す（列挙失敗時は `None`）。
    fn monitor_names(&self) -> Option<Vec<Option<String>>>;

    /// 現在接続中モニターの詳細一覧（座標・解像度・プライマリ）を返す。
    fn list_monitors(&self) -> Vec<crate::model::MonitorInfo> {
        Vec::new()
    }

    /// 指定ネイティブ窓 ID（Windows では HWND）が現在表示中のモニター情報を返す。
    /// 取得できない場合や非対応環境では `None` を返す。
    fn monitor_for_window_id(&self, _window_id: u64) -> Option<crate::model::MonitorInfo> {
        None
    }
}

/// テストやヘッドレス実行向けの何もしない `MonitorProvider`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMonitorProvider;

impl MonitorProvider for NoopMonitorProvider {
    fn monitor_names(&self) -> Option<Vec<Option<String>>> {
        None
    }
}
