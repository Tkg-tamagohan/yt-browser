//! Phase 4-3a/4-3b 共通シェル・`SetupWizard`・再生画面 `/`・プレイヤーカード・統合 `QueuePanel`。
//!
//! - 最小幅 600px で 1 行に収まるナビ 6 項目（再生・フィード・検索・ライブラリ・設定・キュー開閉）
//! - 初回セットアップ `SetupWizard`（`setup.deps_shown` + `deps_status` + 「はじめる」保存）
//! - 通知トースト（自動消去・手動 `×`・アクションボタン）＋原因別 7 カテゴリ再生エラー通知（12 秒）
//! - deep link（`PendingOpenUrls::drain()` + `app://open_url`、`seq` 重複排除、動画再生・プレイリスト取込・キュー追加・プレイリスト追加）
//! - 再生画面 `/`（URL/ID 入力、150ms デバウンス＋世代管理レジュームヒント、`db_status`、`ytdlp_status`/`ytdlp_update`）
//! - プレイヤーカード本体（`player_list` 同期、再生/停止/終了、音量/速度、1 コマ進み/戻り、自前 `SeekBar`＋SponsorBlock、画質/字幕、ループ 3 状態、A-B リピート、ブックマーク、キュー開閉、再生窓一括整列＋前面化、スクショ、リンクコピー、チャンネル購読、`DescPanel`）
//! - 統合 `QueuePanel`（一時キュー・プレイリストキュー群・待機タブ・ブックマークタブ）

mod chat;
mod chrome;
mod events;
mod feed;
mod init;
mod library;
mod overlays;
mod perf;
pub(crate) use perf::{UiFramePerfGuard, UiFramePerfHandle};
mod player;
mod queue;
mod scroll;
mod search;
mod settings;
mod settings_mgmt;
#[cfg(test)]
mod tests_integration;
mod updater;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, AnyWindowHandle, Context, Entity, FocusHandle, Focusable, IntoElement,
    MouseButton, Render, ScrollHandle, SharedString, Subscription, Task, UniformListScrollHandle,
    Window, WindowHandle,
};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, oneshot};
use ytb_core::chat::ChatPoller;
use ytb_core::db::Db;
use ytb_core::deep_link::PendingOpenUrls;
use ytb_core::deps::managed::InstallCancel;
use ytb_core::feed::FeedPoller;
use ytb_core::filter::NgMatcher;
use ytb_core::innertube::InnerTube;
use ytb_core::livewait::LiveWaitPoller;
use ytb_core::metaresolve::MetaResolver;
use ytb_core::model::{
    AudioDevice, DepStatus, FeedItem, LiveWait, PlayerState, PlayingChannel, Playlist,
    VideoBookmark, VideoRef, WatchHistory, YtDlpStatus,
};
use ytb_core::mpv::PlayerManager;
use ytb_core::ports::{AppEvent, EventSink, MonitorProvider, NotifierPort};
use ytb_core::twitch::auth::TwitchAuthClient;
use ytb_core::util::http::HttpClients;
use ytb_core::workflow;
use ytb_core::yt::YtDlpResolver;
use ytb_core::ytapi::YtApi;

use crate::components::button::ButtonVariant;
use crate::components::modal::{modal_overlay, DismissModal, ModalAction};
use crate::components::related_panel::RelatedPanelState;
use crate::components::scrollbar::{
    autoscroll_capture_layer, autoscroll_overlay, wrap_scroll_flex1, AutoScrollController,
    ScrollTargetKey, ScrollablePane, ScrollbarSource, VerticalScrollbarView,
};
use crate::components::seek_bar::SeekBar;
use crate::components::text_input::TextInput;
use crate::components::toast::ToastOverlayView;
use crate::components::video_context_menu::{render_video_context_menu, VideoContextMenuCallbacks};
use crate::components::video_row::ThumbnailTracker;
use crate::i18n::{t, Language};
use crate::image_cache::{ImageCache, ImageDecoder};
use crate::logic::ab::AbStore;
use crate::logic::bookmark::BookmarkEditState;
use crate::logic::deeplink::{OpenTarget, SeqDeduper};
use crate::logic::deps_install::{DepsInstallState, ManagedToolOverrides};
use crate::logic::feed::FeedKindFilter;
use crate::logic::library::LibraryTab;
use crate::logic::queue::{
    ArmTarget, PendingQueueAdd, PersistJob, QueueKey, QueuePanelSideTab, QueueStore,
    SavePlaylistInputState,
};
use crate::logic::seek::SponsorSegment;
use crate::logic::settings::UnsavedLeaveModalFocusState;
use crate::logic::settings_mgmt::{NoticeHistoryStore, OpsConfirmAction};
use crate::logic::shell_notify::{QueuePanelSurface, ShellTab};
use crate::logic::shortcuts::{LibraryShortcutTab, ShortcutRowKey};
use crate::logic::updater::{UpdateModalFocusState, UpdateState};
use crate::logic::video_actions::{fallback_thumbnail_url, initial_thumbnail_url};
use crate::nav_icons;
use crate::pages::chat_popup::ChatPopupView;
use crate::pages::feed::{
    feed_is_narrow_layout, render_feed_dropdown_overlay, FeedDropdownCallbacks, FeedPageState,
};
use crate::pages::library::LibraryPageState;
use crate::pages::search::SearchPageState;
use crate::pages::settings::SettingsPageState;
use crate::platform::paths::AppPaths;
use crate::theme::{Density, Theme, ThemeMode, UiFontFamily};

const NORMAL_TOAST_DURATION: Duration = Duration::from_secs(6);
const SETTING_WINDOW_SCREEN: &str = "window.screen";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavTab {
    Play,
    Feed,
    Search,
    Library,
    Settings,
}

impl NavTab {
    const ALL: [NavTab; 5] = [
        NavTab::Play,
        NavTab::Feed,
        NavTab::Search,
        NavTab::Library,
        NavTab::Settings,
    ];

    fn label_key(self) -> &'static str {
        match self {
            NavTab::Play => "nav.play",
            NavTab::Feed => "nav.feed",
            NavTab::Search => "nav.search",
            NavTab::Library => "nav.library",
            NavTab::Settings => "nav.settings",
        }
    }

    fn icon_path(self, active: bool) -> &'static str {
        match (self, active) {
            (NavTab::Play, false) => nav_icons::PLAYER,
            (NavTab::Play, true) => nav_icons::PLAYER_FILLED,
            (NavTab::Feed, false) => nav_icons::FEED,
            (NavTab::Feed, true) => nav_icons::FEED_FILLED,
            (NavTab::Search, false) => nav_icons::SEARCH,
            (NavTab::Search, true) => nav_icons::SEARCH_FILLED,
            (NavTab::Library, false) => nav_icons::LIBRARY,
            (NavTab::Library, true) => nav_icons::LIBRARY_FILLED,
            (NavTab::Settings, false) => nav_icons::SETTINGS,
            (NavTab::Settings, true) => nav_icons::SETTINGS_FILLED,
        }
    }

    pub(super) const fn to_shell_tab(self) -> ShellTab {
        match self {
            NavTab::Play => ShellTab::Play,
            NavTab::Feed => ShellTab::Feed,
            NavTab::Search => ShellTab::Search,
            NavTab::Library => ShellTab::Library,
            NavTab::Settings => ShellTab::Settings,
        }
    }
}

/// 独立チャットポップアップ窓のクローズハンドラ登録抽象（上位層 `adapters` への逆参照を防ぐ）。
pub trait PopupWindowRegistry: Send + Sync {
    fn register_popup(&self, video_id: &str, close_fn: Box<dyn Fn() + Send + Sync>);
    fn unregister_popup(&self, video_id: &str);
}

/// 独立サブウィンドウ向けにコアイベントバスを新規購読するためのファクトリ関数。
pub type EventSubscribeFn = Arc<dyn Fn() -> broadcast::Receiver<Arc<AppEvent>> + Send + Sync>;

/// シェル構築時に渡す依存一式。
pub struct ShellInit {
    pub db: Db,
    pub paths: AppPaths,
    pub rt_handle: TokioHandle,
    pub http_clients: HttpClients,
    pub players: Arc<PlayerManager>,
    pub chat_poller: Arc<ChatPoller>,
    pub popup_registry: Arc<dyn PopupWindowRegistry>,
    pub subscribe_events: EventSubscribeFn,
    pub ytdlp_resolver: YtDlpResolver,
    pub ytapi: Arc<YtApi>,
    pub twitch_auth: TwitchAuthClient,
    pub twitch_session: Arc<ytb_core::twitch_session::TwitchHelixSession>,
    pub innertube: Arc<InnerTube>,
    pub ng: Arc<NgMatcher>,
    pub feed_poller: Arc<FeedPoller>,
    pub meta_resolver: Arc<MetaResolver>,
    pub live_wait: Arc<LiveWaitPoller>,
    pub event_sink: Arc<dyn EventSink>,
    pub event_rx: broadcast::Receiver<Arc<AppEvent>>,
    pub pending_urls: Arc<PendingOpenUrls>,
    pub notifier: Arc<dyn NotifierPort>,
    pub monitor_provider: Arc<dyn MonitorProvider>,
    pub image_cache: ImageCache,
    pub initial_theme: ThemeMode,
    pub initial_density: Density,
    pub initial_ui_font: UiFontFamily,
    pub initial_lang: Language,
    pub ui_frame_perf: Option<UiFramePerfGuard>,
}

struct ChatPanelState {
    video_id: String,
    open: bool,
    scrollbar: Entity<VerticalScrollbarView>,
    view: Entity<chat::EmbeddedChatView>,
    flush_task: Option<Task<()>>,
}

enum CachedDescSegment {
    Text(SharedString),
    Url {
        text: SharedString,
        url: SharedString,
    },
    Seek {
        text: SharedString,
        seconds: f64,
    },
}

enum CachedDescLine {
    Blank,
    Segments(Vec<CachedDescSegment>),
}

struct PlayerCardEntry {
    state: PlayerState,
    seek_bar: Option<Entity<SeekBar>>,
    channel: Option<PlayingChannel>,
    channel_video_id: String,
    channel_req: u64,
    subscribing: bool,
    desc_open: bool,
    desc_loading: bool,
    desc_text: Option<String>,
    desc_parsed: Option<Vec<CachedDescLine>>,
    desc_error: Option<String>,
    desc_req: u64,
    desc_video_id: String,
    related: RelatedPanelState,
}

/// ショートカット移動時のスクロール先。
enum ShortcutScrollTarget {
    Related {
        instance_id: u32,
        row_idx: usize,
    },
    Feed {
        display_idx: usize,
    },
    Search {
        row_idx: usize,
    },
    Library {
        tab: LibraryShortcutTab,
        row_idx: usize,
    },
}

/// ショートカット `Enter` 時の再生ターゲット。
#[derive(Clone)]
enum ShortcutPlayTarget {
    Related(String),
    Feed(Box<FeedItem>),
    Search(String),
    Library(String),
}

/// ショートカットで走査可能な可視動画行の参照。
struct VisibleVideoRow {
    key: ShortcutRowKey,
    scroll_target: ShortcutScrollTarget,
    video: VideoRef,
    play_target: ShortcutPlayTarget,
}

/// M6（500 件フィード初回描画）ベンチマークの状態機械（`isolated_perf` 専用）。
struct M6BenchState {
    item_count: usize,
    total_runs: usize,
    completed_runs: usize,
    pending_next_frame: bool,
    phase: M6BenchPhase,
}

enum M6BenchPhase {
    HomeFrame,
    FeedData {
        started_at: Instant,
        data_ready_ms: Option<f64>,
    },
    FeedPainted,
}

/// 仮想リストの可視サムネイル保護範囲スナップショット。
///
/// 毎フレーム描画時の `ImageCache` 内部 `Mutex` ロックを回避するため、
/// 画面・`/library` サブタブ・選択プレイリスト・可視範囲・可視行サムネイル URL 列を
/// 軽量比較し、変化時のみ `ImageCache::set_protected_keys` を呼ぶ。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProtectedThumbScope {
    tab: NavTab,
    library_tab: Option<LibraryTab>,
    playlist_id: Option<i64>,
    range: std::ops::Range<usize>,
    urls: Vec<String>,
}

/// 世代＋可視範囲比較による `sync_protected_thumbnail_keys` 先行ガードキー。
///
/// 同一画面・同一データ世代・同一可視範囲のフレームでは URL 文字列配列の構築自体を
/// 完全にスキップし、`ImageCache` の `Mutex` 取得および毎フレーム確保をゼロにする。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProtectedThumbScopeKey {
    tab: NavTab,
    library_tab: Option<LibraryTab>,
    playlist_id: Option<i64>,
    generation: u64,
    range: std::ops::Range<usize>,
}

/// 動画行の描画と同一の解決規則（`is_valid_media_id` + `initial_thumbnail_url` + `fallback_thumbnail_url`）で
/// 保護対象サムネイル URL を `out` へ追加する（`ImageCache` ロックなし・非同期取得なし）。
fn push_protected_thumb_urls(out: &mut Vec<String>, video_id: &str, thumbnail_url: Option<&str>) {
    if !ytb_core::model::is_valid_media_id(video_id) {
        return;
    }
    let primary = initial_thumbnail_url(video_id, thumbnail_url);
    let fallback = fallback_thumbnail_url(video_id);
    if !primary.is_empty() {
        out.push(primary.clone());
    }
    if fallback != primary && !fallback.is_empty() {
        out.push(fallback);
    }
}

pub struct ShellView {
    main_window_handle: AnyWindowHandle,
    db: Db,
    paths: AppPaths,
    rt_handle: TokioHandle,
    http_clients: HttpClients,
    players: Arc<PlayerManager>,
    chat_poller: Arc<ChatPoller>,
    popup_registry: Arc<dyn PopupWindowRegistry>,
    subscribe_events: EventSubscribeFn,
    ytdlp_resolver: YtDlpResolver,
    ytapi: Arc<YtApi>,
    twitch_auth: TwitchAuthClient,
    twitch_session: Arc<ytb_core::twitch_session::TwitchHelixSession>,
    innertube: Arc<InnerTube>,
    ng: Arc<NgMatcher>,
    feed_poller: Arc<FeedPoller>,
    meta_resolver: Arc<MetaResolver>,
    live_wait: Arc<LiveWaitPoller>,
    event_sink: Arc<dyn EventSink>,
    _notifier: Arc<dyn NotifierPort>,
    monitor_provider: Arc<dyn MonitorProvider>,
    image_cache: ImageCache,
    thumb_decoder: ImageDecoder,
    thumb_notify_task: Option<Task<()>>,
    thumbs: ThumbnailTracker,
    protected_thumb_scope: Option<ProtectedThumbScope>,
    protected_thumb_scope_key: Option<ProtectedThumbScopeKey>,

    active_tab: NavTab,
    theme_mode: ThemeMode,
    theme: Theme,
    density: Density,
    pub(crate) ui_font: UiFontFamily,
    lang: Language,
    first_frame_logged: bool,

    // SetupWizard & 依存検出
    setup_open: bool,
    setup_focus: FocusHandle,
    setup_modal_focus_index: usize,
    deps_list: Vec<DepStatus>,
    deps_loading: bool,
    deps_req: u64,
    deps_install: DepsInstallState,
    deps_install_cancel: Option<InstallCancel>,
    deps_overrides: ManagedToolOverrides,

    // 再生画面 `/`
    play_input: Entity<TextInput>,
    resume_hint: Option<WatchHistory>,
    resume_req: u64,
    sponsor_show_segments: bool,
    db_schema_version: Option<u32>,
    db_error: Option<String>,
    ytdlp_status: Option<YtDlpStatus>,
    ytdlp_checking: bool,
    ytdlp_req: u64,
    ytdlp_updating: bool,

    // プレイヤーカード群・先着 SponsorBlock 区間キャッシュ・ライブチャット状態・個別画質指定集合
    cards: BTreeMap<u32, PlayerCardEntry>,
    format_overrides: HashSet<u32>,
    sponsor_segments: BTreeMap<u32, (String, Vec<SponsorSegment>)>,
    chat_panels: HashMap<u32, ChatPanelState>,
    chat_popups: Arc<Mutex<HashMap<String, WindowHandle<ChatPopupView>>>>,
    chat_popup_opening: HashSet<String>,
    pip_tile_busy: bool,
    audio_devices: Vec<AudioDevice>,
    audio_devices_loaded: bool,
    audio_devices_loading: bool,
    audio_devices_req: u64,

    // deep link 重複排除・初期化待機キュー
    deeplink_dedup: SeqDeduper,
    queue_init_done: bool,
    pending_queue_deeplinks: Vec<OpenTarget>,

    // Phase 4-3b キュー・ループ・A-B・ブックマーク・ライブ待機
    queue_store: QueueStore,
    queue_add_pending: VecDeque<PendingQueueAdd>,
    queue_add_in_flight: bool,
    queue_clear_gens: HashMap<QueueKey, u64>,
    arm_in_flight: HashSet<u32>,
    arm_pending: HashMap<u32, VecDeque<ArmTarget>>,
    persist_queue: VecDeque<PersistJob>,
    persist_in_flight: bool,
    persist_drain_waiters: Vec<oneshot::Sender<()>>,
    queue_starting: HashSet<QueueKey>,
    save_playlist: SavePlaylistInputState,
    save_playlist_input: Entity<TextInput>,

    ab_store: AbStore,
    ab_in_flight: HashSet<u32>,
    smtc_sync: crate::logic::smtc::SmtcMetaSyncCache,
    overlay_meta_sync: crate::logic::overlay_meta::OverlayMetaSyncCache,
    overlay_meta_pending: HashMap<u32, ytb_core::mpv::OverlayMetaUpdate>,
    overlay_meta_in_flight: HashSet<u32>,
    player_switch_in_flight: HashSet<u32>,

    bookmarks: Vec<VideoBookmark>,
    bookmarks_req: u64,
    bookmark_edit: BookmarkEditState,
    bookmark_label_input: Entity<TextInput>,

    live_waits: Vec<LiveWait>,
    live_wait_ids: HashSet<String>,
    live_waits_req: u64,
    tz_offset_minutes: i32,

    // Phase 4-3c 共有コンテキストメニュー・行アクション多重送信ガード・一覧ショートカット
    context_menu: overlays::ManagedVideoContextMenu,
    play_dropdown: Option<overlays::PlayDropdownState>,
    fav_in_flight: HashSet<String>,
    watch_later_in_flight: HashSet<String>,
    live_wait_in_flight: HashSet<String>,
    shortcuts_enabled: bool,
    shortcuts_req: u64,
    shortcut_selected: Option<ShortcutRowKey>,
    _keystroke_sub: Subscription,
    _window_activation_sub: Subscription,
    _escape_intercept_sub: Subscription,
    autoscroll: Entity<AutoScrollController>,
    main_scroll_handle: ScrollHandle,
    main_scrollbar: Entity<VerticalScrollbarView>,
    main_pane: Entity<ScrollablePane>,
    queue_items_scroll_handle: UniformListScrollHandle,
    queue_items_scrollbar: Entity<VerticalScrollbarView>,
    queue_items_pane: Entity<ScrollablePane>,
    queue_waits_scroll_handle: ScrollHandle,
    queue_waits_scrollbar: Entity<VerticalScrollbarView>,
    queue_waits_pane: Entity<ScrollablePane>,
    queue_bookmarks_scroll_handle: ScrollHandle,
    queue_bookmarks_scrollbar: Entity<VerticalScrollbarView>,
    queue_bookmarks_pane: Entity<ScrollablePane>,

    // Phase 4-4 購読フィード画面 `/feed`・Phase 4-5 検索画面 `/search`・Phase 4-6a ライブラリ画面 `/library`・Phase 4-8a 設定画面 `/settings`・再生時自動遷移・M6 ベンチマーク
    feed: FeedPageState,
    search: SearchPageState,
    library: LibraryPageState,
    settings: SettingsPageState,
    settings_leave_target: Option<NavTab>,
    settings_ops_confirm: Option<OpsConfirmAction>,
    settings_leave_modal_focus: FocusHandle,
    settings_leave_modal_focus_state: UnsavedLeaveModalFocusState,
    settings_leave_modal_focus_index: usize,
    settings_ops_confirm_focus_index: usize,
    // Phase 4-8c ネイティブ自動更新状態・更新モーダル遅延フォーカス
    app_update: UpdateState,
    update_modal_focus: FocusHandle,
    update_modal_focus_state: UpdateModalFocusState,
    update_modal_focus_index: usize,
    modal_prev_focus: Option<overlays::ModalPrevFocus>,
    mouse_down_prev_focus: Option<overlays::ModalPrevFocus>,
    confirm_unsaved: bool,
    ui_theme_req: u64,
    ui_density_req: u64,
    pub(crate) ui_font_req: u64,
    ui_lang_req: u64,
    confirm_unsaved_req: u64,
    sponsor_show_segments_req: u64,
    navigate_on_play: bool,
    navigate_on_play_req: u64,
    custom_quality_format: Option<String>,
    custom_quality_req: u64,
    m6_bench: Option<M6BenchState>,
    ui_frame_perf: Option<perf::UiFramePerfGuard>,

    // 通知トースト・セッション内通知履歴（上限 200 件）
    toast_overlay: Entity<ToastOverlayView>,
    notice_history: NoticeHistoryStore,
    // ナビタブ 5 件（Play / Feed / Search / Library / Settings）の Opt-in Tab フォーカスハンドル
    nav_tab_focus: [FocusHandle; 5],
    // 展開中プルダウンのキーボード操作（矢印・Enter/Space）用フォーカス・スクロールハンドル
    dropdown_focus: FocusHandle,
    dropdown_scroll_handle: ScrollHandle,
}

async fn fetch_video_action_snapshot(
    db: Db,
) -> Result<(HashSet<String>, Vec<Playlist>, HashSet<String>), workflow::WorkflowError> {
    let favs = workflow::library::favorite_list(&db).await?;
    let playlists = workflow::playlist::playlist_list(&db).await?;
    let watch_later = workflow::library::watch_later_list(&db).await?;
    let fav_ids: HashSet<String> = favs.into_iter().map(|f| f.video_id).collect();
    let wl_ids: HashSet<String> = watch_later.into_iter().map(|w| w.video_id).collect();
    Ok((fav_ids, playlists, wl_ids))
}

fn new_context_menu(input: Entity<TextInput>) -> overlays::ManagedVideoContextMenu {
    overlays::ManagedVideoContextMenu::new(input)
}

fn coalesce_core_event_batch(batch: Vec<Arc<AppEvent>>) -> Vec<Arc<AppEvent>> {
    events::coalesce_event_batch(batch)
}

/// 上部ナビバーを狭幅コンパクト配置へ切り替えるビューポート幅閾値（px）。
///
/// 最小幅 `600px` で英語 5 タブ＋`Queue (999)`＋3 フォントすべてを 1 行へ収めるため、
/// `720px` 未満で外側パディングと項目間隔を詰める。
pub(crate) const NAV_BAR_COMPACT_BREAKPOINT_PX: f32 = 720.0;

/// 上部ナビバーを狭幅コンパクト配置で描画すべきか判定する。
pub(crate) fn nav_bar_is_compact(viewport_width: f32) -> bool {
    viewport_width < NAV_BAR_COMPACT_BREAKPOINT_PX
}

/// 統合 `QueuePanel` の状態を通知判定用の表示面へ写像する。
pub(super) const fn queue_panel_surface_of(store: &QueueStore) -> QueuePanelSurface {
    if !store.panel_open {
        QueuePanelSurface::Closed
    } else {
        match store.panel_side_tab {
            None => QueuePanelSurface::QueueList,
            Some(QueuePanelSideTab::Waits) => QueuePanelSurface::Waits,
            Some(QueuePanelSideTab::Bookmarks) => QueuePanelSurface::Bookmarks,
        }
    }
}

impl ShellView {
    /// 統合 `QueuePanel` の現在の表示面を通知判定用の値へ写像する。
    pub(super) const fn queue_panel_surface(&self) -> QueuePanelSurface {
        queue_panel_surface_of(&self.queue_store)
    }

    /// 動画行ホバー時に投機的 VOD マニフェスト先読みを予約／キャンセルする。
    /// モーダル・ドロップダウン・動画コンテキストメニュー表示中は背面行のホバーによる通信を抑止する。
    pub(super) fn handle_video_row_hover(&self, video_id: &str, hovered: bool) {
        if hovered {
            if self.has_blocking_overlay_open() {
                return;
            }
            self.players.hover_prefetch_enter(video_id, &self.rt_handle);
        } else {
            self.players.hover_prefetch_leave(video_id);
        }
    }
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_frame_start = self.ui_frame_perf.as_ref().map(|_| Instant::now());
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            ytb_core::util::perf::log_startup_phase(
                "first_frame",
                ytb_core::util::perf::elapsed_ms(),
                None,
            );
        }

        // M6 フィード初回描画ベンチマーク（isolated_perf + YB_PERF_M6_ITEMS 時のみ稼働）
        if self.m6_bench.is_some() {
            self.advance_m6_benchmark(window, cx);
        }

        // LRU エビクト済みサムネイルの GPU テクスチャを UI スレッド上で解放する（アイドル起床なし）
        self.image_cache.flush_evicted_gpu(window, cx);

        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let viewport = window.viewport_size();
        let vp_w = f32::from(viewport.width);
        let vp_h = f32::from(viewport.height);
        let feed_wide = self.active_tab == NavTab::Feed
            && !feed_is_narrow_layout(vp_w, self.queue_store.panel_open);
        let fixed_scroll = feed_wide
            || self.active_tab == NavTab::Search
            || self.active_tab == NavTab::Library
            || self.active_tab == NavTab::Settings;

        // モーダル・ドロップダウン・コンテキストメニュー表示時、または対象ペインがアンマウントされた場合は即解除する
        if self.has_blocking_overlay_open()
            || self
                .autoscroll
                .read(cx)
                .active_target()
                .is_some_and(|key| !self.is_autoscroll_target_mounted(key, fixed_scroll))
        {
            self.cancel_autoscroll(cx);
        }
        self.reset_unmounted_scrollbars(fixed_scroll, cx);

        let body = match self.active_tab {
            NavTab::Play => self.render_play_tab(vp_w, cx).into_any_element(),
            NavTab::Feed => self.render_feed_tab(vp_w, vp_h, cx).into_any_element(),
            NavTab::Search => self.render_search_tab(vp_w, cx).into_any_element(),
            NavTab::Library => self.render_library_tab(vp_w, cx).into_any_element(),
            NavTab::Settings => self.render_settings_tab(vp_w, cx).into_any_element(),
        };

        let main_scroll = if fixed_scroll {
            div()
                .id("ytb-main-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .p(px(metrics.row_pad_y + 4.0))
                .child(body)
                .into_any_element()
        } else {
            let main_source = ScrollbarSource::Scroll(self.main_scroll_handle.clone());
            let scroll_div = div()
                .id("ytb-main-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.main_scroll_handle)
                .p(px(metrics.row_pad_y + 4.0))
                .child(body);
            wrap_scroll_flex1(
                scroll_div,
                "ytb-main-scroll-scrollbar",
                main_source,
                self.main_scrollbar.clone(),
                self.main_pane.clone(),
                theme,
                Some(self.autoscroll_bind(ScrollTargetKey::MainScroll, cx)),
                cx,
            )
            .into_any_element()
        };

        let mut main_area = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .child(main_scroll);
        if self.queue_store.panel_open {
            main_area = main_area.child(self.render_queue_panel(cx));
        }

        let mut root = div()
            .relative()
            .size_full()
            .bg(theme.bg)
            .text_color(theme.fg)
            .when_some(self.ui_font.gpui_font_family(), |el, f| el.font_family(f))
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.capture_mouse_down_prev_focus(window, cx);
                    window.blur(cx);
                    this.clear_all_text_input_marked_text(cx);
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|_this, _, window, cx| {
                    let entity = cx.entity().clone();
                    window.defer(cx, move |_window, cx| {
                        entity.update(cx, |this, _cx| {
                            this.mouse_down_prev_focus = None;
                        });
                    });
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _window, _cx| {
                    this.mouse_down_prev_focus = None;
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    this.mouse_down_prev_focus = None;
                    window.blur(cx);
                    this.clear_all_text_input_marked_text(cx);
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }),
            )
            .child(autoscroll_capture_layer(self.autoscroll.clone()))
            .child(self.render_nav_bar(vp_w, cx))
            .child(main_area);

        // `/` 再生タブのプルダウンオーバーレイ（スクロールクリップ回避のためルート直下へ配置）
        if self.active_tab == NavTab::Play {
            if let Some(dd) = self.play_dropdown {
                if let Some(overlay) = self.render_play_dropdown_overlay(dd, vp_w, vp_h, cx) {
                    root = root.child(overlay);
                }
            }
        }

        // `/feed` ドロップダウンオーバーレイ（スクロールクリップ回避のためルート直下へ配置）
        if self.active_tab == NavTab::Feed {
            if let Some(dd) = self.feed.dropdown.clone() {
                let e_sub_cat = cx.entity().clone();
                let e_chan_cat = cx.entity().clone();
                let e_ch_cat = cx.entity().clone();
                let e_f_cat = cx.entity().clone();
                let e_f_kind = cx.entity().clone();
                root = root.child(render_feed_dropdown_overlay(
                    &dd,
                    &self.feed,
                    vp_w,
                    vp_h,
                    theme,
                    lang,
                    FeedDropdownCallbacks {
                        on_select_sub_category: Rc::new(move |cat, _, cx| {
                            e_sub_cat.update(cx, |this, cx| {
                                this.feed.sub_category = cat;
                                this.feed.close_dropdown();
                                cx.notify();
                            });
                        }),
                        on_select_chan_cat_filter: Rc::new(move |cat, _, cx| {
                            e_chan_cat.update(cx, |this, cx| {
                                this.feed.set_chan_cat_filter(cat);
                                this.feed.close_dropdown();
                                cx.notify();
                            });
                        }),
                        on_select_channel_category: Rc::new(move |ch_id, cat, _, cx| {
                            e_ch_cat.update(cx, |this, cx| {
                                this.feed_set_channel_category(ch_id, cat, cx);
                            });
                        }),
                        on_select_feed_filter_cat: Rc::new(move |cat, _, cx| {
                            e_f_cat.update(cx, |this, cx| {
                                this.feed.filter_cat = cat;
                                this.feed.close_dropdown();
                                this.feed_load_items(cx);
                                cx.notify();
                            });
                        }),
                        on_select_feed_filter_kind: Rc::new(move |kind: FeedKindFilter, _, cx| {
                            e_f_kind.update(cx, |this, cx| {
                                this.feed.filter_kind = kind;
                                this.feed.close_dropdown();
                                this.feed_load_items(cx);
                                cx.notify();
                            });
                        }),
                    },
                ));
            }
        }

        // 共有コンテキストメニュー（QueuePanel より手前、トーストより奥）
        if let Some(target) = self.context_menu.target().cloned() {
            let playlists = self.playlists_for_context_menu_source(target.source);
            let input_non_empty = !self.context_menu.input().read(cx).text().trim().is_empty();
            let e_select = cx.entity().clone();
            let e_create = cx.entity().clone();
            root = root.child(render_video_context_menu(
                &target,
                &playlists,
                self.context_menu.input().clone(),
                input_non_empty,
                self.context_menu.submitting(),
                vp_w,
                vp_h,
                theme,
                lang,
                VideoContextMenuCallbacks {
                    on_select_playlist: Box::new(move |pl_id, pl_name, win, cx| {
                        e_select.update(cx, |this, cx| {
                            if this
                                .context_menu
                                .input()
                                .read(cx)
                                .focus_handle(cx)
                                .is_focused(win)
                            {
                                win.blur(cx);
                                this.context_menu
                                    .input()
                                    .update(cx, |i, cx| i.clear_marked_text(cx));
                            }
                            this.context_menu_select_playlist(pl_id, pl_name, cx);
                        });
                    }),
                    on_create_and_add: Box::new(move |_, cx| {
                        e_create.update(cx, |this, cx| this.context_menu_create_and_add(cx));
                    }),
                },
            ));
        }

        root = root.child(self.toast_overlay.clone());

        if !self.is_settings_modal_open()
            && !self.is_update_modal_open()
            && !self.setup_open
            && self.settings_leave_modal_focus.is_focused(window)
        {
            // 非同期の settings_save 完了等で /settings モーダルが閉じた後の残留フォーカスを解放する
            let entity = cx.entity().clone();
            window.defer(cx, move |window, cx| {
                entity.update(cx, |this, cx| {
                    if !this.is_settings_modal_open()
                        && !this.is_update_modal_open()
                        && !this.setup_open
                        && this.settings_leave_modal_focus.is_focused(window)
                    {
                        window.blur(cx);
                        this.clear_all_text_input_marked_text(cx);
                    }
                });
            });
        }

        if !self.is_update_modal_open()
            && !self.setup_open
            && self
                .settings_leave_modal_focus_state
                .take_deferred_focus(self.is_settings_modal_open())
        {
            let entity = cx.entity().clone();
            window.defer(cx, move |window, cx| {
                entity.update(cx, |this, cx| {
                    if this.is_settings_modal_open()
                        && !this.is_update_modal_open()
                        && !this.setup_open
                    {
                        this.capture_modal_prev_focus(window, cx);
                        this.blur_any_focused_text_input(window, cx);
                        window.focus(&this.settings_leave_modal_focus, cx);
                    }
                });
            });
        }

        if !self.setup_open
            && self
                .update_modal_focus_state
                .take_deferred_focus(self.is_update_modal_open())
        {
            let entity = cx.entity().clone();
            window.defer(cx, move |window, cx| {
                entity.update(cx, |this, cx| {
                    if this.is_update_modal_open() {
                        this.capture_modal_prev_focus(window, cx);
                        this.blur_any_focused_text_input(window, cx);
                        window.focus(&this.update_modal_focus, cx);
                    }
                });
            });
        }

        if !self.setup_open {
            if self.is_update_modal_open() {
                root = root.child(self.render_update_modal(cx));
            } else if self.is_settings_modal_open() {
                if self.settings_ops_confirm.is_some() {
                    root = root.child(self.render_settings_ops_confirm_modal(cx));
                } else {
                    root = root.child(self.render_settings_leave_modal(cx));
                }
            }
        }

        if self.setup_open {
            let wizard_body = div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "setup.desc").to_string()),
                )
                .child(self.render_deps_list(cx))
                .into_any_element();
            let e_focus = cx.entity().clone();
            let e_ok = cx.entity().clone();
            let e_close = cx.entity().clone();
            let actions = vec![ModalAction {
                id: "setup-wizard-ok".into(),
                label: t(lang, "setup.ok").into(),
                variant: ButtonVariant::Primary,
                disabled: false,
                on_activate: Rc::new(move |window, cx| {
                    e_ok.update(cx, |this, cx| this.dismiss_setup_wizard(window, cx));
                }),
            }];
            root = root.child(modal_overlay(
                &self.setup_focus,
                t(lang, "setup.title"),
                t(lang, "common.close"),
                wizard_body,
                actions,
                self.setup_modal_focus_index,
                theme,
                Rc::new(move |idx, _window, cx| {
                    e_focus.update(cx, |this, cx| {
                        this.setup_modal_focus_index = idx;
                        cx.notify();
                    });
                }),
                cx.listener(|this, _: &DismissModal, window, cx| {
                    this.dismiss_setup_wizard(window, cx);
                }),
                Rc::new(move |window, cx| {
                    e_close.update(cx, |this, cx| this.dismiss_setup_wizard(window, cx));
                }),
            ));
        }

        if let (Some(perf), Some(frame_start)) = (&self.ui_frame_perf, ui_frame_start) {
            let render_us = frame_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            if let Ok(mut tracker) = perf.tracker.try_lock() {
                tracker.record_render(render_us);
            }
            let tracker = Arc::clone(&perf.tracker);
            // `window.on_next_frame` は次フレーム要求の先頭（非アクティブ時は 33.333 ms スロットリング＋VSync 待ち後）
            // に発火し待機時間が混入する。`window.defer` は同一フレームの `draw`・`present()`・`arena_clear_needed.clear`
            // 完了直後の `flush_effects()` で同期実行されるため、UI スレッド完結時間を直接計測できる。
            window.defer(cx, move |_window, _cx| {
                let total_us = frame_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                if let Ok(mut guard) = tracker.try_lock() {
                    guard.record_frame_complete(total_us);
                }
            });
        }

        root.child(autoscroll_overlay(self.autoscroll.clone(), theme))
    }
}

impl Drop for ShellView {
    fn drop(&mut self) {
        // ウィンドウ閉鎖や終了時に進行中の管理導入へキャンセルを伝達する
        if let Some(cancel) = &self.deps_install_cancel {
            cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::related_panel::RELATED_THUMB_PREFETCH_WINDOW;
    use crate::image_cache::{ImageCacheConfig, THUMB_TARGET_HEIGHT, THUMB_TARGET_WIDTH};
    use crate::pages::feed::FEED_THUMB_PREFETCH_WINDOW;
    use crate::pages::library::LIBRARY_THUMB_PREFETCH_WINDOW;
    use crate::pages::search::SEARCH_THUMB_PREFETCH_WINDOW;

    #[test]
    fn image_cache_default_capacity_and_prefetch_window_invariants() {
        let cfg = ImageCacheConfig::default();
        let per_thumb_bytes = (THUMB_TARGET_WIDTH as usize) * (THUMB_TARGET_HEIGHT as usize) * 4;
        assert!(
            cfg.max_bytes >= cfg.max_items * per_thumb_bytes,
            "ImageCacheConfig::default().max_bytes ({}) must hold max_items ({}) * 320x180 RGBA ({})",
            cfg.max_bytes,
            cfg.max_items,
            cfg.max_items * per_thumb_bytes
        );
        assert!(
            cfg.max_items >= 2 * FEED_THUMB_PREFETCH_WINDOW,
            "max_items ({}) must be >= 2 * FEED_THUMB_PREFETCH_WINDOW ({})",
            cfg.max_items,
            2 * FEED_THUMB_PREFETCH_WINDOW
        );
        assert!(
            cfg.max_items >= 2 * SEARCH_THUMB_PREFETCH_WINDOW,
            "max_items ({}) must be >= 2 * SEARCH_THUMB_PREFETCH_WINDOW ({})",
            cfg.max_items,
            2 * SEARCH_THUMB_PREFETCH_WINDOW
        );
        assert!(
            cfg.max_items >= 2 * LIBRARY_THUMB_PREFETCH_WINDOW,
            "max_items ({}) must be >= 2 * LIBRARY_THUMB_PREFETCH_WINDOW ({})",
            cfg.max_items,
            2 * LIBRARY_THUMB_PREFETCH_WINDOW
        );
        assert!(
            cfg.max_items >= 2 * RELATED_THUMB_PREFETCH_WINDOW,
            "max_items ({}) must be >= 2 * RELATED_THUMB_PREFETCH_WINDOW ({})",
            cfg.max_items,
            2 * RELATED_THUMB_PREFETCH_WINDOW
        );
    }

    #[test]
    fn push_protected_thumb_urls_matches_video_row_resolution() {
        let vid = "jNQXAC9IVRw";
        let fb = fallback_thumbnail_url(vid);

        // 許可されたプライマリ URL が別値の場合はプライマリ・フォールバック双方を保護対象へ含める
        let hq = format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg");
        let mut out = Vec::new();
        push_protected_thumb_urls(&mut out, vid, Some(&hq));
        assert_eq!(out, vec![hq.clone(), fb.clone()]);

        // thumbnail_url 未指定または非許可 URL はフォールバック URL のみを重複なく登録する
        let mut out_none = Vec::new();
        push_protected_thumb_urls(&mut out_none, vid, None);
        assert_eq!(out_none, vec![fb.clone()]);

        let mut out_bad = Vec::new();
        push_protected_thumb_urls(&mut out_bad, vid, Some("http://evil.example/a.jpg"));
        assert_eq!(out_bad, vec![fb.clone()]);

        // プライマリ URL がフォールバック URL と同一なら重複させない
        let mut out_same = Vec::new();
        push_protected_thumb_urls(&mut out_same, vid, Some(&fb));
        assert_eq!(out_same, vec![fb]);

        // Twitch メディア ID は許可済み URL のみ保護対象にし、i.ytimg.com へフォールバックしない
        let tw_thumb = "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-320x180.jpg";
        let mut out_tw = Vec::new();
        push_protected_thumb_urls(&mut out_tw, "tw:live:shroud", Some(tw_thumb));
        assert_eq!(out_tw, vec![tw_thumb.to_string()]);
        let mut out_tw_none = Vec::new();
        push_protected_thumb_urls(&mut out_tw_none, "tw:live:shroud", None);
        assert!(out_tw_none.is_empty());

        // 不正動画 ID は何も登録しない（ThumbnailTracker::resolve の Failed 契約と一致）
        let mut out_invalid = Vec::new();
        push_protected_thumb_urls(&mut out_invalid, "not-valid!", Some(&hq));
        assert!(out_invalid.is_empty());
    }

    #[test]
    fn protected_thumb_scope_equality_guards_same_frame_updates() {
        let base = ProtectedThumbScope {
            tab: NavTab::Library,
            library_tab: Some(LibraryTab::Playlists),
            playlist_id: Some(7),
            range: 0..8,
            urls: vec!["https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg".to_string()],
        };
        assert_eq!(base, base.clone());

        let diff_tab = ProtectedThumbScope {
            tab: NavTab::Feed,
            ..base.clone()
        };
        assert_ne!(base, diff_tab);

        let diff_lib_tab = ProtectedThumbScope {
            library_tab: Some(LibraryTab::History),
            ..base.clone()
        };
        assert_ne!(base, diff_lib_tab);

        let diff_pl = ProtectedThumbScope {
            playlist_id: Some(8),
            ..base.clone()
        };
        assert_ne!(base, diff_pl);

        let diff_range = ProtectedThumbScope {
            range: 1..9,
            ..base.clone()
        };
        assert_ne!(base, diff_range);

        let diff_urls = ProtectedThumbScope {
            urls: vec!["https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg".to_string()],
            ..base.clone()
        };
        assert_ne!(base, diff_urls);

        // 世代＋可視範囲の先行ガードキーは tab / generation / range の変化を漏れなく検出する
        let key_base = ProtectedThumbScopeKey {
            tab: NavTab::Feed,
            library_tab: None,
            playlist_id: None,
            generation: 1,
            range: 0..10,
        };
        assert_eq!(key_base, key_base.clone());
        assert_ne!(
            key_base,
            ProtectedThumbScopeKey {
                generation: 2,
                ..key_base.clone()
            }
        );
        assert_ne!(
            key_base,
            ProtectedThumbScopeKey {
                range: 1..11,
                ..key_base.clone()
            }
        );
        assert_ne!(
            key_base,
            ProtectedThumbScopeKey {
                tab: NavTab::Search,
                ..key_base.clone()
            }
        );
    }

    /// NAV-01: 最小ウィンドウ幅（600px）および 720px 閾値でナビバーのコンパクト判定が切り替わる。
    #[test]
    fn nav_01_compact_breakpoint_handles_min_window_and_wide() {
        assert_eq!(NAV_BAR_COMPACT_BREAKPOINT_PX, 720.0);
        assert!(nav_bar_is_compact(600.0));
        assert!(nav_bar_is_compact(719.9));
        assert!(!nav_bar_is_compact(720.0));
        assert!(!nav_bar_is_compact(1280.0));
    }

    /// FOCUS-01: ナビタブ 5 枠と Opt-in 確定キー判定、Disabled 不透明度定数を検証する。
    #[test]
    fn focus_01_nav_tab_slots_and_activate_keys() {
        assert_eq!(NavTab::ALL.len(), 5);
        assert!(crate::components::button::is_activate_key("enter"));
        assert!(crate::components::button::is_activate_key("Enter"));
        assert!(crate::components::button::is_activate_key("space"));
        assert!(crate::components::button::is_activate_key(" "));
        assert!(!crate::components::button::is_activate_key("tab"));
        assert!(!crate::components::button::is_activate_key("escape"));
        assert!(!crate::components::button::is_activate_key("a"));
        assert!((crate::theme::DISABLED_OPACITY - 0.55).abs() < f32::EPSILON);
    }
}
