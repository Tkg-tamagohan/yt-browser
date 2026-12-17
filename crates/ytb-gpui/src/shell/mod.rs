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
mod events;
mod feed;
mod library;
mod overlays;
mod player;
mod queue;
mod search;
mod settings;
mod settings_mgmt;
mod updater;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    div, img, prelude::*, px, AnyWindowHandle, Context, Entity, FocusHandle, Focusable,
    IntoElement, MouseButton, Render, ScrollHandle, SharedString, Subscription, Task, Window,
    WindowHandle,
};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, oneshot};
use ytb_core::chat::ChatPoller;
use ytb_core::db::Db;
use ytb_core::deep_link::PendingOpenUrls;
use ytb_core::deps::{collect_deps_status, setup_deps_shown_enabled, SETTING_SETUP_DEPS_SHOWN};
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
use ytb_core::sponsor::SETTING_SHOW_SEGMENTS;
use ytb_core::util::http::HttpClients;
use ytb_core::util::setting_off_disabled;
use ytb_core::workflow;
use ytb_core::yt::{self, YtDlpResolver};
use ytb_core::ytapi::YtApi;

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{modal_overlay, DismissModal, ModalAction};
use crate::components::related_panel::RelatedPanelState;
use crate::components::scrollbar::{
    autoscroll_capture_layer, autoscroll_overlay, wrap_scroll_flex1, AutoScrollBind,
    AutoScrollController, ScrollTargetKey, ScrollablePane, ScrollbarSource, VerticalScrollbarView,
};
use crate::components::seek_bar::SeekBar;
use crate::components::text_input::{TextInput, TextInputEvent};
use crate::components::toast::{ToastAction, ToastActionCb, ToastKind, ToastOverlayView};
use crate::components::video_context_menu::{
    render_video_context_menu, ContextMenuSource, VideoContextMenuCallbacks,
};
use crate::components::video_row::ThumbnailTracker;
use crate::i18n::{t, t_fmt, Language};
use crate::image_cache::{make_thumbnail_decoder, ImageCache, ImageDecoder};
use crate::logic::ab::AbStore;
use crate::logic::bookmark::BookmarkEditState;
use crate::logic::deeplink::{OpenTarget, SeqDeduper};
use crate::logic::feed::FeedKindFilter;
use crate::logic::library::LibraryTab;
use crate::logic::queue::{
    ArmTarget, PendingQueueAdd, PersistJob, QueueKey, QueuePanelSideTab, QueueStore,
    SavePlaylistInputState,
};
use crate::logic::seek::SponsorSegment;
use crate::logic::settings::{
    ui_confirm_unsaved_enabled, UnsavedLeaveModalFocusState, SETTING_UI_CONFIRM_UNSAVED,
};
use crate::logic::settings_mgmt::{
    now_epoch_ms, NoticeHistoryEntry, NoticeHistoryStore, OpsConfirmAction,
};
use crate::logic::shortcuts::{LibraryShortcutTab, ShortcutRowKey};
use crate::logic::updater::{UpdateModalFocusState, UpdateState};
use crate::logic::video_actions::{fallback_thumbnail_url, initial_thumbnail_url};
use crate::nav_icons::{self, nav_icon_source};
use crate::pages::chat_popup::ChatPopupView;
use crate::pages::feed::{
    feed_is_narrow_layout, render_feed_dropdown_overlay, FeedDropdownCallbacks, FeedPageState,
};
use crate::pages::library::LibraryPageState;
use crate::pages::search::SearchPageState;
use crate::pages::settings::SettingsPageState;
use crate::platform;
use crate::platform::paths::AppPaths;
use crate::theme::{Density, Theme, ThemeMode, UiFontFamily, UiFontGlobal};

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
    seek_bar: Entity<SeekBar>,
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
    FeedData { started_at: Instant },
    FeedPainted,
}

/// `YB_PERF_UI_FRAMES=1` 専用環境変数で隔離した UI フレーム完結時間・再描画回数計測（`BENCH-OPT-02`）。
///
/// `YB_PERF_LOG=1`（M5 計測共用）とは完全に分離し、バックグラウンド定期タイマーを一切持たない。
/// 主指標は `window.on_next_frame` によるフレーム完結時間（レイアウト・prepaint・paint・GPU 提出包含）、
/// 内訳として `ShellView::render` 単体所要時間を併記する。
const UI_FRAME_PERF_SAMPLE_CAP: usize = 4096;
const UI_FRAME_PERF_INLINE_FLUSH_INTERVAL: u64 = 240;

fn ui_frames_perf_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("YB_PERF_UI_FRAMES").is_some_and(|v| v == "1"))
}

struct UiFrameSeries {
    count: u64,
    over_5ms: u64,
    over_16_6ms: u64,
    max_us: u64,
    samples_us: Vec<u64>,
    cursor: usize,
}

impl UiFrameSeries {
    fn new() -> Self {
        Self {
            count: 0,
            over_5ms: 0,
            over_16_6ms: 0,
            max_us: 0,
            samples_us: Vec::with_capacity(256),
            cursor: 0,
        }
    }

    fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        if us > 5_000 {
            self.over_5ms = self.over_5ms.saturating_add(1);
        }
        if us > 16_600 {
            self.over_16_6ms = self.over_16_6ms.saturating_add(1);
        }
        if us > self.max_us {
            self.max_us = us;
        }
        if self.samples_us.len() < UI_FRAME_PERF_SAMPLE_CAP {
            self.samples_us.push(us);
        } else {
            self.samples_us[self.cursor] = us;
            self.cursor = (self.cursor + 1) % UI_FRAME_PERF_SAMPLE_CAP;
        }
    }

    fn summary_json(&self) -> serde_json::Value {
        if self.count == 0 {
            return serde_json::json!({
                "count": 0,
                "median_ms": 0.0,
                "p95_ms": 0.0,
                "max_ms": 0.0,
                "over_5ms_pct": 0.0,
                "over_16_6ms_pct": 0.0,
            });
        }
        let mut sorted = self.samples_us.clone();
        sorted.sort_unstable();
        let pct_ms = |p: f64| -> f64 {
            let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
            let us = sorted[idx.min(sorted.len() - 1)];
            ((us as f64 / 1000.0) * 1000.0).round() / 1000.0
        };
        let ratio_pct = |n: u64| -> f64 {
            (((n as f64) / (self.count as f64) * 100.0) * 100.0).round() / 100.0
        };
        serde_json::json!({
            "count": self.count,
            "median_ms": pct_ms(0.50),
            "p95_ms": pct_ms(0.95),
            "max_ms": ((self.max_us as f64 / 1000.0) * 1000.0).round() / 1000.0,
            "over_5ms_pct": ratio_pct(self.over_5ms),
            "over_16_6ms_pct": ratio_pct(self.over_16_6ms),
        })
    }
}

struct UiFramePerfTracker {
    frame_complete: UiFrameSeries,
    render_self: UiFrameSeries,
    last_flushed_render_count: u64,
    last_flushed_frame_count: u64,
}

impl UiFramePerfTracker {
    fn new() -> Self {
        Self {
            frame_complete: UiFrameSeries::new(),
            render_self: UiFrameSeries::new(),
            last_flushed_render_count: 0,
            last_flushed_frame_count: 0,
        }
    }

    fn record_render(&mut self, render_us: u64) {
        self.render_self.record(render_us);
    }

    fn record_frame_complete(&mut self, total_us: u64) {
        self.frame_complete.record(total_us);
        if self
            .frame_complete
            .count
            .saturating_sub(self.last_flushed_frame_count)
            >= UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        {
            self.flush("interval");
        }
    }

    fn build_summary_line(&self, reason: &'static str) -> Option<String> {
        let payload = serde_json::json!({
            "event": "ui_frames_summary",
            "reason": reason,
            "pid": std::process::id(),
            "redraw_count": self.render_self.count,
            "frame_complete_ms": self.frame_complete.summary_json(),
            "render_self_ms": self.render_self.summary_json(),
        });
        serde_json::to_string(&payload).ok()
    }

    fn flush(&mut self, reason: &'static str) {
        if self.render_self.count == 0
            || (reason == "shutdown"
                && self.render_self.count == self.last_flushed_render_count
                && self.frame_complete.count == self.last_flushed_frame_count)
        {
            return;
        }
        self.last_flushed_render_count = self.render_self.count;
        self.last_flushed_frame_count = self.frame_complete.count;
        if let Some(line) = self.build_summary_line(reason) {
            tracing::info!(target: "yb_perf_ui_frames", "YB_PERF_UI_FRAMES {line}");
            append_ui_frames_perf_file(&line);
            eprintln!("YB_PERF_UI_FRAMES {line}");
        }
    }
}

fn append_ui_frames_perf_file(line: &str) {
    use std::io::Write;
    let Some(path) = std::env::var_os("YB_PERF_UI_FRAMES_FILE").filter(|v| !v.is_empty()) else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
    }
}

struct UiFramePerfGuard {
    tracker: Rc<RefCell<UiFramePerfTracker>>,
}

impl UiFramePerfGuard {
    fn from_env() -> Option<Self> {
        if !ui_frames_perf_enabled() {
            return None;
        }
        Some(Self {
            tracker: Rc::new(RefCell::new(UiFramePerfTracker::new())),
        })
    }
}

impl Drop for UiFramePerfGuard {
    fn drop(&mut self) {
        if let Ok(mut tracker) = self.tracker.try_borrow_mut() {
            tracker.flush("shutdown");
        }
    }
}

fn init_m6_bench_state(isolated_perf: bool) -> Option<M6BenchState> {
    if !isolated_perf {
        return None;
    }
    let item_count = std::env::var("YB_PERF_M6_ITEMS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.min(ytb_core::db::FEED_LIST_LIMIT))?;
    let total_runs = std::env::var("YB_PERF_M6_RUNS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5);
    Some(M6BenchState {
        item_count,
        total_runs,
        completed_runs: 0,
        pending_next_frame: false,
        phase: M6BenchPhase::HomeFrame,
    })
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

/// 動画行の描画と同一の解決規則（`is_video_id` + `initial_thumbnail_url` + `fallback_thumbnail_url`）で
/// 保護対象サムネイル URL を `out` へ追加する（`ImageCache` ロックなし・非同期取得なし）。
fn push_protected_thumb_urls(out: &mut Vec<String>, video_id: &str, thumbnail_url: Option<&str>) {
    if !ytb_core::model::is_video_id(video_id) {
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
    queue_items_scroll_handle: ScrollHandle,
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
    ui_frame_perf: Option<UiFramePerfGuard>,

    // 通知トースト・セッション内通知履歴（上限 200 件）
    toast_overlay: Entity<ToastOverlayView>,
    notice_history: NoticeHistoryStore,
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

impl ShellView {
    pub fn new(init: ShellInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::from_mode(init.initial_theme);
        let placeholder = t(init.initial_lang, "play.input.placeholder");
        let play_input = cx.new(|cx| TextInput::new(cx, placeholder, theme));
        let save_pl_placeholder = t(init.initial_lang, "library.playlist.newPlaceholder");
        let save_playlist_input = cx.new(|cx| TextInput::new(cx, save_pl_placeholder, theme));
        let context_menu_input = cx.new(|cx| TextInput::new(cx, save_pl_placeholder, theme));
        let bm_placeholder = t(init.initial_lang, "bookmark.labelPlaceholder");
        let bookmark_label_input = cx.new(|cx| TextInput::new(cx, bm_placeholder, theme));
        let feed_sub_placeholder = t(init.initial_lang, "feed.subscribe.placeholder");
        let feed_sub_input = cx.new(|cx| TextInput::new(cx, feed_sub_placeholder, theme));
        let feed_cat_placeholder = t(init.initial_lang, "feed.category.placeholder");
        let feed_new_cat_input = cx.new(|cx| TextInput::new(cx, feed_cat_placeholder, theme));
        let search_placeholder = t(init.initial_lang, "search.placeholder");
        let search_query_input = cx.new(|cx| TextInput::new(cx, search_placeholder, theme));
        let lib_hist_placeholder = t(init.initial_lang, "library.history.searchPlaceholder");
        let library_history_search_input =
            cx.new(|cx| TextInput::new(cx, lib_hist_placeholder, theme));
        let lib_search_placeholder = t(init.initial_lang, "library.search.placeholder");
        let library_cross_search_input =
            cx.new(|cx| TextInput::new(cx, lib_search_placeholder, theme));
        let lib_pl_new_placeholder = t(init.initial_lang, "library.playlist.newPlaceholder");
        let library_playlist_new_name_input =
            cx.new(|cx| TextInput::new(cx, lib_pl_new_placeholder, theme));
        let lib_pl_import_url_placeholder = t(init.initial_lang, "library.playlist.importUrl");
        let library_playlist_import_url_input =
            cx.new(|cx| TextInput::new(cx, lib_pl_import_url_placeholder, theme));
        let lib_pl_import_name_placeholder = t(init.initial_lang, "library.playlist.importName");
        let library_playlist_import_name_input =
            cx.new(|cx| TextInput::new(cx, lib_pl_import_name_placeholder, theme));
        let lib_pl_rename_placeholder = t(init.initial_lang, "library.playlist.rename");
        let library_playlist_rename_input =
            cx.new(|cx| TextInput::new(cx, lib_pl_rename_placeholder, theme));
        let settings_page = SettingsPageState::new(theme, init.initial_lang, cx);

        macro_rules! sub_settings_input {
            ($entity:expr, $on_change:expr) => {
                cx.subscribe(
                    &$entity,
                    |this, _, event: &TextInputEvent, cx| match event {
                        TextInputEvent::Change(val) => {
                            ($on_change)(this, val.clone());
                            this.sync_settings_diff_expanded();
                            cx.notify();
                        }
                        TextInputEvent::Submit(_) | TextInputEvent::Cancel => {}
                        TextInputEvent::Focus => {
                            this.close_video_context_menu(cx);
                            this.close_feed_dropdown(cx);
                            this.close_play_dropdown(cx);
                        }
                    },
                )
                .detach();
            };
        }
        sub_settings_input!(settings_page.filter_input, |this: &mut Self, v| {
            this.settings.filter_query = v;
        });
        sub_settings_input!(settings_page.custom_format_input, |this: &mut Self, v| {
            this.settings.form.custom_format = v;
        });
        sub_settings_input!(settings_page.wheel_delta_input, |this: &mut Self, v| {
            this.settings.form.wheel_delta = v;
        });
        sub_settings_input!(settings_page.initial_speed_input, |this: &mut Self, v| {
            this.settings.form.initial_speed = v;
        });
        sub_settings_input!(settings_page.initial_volume_input, |this: &mut Self, v| {
            this.settings.form.initial_volume = v;
        });
        sub_settings_input!(settings_page.pip_geometry_input, |this: &mut Self, v| {
            this.settings.form.pip_geometry = v;
        });
        sub_settings_input!(settings_page.mpv_extra_args_input, |this: &mut Self, v| {
            this.settings.form.mpv_extra_args = v;
        });
        sub_settings_input!(
            settings_page.mpv_network_timeout_input,
            |this: &mut Self, v| {
                this.settings.form.mpv_network_timeout = v;
            }
        );
        sub_settings_input!(
            settings_page.feed_auto_read_days_input,
            |this: &mut Self, v| {
                this.settings.form.feed_auto_read_days = v;
            }
        );
        sub_settings_input!(settings_page.chat_font_size_input, |this: &mut Self, v| {
            this.settings.form.chat_font_size = v;
        });
        sub_settings_input!(settings_page.chat_opacity_input, |this: &mut Self, v| {
            this.settings.form.chat_opacity = v;
        });
        sub_settings_input!(settings_page.ytdlp_path_input, |this: &mut Self, v| {
            this.settings.form.ytdlp_path = v;
        });
        sub_settings_input!(settings_page.po_token_input, |this: &mut Self, v| {
            this.settings.form.po_token = v;
        });
        sub_settings_input!(settings_page.youtube_api_key_input, |this: &mut Self, v| {
            this.settings.form.youtube_api_key = v;
            this.settings.invalidate_ytapi_test();
        });
        cx.subscribe(
            &settings_page.mgmt.filter_pattern_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(val) => {
                    this.settings.mgmt.filter_pattern = val.clone();
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.settings_add_filter(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();
        cx.subscribe(
            &settings_page.mgmt.nguser_pattern_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(val) => {
                    this.settings.mgmt.nguser_pattern = val.clone();
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.settings_add_nguser(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &play_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    this.schedule_resume_hint(cx);
                }
                TextInputEvent::Submit(_) => {
                    this.trigger_play_from_input(false, cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &save_playlist_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.submit_save_queue_as_playlist(cx);
                }
                TextInputEvent::Cancel => {
                    this.close_save_playlist_input(cx);
                    cx.notify();
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &bookmark_label_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.commit_bookmark_label_edit(cx);
                }
                TextInputEvent::Cancel => {
                    this.cancel_bookmark_label_edit(cx);
                    cx.notify();
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &feed_sub_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.feed_subscribe(cx);
                }
                TextInputEvent::Cancel => {
                    this.close_feed_dropdown(cx);
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &feed_new_cat_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.feed_create_category(cx);
                }
                TextInputEvent::Cancel => {
                    this.close_feed_dropdown(cx);
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &search_query_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.search_submit(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_history_search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(val) => {
                    this.library_on_history_query_change(val.clone(), cx);
                }
                TextInputEvent::Submit(_) => {
                    this.library_submit_history_search(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_cross_search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(val) => {
                    this.library_on_search_query_change(val.clone(), cx);
                }
                TextInputEvent::Submit(_) => {
                    this.library_submit_search(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_playlist_new_name_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.library_playlist_create(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_playlist_import_url_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.library_playlist_import(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_playlist_import_name_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.library_playlist_import(cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe(
            &library_playlist_rename_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    if let Some(pl_id) = this.library.session.playlist.renaming_id {
                        this.library_playlist_commit_rename(pl_id, cx);
                    }
                }
                TextInputEvent::Cancel => {
                    this.library_playlist_cancel_rename(cx);
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                    this.close_play_dropdown(cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &context_menu_input,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Change(_) => {
                    cx.notify();
                }
                TextInputEvent::Submit(_) => {
                    this.context_menu_create_and_add(cx);
                }
                TextInputEvent::Cancel => {
                    if this
                        .context_menu
                        .input()
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                    {
                        window.blur(cx);
                    }
                    this.close_video_context_menu(cx);
                }
                TextInputEvent::Focus => {}
            },
        )
        .detach();

        let autoscroll = cx.new(|_| AutoScrollController::new());
        let main_window_handle = window.window_handle();
        let _keystroke_sub = cx.observe_keystrokes(|this, ev, window, cx| {
            this.on_global_keystroke(ev, window, cx);
        });
        let _window_activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.cancel_all_scrollbar_drags(cx);
                this.cancel_autoscroll(cx);
            }
        });
        let _escape_intercept_sub = {
            let autoscroll_esc = autoscroll.clone();
            cx.intercept_keystrokes(move |ev, window, cx| {
                if window.window_handle() == main_window_handle
                    && matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
                    && autoscroll_esc.update(cx, |a, cx| {
                        if a.cancel() {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                }
            })
        };

        let toast_overlay = {
            let shell_weak = cx.weak_entity();
            let on_action: ToastActionCb = Rc::new(move |act, _, cx| {
                let _ = shell_weak.update(cx, |this, cx| {
                    this.handle_toast_action(act, cx);
                });
            });
            cx.new(|_| ToastOverlayView::new(5, theme, Some(on_action)))
        };
        let sponsor_show_segments =
            setting_off_disabled(init.db.setting_get(SETTING_SHOW_SEGMENTS).ok().flatten());
        let confirm_unsaved = ui_confirm_unsaved_enabled(
            init.db
                .setting_get(SETTING_UI_CONFIRM_UNSAVED)
                .ok()
                .flatten()
                .as_deref(),
        );
        let setup_open = !init.paths.isolated_perf
            && !setup_deps_shown_enabled(
                init.db.setting_get(SETTING_SETUP_DEPS_SHOWN).ok().flatten(),
            );
        let shortcuts_enabled = crate::logic::shortcuts::shortcuts_enabled(
            init.db
                .setting_get(crate::logic::shortcuts::SETTING_UI_SHORTCUTS)
                .ok()
                .flatten()
                .as_deref(),
        );
        let navigate_on_play = crate::logic::feed::player_navigate_on_play(
            init.db
                .setting_get(crate::logic::feed::SETTING_PLAYER_NAVIGATE_ON_PLAY)
                .ok()
                .flatten()
                .as_deref(),
        );
        let custom_quality_format = crate::logic::format::resolve_saved_custom_quality(
            init.db
                .setting_get(yt::SETTING_QUALITY_CUSTOM_FORMAT)
                .ok()
                .flatten()
                .as_deref(),
            init.db
                .setting_get(yt::SETTING_QUALITY_FORMAT)
                .ok()
                .flatten()
                .as_deref(),
        );
        let (db_schema_version, db_error, tz_offset_minutes) = match init.db.startup_meta() {
            Ok(meta) => (
                Some(meta.schema_version),
                None,
                meta.local_tz_offset_minutes,
            ),
            Err(e) => (None, Some(e.to_string()), 0),
        };
        let isolated_perf = init.paths.isolated_perf;

        // 独立ルート描画のツールチップへ起動時 UI フォントを同期する
        cx.set_global(UiFontGlobal(init.initial_ui_font));

        // 起動時に保留されていた deep link をドレインする
        let drained_urls = init.pending_urls.drain();
        // 既存プレイヤー一覧を初期同期する
        let initial_players = init.players.list();

        let mut view = Self {
            main_window_handle: window.window_handle(),
            db: init.db,
            paths: init.paths,
            rt_handle: init.rt_handle,
            http_clients: init.http_clients,
            players: init.players,
            chat_poller: init.chat_poller,
            popup_registry: init.popup_registry,
            subscribe_events: init.subscribe_events,
            ytdlp_resolver: init.ytdlp_resolver,
            ytapi: init.ytapi,
            innertube: init.innertube,
            ng: init.ng,
            feed_poller: init.feed_poller,
            meta_resolver: init.meta_resolver,
            live_wait: init.live_wait,
            event_sink: init.event_sink,
            _notifier: init.notifier,
            monitor_provider: init.monitor_provider,
            image_cache: init.image_cache,
            thumb_decoder: make_thumbnail_decoder(cx),
            thumb_notify_task: None,
            thumbs: ThumbnailTracker::new(),
            protected_thumb_scope: None,
            protected_thumb_scope_key: None,
            active_tab: NavTab::Play,
            theme_mode: init.initial_theme,
            theme,
            density: init.initial_density,
            ui_font: init.initial_ui_font,
            lang: init.initial_lang,
            first_frame_logged: false,
            setup_open,
            setup_focus: cx.focus_handle(),
            setup_modal_focus_index: 0,
            deps_list: Vec::new(),
            deps_loading: false,
            deps_req: 0,
            play_input,
            resume_hint: None,
            resume_req: 0,
            sponsor_show_segments,
            db_schema_version,
            db_error,
            ytdlp_status: None,
            ytdlp_checking: true,
            ytdlp_req: 0,
            ytdlp_updating: false,
            cards: BTreeMap::new(),
            format_overrides: HashSet::new(),
            sponsor_segments: BTreeMap::new(),
            chat_panels: HashMap::new(),
            chat_popups: Arc::new(Mutex::new(HashMap::new())),
            chat_popup_opening: HashSet::new(),
            pip_tile_busy: false,
            audio_devices: Vec::new(),
            audio_devices_loaded: false,
            audio_devices_loading: false,
            audio_devices_req: 0,
            deeplink_dedup: SeqDeduper::new(),
            queue_init_done: false,
            pending_queue_deeplinks: Vec::new(),
            queue_store: QueueStore::new(),
            queue_add_pending: VecDeque::new(),
            queue_add_in_flight: false,
            queue_clear_gens: HashMap::new(),
            arm_in_flight: HashSet::new(),
            arm_pending: HashMap::new(),
            persist_queue: VecDeque::new(),
            persist_in_flight: false,
            persist_drain_waiters: Vec::new(),
            queue_starting: HashSet::new(),
            save_playlist: SavePlaylistInputState::default(),
            save_playlist_input,
            ab_store: AbStore::new(),
            ab_in_flight: HashSet::new(),
            bookmarks: Vec::new(),
            bookmarks_req: 0,
            bookmark_edit: BookmarkEditState::default(),
            bookmark_label_input,
            live_waits: Vec::new(),
            live_wait_ids: HashSet::new(),
            live_waits_req: 0,
            tz_offset_minutes,
            context_menu: overlays::ManagedVideoContextMenu::new(context_menu_input),
            play_dropdown: None,
            fav_in_flight: HashSet::new(),
            watch_later_in_flight: HashSet::new(),
            live_wait_in_flight: HashSet::new(),
            shortcuts_enabled,
            shortcuts_req: 0,
            shortcut_selected: None,
            _keystroke_sub,
            _window_activation_sub,
            _escape_intercept_sub,
            autoscroll,
            main_scroll_handle: ScrollHandle::new(),
            main_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            main_pane: cx.new(|_| ScrollablePane::new()),
            queue_items_scroll_handle: ScrollHandle::new(),
            queue_items_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            queue_items_pane: cx.new(|_| ScrollablePane::new()),
            queue_waits_scroll_handle: ScrollHandle::new(),
            queue_waits_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            queue_waits_pane: cx.new(|_| ScrollablePane::new()),
            queue_bookmarks_scroll_handle: ScrollHandle::new(),
            queue_bookmarks_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            queue_bookmarks_pane: cx.new(|_| ScrollablePane::new()),
            feed: {
                let mut f = FeedPageState::new(feed_sub_input, feed_new_cat_input, cx);
                f.sync_tz_offset_minutes(tz_offset_minutes);
                f
            },
            search: SearchPageState::new(search_query_input, cx),
            library: LibraryPageState::new(
                library_history_search_input,
                library_cross_search_input,
                library_playlist_new_name_input,
                library_playlist_import_url_input,
                library_playlist_import_name_input,
                library_playlist_rename_input,
                cx,
            ),
            settings: settings_page,
            settings_leave_target: None,
            settings_ops_confirm: None,
            settings_leave_modal_focus: cx.focus_handle(),
            settings_leave_modal_focus_state: UnsavedLeaveModalFocusState::default(),
            settings_leave_modal_focus_index: 0,
            settings_ops_confirm_focus_index: 0,
            app_update: UpdateState::default(),
            update_modal_focus: cx.focus_handle(),
            update_modal_focus_state: UpdateModalFocusState::default(),
            update_modal_focus_index: 0,
            modal_prev_focus: None,
            mouse_down_prev_focus: None,
            confirm_unsaved,
            ui_theme_req: 0,
            ui_density_req: 0,
            ui_font_req: 0,
            ui_lang_req: 0,
            confirm_unsaved_req: 0,
            sponsor_show_segments_req: 0,
            navigate_on_play,
            navigate_on_play_req: 0,
            custom_quality_format,
            custom_quality_req: 0,
            m6_bench: init_m6_bench_state(isolated_perf),
            ui_frame_perf: UiFramePerfGuard::from_env(),
            toast_overlay,
            notice_history: NoticeHistoryStore::default(),
        };

        for state in initial_players {
            let _ = view.upsert_player_state(state, cx);
        }

        for item in drained_urls {
            view.handle_open_url_item(item, cx);
        }

        // 起動直後にキュー・ブックマーク・ライブ待機を単一タスクで一括復元する（GPUI-OPT-02）
        view.hydrate_startup_state(cx);
        if view.setup_open {
            window.focus(&view.setup_focus, cx);
            view.refresh_deps_status(cx);
        }
        // yt-dlp 状態確認と自動更新チェックは初回描画完了後へ後送りする（GPUI-OPT-02）
        {
            let weak_for_post_frame = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = weak_for_post_frame.update(cx, |view, cx| {
                    view.refresh_ytdlp_status(cx);
                    view.updater_check_at_startup(cx);
                });
            });
        }

        // イベントバス購読（初回 recv 後に try_recv で最大 64 件一括ドレインし、
        // 1 回の this.update と末尾の 1 回 cx.notify() に集約する、GPUI-OPT-13 第 1 段）
        const EVENT_BATCH_MAX: usize = 64;
        let mut rx = init.event_rx;
        cx.spawn_in(window, async move |this, cx| loop {
            match rx.recv().await {
                Ok(first) => {
                    let mut batch = Vec::with_capacity(8);
                    batch.push(first);
                    let mut lagged_skipped: Option<u64> = None;
                    let mut closed = false;
                    while batch.len() < EVENT_BATCH_MAX {
                        match rx.try_recv() {
                            Ok(item) => batch.push(item),
                            Err(broadcast::error::TryRecvError::Empty) => break,
                            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                                lagged_skipped =
                                    Some(lagged_skipped.unwrap_or(0).saturating_add(skipped));
                                break;
                            }
                            Err(broadcast::error::TryRecvError::Closed) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                    let coalesced = events::coalesce_event_batch(batch);
                    let _ = this.update(cx, |view, cx| {
                        let mut needs_notify = false;
                        for ev in coalesced {
                            needs_notify |= view.handle_core_event(&ev, cx);
                        }
                        if let Some(skipped) = lagged_skipped {
                            view.resync_after_event_bus_lag(skipped, cx);
                            needs_notify = true;
                        }
                        if needs_notify {
                            cx.notify();
                        }
                    });
                    if closed {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.resync_after_event_bus_lag(skipped, cx);
                        cx.notify();
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        })
        .detach();

        // M6 計測時のタイムアウト安全弁（isolated_perf かつ YB_PERF_M6_ITEMS 指定時のみ）
        if let Some(m6) = &view.m6_bench {
            let timeout_secs = ((m6.total_runs as u64) * 20).clamp(30, 110);
            let rt = view.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let _ = rt
                    .spawn(async move {
                        tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
                    })
                    .await;
                let _ = this.update(cx, |view, _| {
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark("M6 計測がタイムアウトしました");
                    }
                });
            })
            .detach();
        }

        view
    }

    /// `RecvError::Lagged` / `TryRecvError::Lagged` 遭遇時の全状態再同期ハンドラ。
    fn resync_after_event_bus_lag(&mut self, skipped: u64, cx: &mut Context<Self>) {
        tracing::warn!(
            skipped,
            "UI イベント購読が遅延したため一部イベントをスキップしました"
        );
        let live = self.players.list();
        let live_ids: HashSet<u32> = live.iter().map(|state| state.instance_id).collect();
        self.cards.retain(|id, _| live_ids.contains(id));
        self.format_overrides.retain(|id| live_ids.contains(id));
        self.sponsor_segments.retain(|id, _| live_ids.contains(id));
        self.prune_chat_panels_for_live_instances(&live, cx);
        self.ab_store.retain_instances(&live_ids);
        let q_fx = self.queue_store.retain_live_instances(&live_ids);
        self.apply_queue_effects(q_fx, cx);
        for state in live {
            let _ = self.upsert_player_state(state, cx);
        }
        self.refresh_resume_hint_now(cx);
        self.refresh_live_waits(cx);
        self.refresh_bookmarks(cx);
        self.refresh_shortcuts(cx);
        self.refresh_navigate_on_play(cx);
        self.refresh_custom_quality_format(cx);
        self.refresh_display_settings_after_lag(cx);
        self.refresh_ytdlp_status(cx);
        if self.active_tab == NavTab::Settings || !self.deps_list.is_empty() {
            self.refresh_deps_status(cx);
        }
        self.prune_shortcut_selection();
        let close_stale_menu = matches!(
            self.context_menu.target(),
            Some(target)
                if matches!(
                    target.source,
                    ContextMenuSource::RelatedPanel { instance_id }
                        if !self.cards.contains_key(&instance_id)
                )
        );
        if close_stale_menu {
            self.close_video_context_menu(cx);
        }
        self.close_play_dropdown_if_instance_missing(cx);
        self.refresh_all_open_related_video_actions(cx);
        if self.active_tab == NavTab::Feed {
            self.feed_refresh_all(cx);
        }
        if self.active_tab == NavTab::Library {
            self.library_refresh_all(cx);
        }
    }

    /// `YB_PERF_UI_FRAMES=1` 有効時、ベンチマーク区切り等で UI フレーム集計を明示フラッシュする。
    pub(super) fn flush_ui_frame_perf(&self, reason: &'static str) {
        if let Some(perf) = &self.ui_frame_perf {
            if let Ok(mut tracker) = perf.tracker.try_borrow_mut() {
                tracker.flush(reason);
            }
        }
    }

    /// いずれかのスクロールバーがドラッグ中であるか返す（排他不変条件 F-06 用）。
    pub(super) fn any_scrollbar_dragging(&self, cx: &gpui::App) -> bool {
        let fixed = [
            &self.feed.list_scrollbar,
            &self.feed.channels_scrollbar,
            &self.search.list_scrollbar,
            &self.library.history_scrollbar,
            &self.library.favorites_scrollbar,
            &self.library.watch_later_scrollbar,
            &self.library.search_scrollbar,
            &self.library.playlist_items_scrollbar,
            &self.library.playlists_list_scrollbar,
            &self.library.stats_scrollbar,
            &self.settings.sections_scrollbar,
            &self.main_scrollbar,
            &self.queue_items_scrollbar,
            &self.queue_waits_scrollbar,
            &self.queue_bookmarks_scrollbar,
        ];
        if fixed.iter().any(|sb| sb.read(cx).is_dragging()) {
            return true;
        }
        if self.cards.values().any(|card| {
            card.related
                .scrollbar
                .as_ref()
                .is_some_and(|sb| sb.read(cx).is_dragging())
        }) {
            return true;
        }
        self.chat_panels
            .values()
            .any(|panel| panel.scrollbar.read(cx).is_dragging())
    }

    /// 中ボタンオートスクロールを強制解除し、解除が発生した場合に `true` を返す。
    pub(super) fn cancel_autoscroll(&self, cx: &mut gpui::App) -> bool {
        self.autoscroll.update(cx, |a, cx| {
            if a.cancel() {
                cx.notify();
                true
            } else {
                false
            }
        })
    }

    /// 指定スロット向けのオートスクロール・スクロールバー事前フック付きバインディングを生成する。
    pub(super) fn autoscroll_bind(
        &self,
        target_key: ScrollTargetKey,
        cx: &Context<Self>,
    ) -> AutoScrollBind {
        let entity_drag = cx.entity().clone();
        let entity_block = cx.entity().clone();
        let entity_interact = cx.entity().clone();
        AutoScrollBind {
            controller: self.autoscroll.clone(),
            target_key,
            is_any_scrollbar_dragging: Rc::new(move |cx| {
                entity_drag.read(cx).any_scrollbar_dragging(cx)
            }),
            is_blocked: Some(Rc::new(move |cx| entity_block.read(cx).is_modal_blocking())),
            on_before_interact: Some(Rc::new(move |window, cx| {
                entity_interact.update(cx, |this, cx| {
                    this.dismiss_transient_overlays_for_scroll(window, cx);
                });
            })),
            pane: None,
            scrollbar: None,
        }
    }

    /// モーダル（Setup / Update / Settings 確認）が開いているか返す。
    pub(super) fn is_modal_blocking(&self) -> bool {
        self.setup_open || self.is_update_modal_open() || self.is_settings_modal_open()
    }

    /// スクロールバー左押下・中ボタン開始時に外クリック相当のフォーカス解除・IME 消去・非モーダル閉鎖を行う。
    pub(super) fn dismiss_transient_overlays_for_scroll(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_modal_blocking() {
            return;
        }
        self.mouse_down_prev_focus = None;
        window.blur(cx);
        self.clear_all_text_input_marked_text(cx);
        self.close_video_context_menu(cx);
        self.close_feed_dropdown(cx);
        self.close_play_dropdown(cx);
    }

    /// モーダル・ドロップダウン・動画コンテキストメニューのいずれかが開いているか返す。
    fn has_blocking_overlay_open(&self) -> bool {
        self.is_modal_blocking()
            || self.context_menu.target().is_some()
            || self.play_dropdown.is_some()
            || self.feed.dropdown.is_some()
    }

    /// 指定スクロール対象スロットが現在のフレームで実際にツリーへマウントされているか返す。
    ///
    /// GPUI の `ScrollHandle` は要素がアンマウントされても最後の `bounds` / `max_offset` を保持し続けるため、
    /// 非表示・空化・タブ切替・レイアウトモード切替でアンマウントされた瞬間に孤立セッションおよび
    /// 残留ドラッグ／ホバー状態を強制解除するために使用する。
    fn is_autoscroll_target_mounted(&self, key: ScrollTargetKey, fixed_scroll: bool) -> bool {
        match key {
            ScrollTargetKey::MainScroll => !fixed_scroll,
            ScrollTargetKey::FeedList => {
                self.active_tab == NavTab::Feed
                    && !self.feed.items.is_empty()
                    && !self.feed.display_rows.is_empty()
            }
            ScrollTargetKey::FeedChannels => {
                self.active_tab == NavTab::Feed && !self.feed.visible_channel_indices().is_empty()
            }
            ScrollTargetKey::SearchList => {
                self.active_tab == NavTab::Search
                    && !self.search.session.pagination.results.is_empty()
            }
            ScrollTargetKey::LibraryHistory => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::History
                    && !self.library.session.history.is_empty()
            }
            ScrollTargetKey::LibraryFavorites => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Favorites
                    && !self.library.session.favorites.is_empty()
            }
            ScrollTargetKey::LibraryWatchLater => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::WatchLater
                    && !self.library.session.watch_later.is_empty()
            }
            ScrollTargetKey::LibrarySearch => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Search
                    && !self.library.session.search_items.is_empty()
            }
            ScrollTargetKey::LibraryPlaylistItems => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Playlists
                    && self.library.session.playlist.selected_id.is_some_and(|id| {
                        self.library
                            .session
                            .video_actions
                            .playlists
                            .iter()
                            .any(|p| p.id == id)
                    })
                    && !self.library.session.playlist.items.is_empty()
            }
            ScrollTargetKey::LibraryPlaylists => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Playlists
                    && !self.library.session.video_actions.playlists.is_empty()
            }
            ScrollTargetKey::LibraryStats => {
                self.active_tab == NavTab::Library
                    && self.library.session.active_tab == LibraryTab::Stats
                    && self
                        .library
                        .session
                        .stats
                        .as_ref()
                        .is_some_and(|s| s.entry_count > 0)
            }
            ScrollTargetKey::SettingsBody => self.active_tab == NavTab::Settings,
            ScrollTargetKey::RelatedPanel(inst) => {
                self.active_tab == NavTab::Play
                    && u32::try_from(inst)
                        .ok()
                        .and_then(|id| self.cards.get(&id))
                        .is_some_and(|c| {
                            c.related.open && !c.related.loading && !c.related.items.is_empty()
                        })
            }
            ScrollTargetKey::EmbeddedChat(inst) => {
                self.active_tab == NavTab::Play
                    && self
                        .cards
                        .get(&inst)
                        .is_some_and(|c| self.is_chat_panel_open(inst, &c.state.video_id))
            }
            ScrollTargetKey::QueueItems => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab.is_none()
                    && self.selected_queue_has_items()
            }
            ScrollTargetKey::QueueWaits => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Waits)
                    && !self.live_waits.is_empty()
            }
            ScrollTargetKey::QueueBookmarks => {
                self.queue_store.panel_open
                    && self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Bookmarks)
                    && !self.bookmarks.is_empty()
            }
            ScrollTargetKey::ChatPopup => false,
        }
    }

    /// 現在フレームでアンマウントされている全スクロールバーのドラッグ／ホバー残留状態を解除する。
    ///
    /// アンマウントされた `vertical_scrollbar_overlay` はウィンドウ `MouseMoveEvent` / `MouseUpEvent`
    /// リスナーを登録できなくなるため、ドラッグ中にタブ切替や一覧空化が起きると `is_dragging()` が
    /// 残留して全ペインの中ボタンオートスクロールやチャット自動追従を阻害するのを防ぐ。
    fn reset_unmounted_scrollbars(&self, fixed_scroll: bool, cx: &mut gpui::App) {
        let fixed = [
            (ScrollTargetKey::MainScroll, &self.main_scrollbar),
            (ScrollTargetKey::FeedList, &self.feed.list_scrollbar),
            (ScrollTargetKey::FeedChannels, &self.feed.channels_scrollbar),
            (ScrollTargetKey::SearchList, &self.search.list_scrollbar),
            (
                ScrollTargetKey::LibraryHistory,
                &self.library.history_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryFavorites,
                &self.library.favorites_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryWatchLater,
                &self.library.watch_later_scrollbar,
            ),
            (
                ScrollTargetKey::LibrarySearch,
                &self.library.search_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryPlaylistItems,
                &self.library.playlist_items_scrollbar,
            ),
            (
                ScrollTargetKey::LibraryPlaylists,
                &self.library.playlists_list_scrollbar,
            ),
            (ScrollTargetKey::LibraryStats, &self.library.stats_scrollbar),
            (
                ScrollTargetKey::SettingsBody,
                &self.settings.sections_scrollbar,
            ),
            (ScrollTargetKey::QueueItems, &self.queue_items_scrollbar),
            (ScrollTargetKey::QueueWaits, &self.queue_waits_scrollbar),
            (
                ScrollTargetKey::QueueBookmarks,
                &self.queue_bookmarks_scrollbar,
            ),
        ];
        for (key, sb) in fixed {
            let active = {
                let s = sb.read(cx);
                s.is_dragging() || s.is_hovered()
            };
            if active && !self.is_autoscroll_target_mounted(key, fixed_scroll) {
                sb.update(cx, |s, cx| {
                    s.reset_interaction(cx);
                });
            }
        }
        for (&inst, card) in &self.cards {
            if let Some(sb) = &card.related.scrollbar {
                let active = {
                    let s = sb.read(cx);
                    s.is_dragging() || s.is_hovered()
                };
                if active
                    && !self.is_autoscroll_target_mounted(
                        ScrollTargetKey::RelatedPanel(u64::from(inst)),
                        fixed_scroll,
                    )
                {
                    sb.update(cx, |s, cx| {
                        s.reset_interaction(cx);
                    });
                }
            }
        }
        for (&inst, panel) in &self.chat_panels {
            let active = {
                let s = panel.scrollbar.read(cx);
                s.is_dragging() || s.is_hovered()
            };
            if active
                && !self
                    .is_autoscroll_target_mounted(ScrollTargetKey::EmbeddedChat(inst), fixed_scroll)
            {
                panel.scrollbar.update(cx, |s, cx| {
                    s.reset_interaction(cx);
                });
            }
        }
    }

    /// 保持している全スクロールバーのドラッグ状態を強制解除し、解除が発生した場合に `true` を返す。
    pub(super) fn cancel_all_scrollbar_drags(&self, cx: &mut gpui::App) -> bool {
        let mut changed = false;
        let fixed = [
            &self.feed.list_scrollbar,
            &self.feed.channels_scrollbar,
            &self.search.list_scrollbar,
            &self.library.history_scrollbar,
            &self.library.favorites_scrollbar,
            &self.library.watch_later_scrollbar,
            &self.library.search_scrollbar,
            &self.library.playlist_items_scrollbar,
            &self.library.playlists_list_scrollbar,
            &self.library.stats_scrollbar,
            &self.settings.sections_scrollbar,
            &self.main_scrollbar,
            &self.queue_items_scrollbar,
            &self.queue_waits_scrollbar,
            &self.queue_bookmarks_scrollbar,
        ];
        for sb in fixed {
            changed |= sb.update(cx, |s, cx| s.cancel_drag(cx));
        }
        for card in self.cards.values() {
            if let Some(sb) = &card.related.scrollbar {
                changed |= sb.update(cx, |s, cx| s.cancel_drag(cx));
            }
        }
        for panel in self.chat_panels.values() {
            changed |= panel.scrollbar.update(cx, |s, cx| s.cancel_drag(cx));
        }
        changed
    }

    /// 仮想リスト可視範囲のサムネイル URL 群を `ImageCache` の保護集合へ同期する。
    ///
    /// 前フレームと同一スコープであれば `ImageCache` 内部 `Mutex` を一切取得せず即座に戻る。
    /// 読み取り済み URL の保護集合同期のみを行い、非同期画像取得は起動しない。
    fn sync_protected_thumbnail_keys(&mut self, scope: ProtectedThumbScope) {
        if self.protected_thumb_scope.as_ref() == Some(&scope) {
            return;
        }
        let keys: HashSet<String> = scope
            .urls
            .iter()
            .filter(|url| !url.is_empty())
            .cloned()
            .collect();
        self.image_cache.set_protected_keys(keys);
        self.protected_thumb_scope = Some(scope);
        self.protected_thumb_scope_key = None;
    }

    /// 世代＋可視範囲キーで先行ガードし、変化時のみ `build_urls` を評価して保護集合を更新する。
    ///
    /// 定常フレームでは URL 文字列配列の構築自体を完全にスキップし、`ImageCache` ロックも取得しない。
    fn sync_protected_thumbnail_keys_scoped(
        &mut self,
        key: ProtectedThumbScopeKey,
        build_urls: impl FnOnce(&Self) -> Vec<String>,
    ) {
        if self.protected_thumb_scope_key.as_ref() == Some(&key) {
            return;
        }
        let urls = build_urls(self);
        let keys: HashSet<String> = urls.into_iter().filter(|url| !url.is_empty()).collect();
        self.image_cache.set_protected_keys(keys);
        self.protected_thumb_scope_key = Some(key);
        self.protected_thumb_scope = None;
    }

    /// サムネイル保護集合を解除する（既に未保護であれば `ImageCache` ロックを行わない）。
    fn clear_protected_thumbnail_keys(&mut self) {
        let had_scope = self.protected_thumb_scope.take().is_some();
        let had_key = self.protected_thumb_scope_key.take().is_some();
        if had_scope || had_key {
            self.image_cache.set_protected_keys(HashSet::new());
        }
    }

    // =========================================================================
    // テーマ・密度・フォント・言語・トースト（UI 状態反映専用；DB 書込は workflow::system::settings_set 経由）
    // =========================================================================

    pub(super) fn apply_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        self.theme = Theme::from_mode(mode);
        let theme = self.theme;
        self.play_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.context_menu.input().update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.feed.sync_theme(theme, cx);
        self.search.sync_theme(theme, cx);
        self.library.sync_theme(theme, cx);
        self.settings.sync_theme(theme, cx);
        self.toast_overlay.update(cx, |v, cx| {
            v.set_theme(theme, cx);
        });
        let lang = self.lang;
        let tz = self.tz_offset_minutes;
        for panel in self.chat_panels.values() {
            panel.view.update(cx, |v, cx| {
                if v.sync_prefs(theme, lang, tz) {
                    cx.notify();
                }
            });
        }
        let show = self.sponsor_show_segments;
        for entry in self.cards.values() {
            let pos = entry.state.position;
            let dur = entry.state.duration;
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(pos, dur, theme, show, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn apply_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.density = density;
        cx.notify();
    }

    pub(crate) fn apply_ui_font(&mut self, font: UiFontFamily, cx: &mut Context<Self>) {
        self.ui_font = font;
        cx.set_global(UiFontGlobal(font));
        cx.notify();
    }

    pub(super) fn apply_language(&mut self, lang: Language, cx: &mut Context<Self>) {
        self.lang = lang;
        let placeholder = t(lang, "play.input.placeholder");
        self.play_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
        });
        let save_pl_placeholder = t(lang, "library.playlist.newPlaceholder");
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        self.context_menu.input().update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        let bm_placeholder = t(lang, "bookmark.labelPlaceholder");
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_placeholder(bm_placeholder, cx);
        });
        self.feed.sync_theme_and_lang(self.theme, lang, cx);
        self.search.sync_theme_and_lang(self.theme, lang, cx);
        self.library.sync_theme_and_lang(self.theme, lang, cx);
        self.settings.sync_theme_and_lang(self.theme, lang, cx);
        let theme = self.theme;
        let tz = self.tz_offset_minutes;
        for panel in self.chat_panels.values() {
            panel.view.update(cx, |v, cx| {
                if v.sync_prefs(theme, lang, tz) {
                    cx.notify();
                }
            });
        }
        for entry in self.cards.values() {
            entry.seek_bar.update(cx, |sb, cx| {
                sb.set_lang(lang, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn apply_sponsor_show_segments(&mut self, show: bool, cx: &mut Context<Self>) {
        self.sponsor_show_segments = show;
        let theme = self.theme;
        for entry in self.cards.values() {
            let pos = entry.state.position;
            let dur = entry.state.duration;
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(pos, dur, theme, show, cx);
            });
        }
        cx.notify();
    }

    fn push_toast(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_with_action(message, kind, None, None, NORMAL_TOAST_DURATION, cx);
    }

    fn push_toast_with_action(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        action_label: Option<SharedString>,
        action: Option<ToastAction>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let msg_shared: SharedString = message.into();
        let action_label_for_history = action_label.as_ref().map(|s| s.to_string());
        let id = self.toast_overlay.update(cx, |overlay, cx| {
            overlay.push_with_action(msg_shared.clone(), kind, action_label, action, duration, cx)
        });
        self.notice_history.push(NoticeHistoryEntry {
            id,
            msg: msg_shared.to_string(),
            at_epoch_ms: now_epoch_ms(),
            action_label: action_label_for_history,
        });
        if self.active_tab == NavTab::Settings {
            cx.notify();
        }
    }

    fn handle_toast_action(&mut self, action: ToastAction, cx: &mut Context<Self>) {
        match action {
            ToastAction::OpenDeps => {
                // 既存の節検索フィルタ・カテゴリ絞り込みで依存・診断節が隠れないよう解除してから遷移する（FR-95）
                self.settings.filter_query.clear();
                self.settings.active_category = None;
                self.settings.sections_scroll_handle = gpui::ScrollHandle::new();
                self.cancel_autoscroll(cx);
                self.settings
                    .filter_input
                    .update(cx, |i, cx| i.set_text("", cx));
                self.switch_tab(NavTab::Settings, cx);
                self.refresh_deps_status(cx);
            }
            ToastAction::OpenLogs => {
                if let Err(e) = std::fs::create_dir_all(&self.paths.log_dir) {
                    tracing::warn!(error = %e, "ログフォルダの作成に失敗しました");
                } else if let Err(e) = platform::reveal_path(&self.paths.log_dir) {
                    tracing::warn!(error = %e, "ログフォルダを開けませんでした");
                }
            }
            ToastAction::OpenFolder(path) => {
                let target = path.parent().unwrap_or(&path);
                if let Err(e) = platform::reveal_path(target) {
                    tracing::warn!(error = %e, "フォルダを開けませんでした");
                }
            }
            ToastAction::RestoreFavorite(entry) => {
                self.restore_favorite(entry, cx);
            }
            ToastAction::RestoreHistory(entry) => {
                self.restore_history(entry, cx);
            }
            ToastAction::RestorePlaylistItem {
                playlist_id,
                entry,
                lowered_tail_on_remove,
            } => {
                self.library_playlist_restore_item(playlist_id, entry, lowered_tail_on_remove, cx);
            }
            ToastAction::PlayVideo(video_id) => {
                self.play_video_from_toast(video_id, cx);
            }
        }
        cx.notify();
    }

    // =========================================================================
    // SetupWizard & 依存検出 / yt-dlp
    // =========================================================================

    fn dismiss_setup_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.setup_open {
            return;
        }
        self.setup_open = false;
        self.setup_modal_focus_index = 0;
        if self.is_update_modal_open() {
            self.update_modal_focus_state.clear();
            self.update_modal_focus_index = 0;
            window.focus(&self.update_modal_focus, cx);
        } else {
            window.blur(cx);
            self.restore_modal_prev_focus_after_blur(window, cx);
        }
        if let Err(e) = self.db.setting_set(SETTING_SETUP_DEPS_SHOWN, "on") {
            tracing::warn!(error = %e, "setup.deps_shown の保存に失敗");
        }
        cx.notify();
    }

    pub(super) fn refresh_deps_status(&mut self, cx: &mut Context<Self>) {
        self.deps_req = self.deps_req.wrapping_add(1);
        let req = self.deps_req;
        self.deps_loading = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { collect_deps_status(&db, &resolver).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.deps_req != req {
                    return;
                }
                view.deps_loading = false;
                match res {
                    Ok(list) => {
                        view.deps_list = list;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        tracing::warn!(error = %msg, "依存ツールの確認タスクに失敗");
                        view.push_toast(
                            t_fmt(view.lang, "deps.loadFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn refresh_ytdlp_status(&mut self, cx: &mut Context<Self>) {
        self.ytdlp_req = self.ytdlp_req.wrapping_add(1);
        let req = self.ytdlp_req;
        self.ytdlp_checking = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let (path, version) = resolver.status(&db).await;
                    YtDlpStatus { path, version }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.ytdlp_req != req {
                    return;
                }
                view.ytdlp_checking = false;
                view.ytdlp_status = res.ok();
                cx.notify();
            });
        })
        .detach();
    }

    fn run_ytdlp_update(&mut self, cx: &mut Context<Self>) {
        if self.ytdlp_updating {
            return;
        }
        self.ytdlp_updating = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let path = resolver.resolve(&db).await.ok_or(yt::YtError::NotFound)?;
                    yt::update(&path).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ytdlp_updating = false;
                match res {
                    Ok(Ok(out)) => {
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updated", &[("output", &out)]),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_ytdlp_status(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updateFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "ytdlp.updateFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // =========================================================================
    // 描画ヘルパ
    // =========================================================================

    fn render_nav_bar(&self, vp_w: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let compact = nav_bar_is_compact(vp_w);
        let item_gap = if compact { px(4.0) } else { px(6.0) };

        let mut nav_items = div()
            .flex()
            .items_center()
            .min_w_0()
            .when(compact, |el| el.gap_2p5())
            .when(!compact, |el| el.gap_4().flex_shrink_0());
        for tab in NavTab::ALL {
            let active = self.active_tab == tab;
            let label = t(lang, tab.label_key()).to_string();
            let group_name = match tab {
                NavTab::Play => "nav-tab-play",
                NavTab::Feed => "nav-tab-feed",
                NavTab::Search => "nav-tab-search",
                NavTab::Library => "nav-tab-library",
                NavTab::Settings => "nav-tab-settings",
            };
            let icon = img(nav_icon_source(tab.icon_path(active)))
                .w(px(16.0))
                .h(px(16.0))
                .flex_shrink_0()
                .opacity(if active { 1.0 } else { 0.88 })
                .group_hover(group_name, |s| s.opacity(1.0));
            nav_items = nav_items.child(
                div()
                    .id(("ytb-nav", tab as usize))
                    .group(group_name)
                    .flex()
                    .items_center()
                    .gap(item_gap)
                    .text_sm()
                    .whitespace_nowrap()
                    .text_color(if active {
                        theme.nav_active_fg
                    } else {
                        theme.fg_muted
                    })
                    .when(active, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
                    .when(!active, |el| el.hover(move |s| s.text_color(theme.fg)))
                    .active(move |s| s.opacity(0.75))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.request_switch_tab(tab, window, cx);
                    }))
                    .child(icon)
                    .child(label),
            );
        }

        // 共通ナビのキュー入口（右端配置・一時キュー件数バッジ付きトグル）
        let temp_count = self.queue_store.temp_queue().items.len();
        let queue_open = self.queue_store.panel_open;
        let queue_label = if temp_count > 0 {
            format!("{} ({temp_count})", t(lang, "nav.queue"))
        } else {
            t(lang, "nav.queue").to_string()
        };
        let queue_icon_path = if queue_open {
            nav_icons::QUEUE_FILLED
        } else {
            nav_icons::QUEUE
        };
        let queue_icon = img(nav_icon_source(queue_icon_path))
            .w(px(16.0))
            .h(px(16.0))
            .flex_shrink_0()
            .opacity(if queue_open { 1.0 } else { 0.88 })
            .group_hover("nav-tab-queue", |s| s.opacity(1.0));
        let queue_btn = div()
            .id("ytb-nav-queue")
            .group("nav-tab-queue")
            .flex()
            .items_center()
            .gap(item_gap)
            .text_sm()
            .whitespace_nowrap()
            .flex_shrink_0()
            .text_color(if queue_open {
                theme.nav_active_fg
            } else {
                theme.fg_muted
            })
            .when(queue_open, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
            .when(!queue_open, |el| el.hover(move |s| s.text_color(theme.fg)))
            .active(move |s| s.opacity(0.75))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_queue_panel(cx);
                cx.notify();
            }))
            .child(queue_icon)
            .child(queue_label);

        div()
            .w_full()
            .when(compact, |el| el.px_3().gap_2())
            .when(!compact, |el| el.px_6().gap_4())
            .py_3()
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .child(nav_items)
            .child(queue_btn)
    }

    fn render_deps_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut container = div().flex().flex_col().gap_2();
        if self.deps_loading {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "deps.loading").to_string()),
            );
        }
        for dep in &self.deps_list {
            let badge_text = if dep.detected {
                t(lang, "deps.ok")
            } else {
                t(lang, "deps.missing")
            };
            let badge_color = if dep.detected {
                theme.success
            } else {
                theme.danger
            };
            let detail = match (&dep.version, &dep.path) {
                (Some(v), Some(p)) => format!("{v} — {p}"),
                (Some(v), None) => v.clone(),
                (None, Some(p)) => p.clone(),
                (None, None) => "-".to_string(),
            };
            container = container.child(
                div()
                    .p_2()
                    .rounded_sm()
                    .bg(theme.bg_inset)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().text_sm().text_color(theme.fg).child(dep.name.clone()))
                            .child(div().text_xs().text_color(theme.fg_muted).child(detail)),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(badge_color)
                            .text_xs()
                            .text_color(badge_color)
                            .child(badge_text.to_string()),
                    ),
            );
        }
        container.child(div().flex().justify_end().child(button(
            "deps-recheck",
            t(lang, "deps.recheck"),
            ButtonVariant::Ghost,
            self.deps_loading,
            theme,
            cx.listener(|this, _, _, cx| {
                this.refresh_deps_status(cx);
            }),
        )))
    }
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
            if let Ok(mut tracker) = perf.tracker.try_borrow_mut() {
                tracker.record_render(render_us);
            }
            let tracker = Rc::clone(&perf.tracker);
            window.on_next_frame(move |_window, _cx| {
                let total_us = frame_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                if let Ok(mut guard) = tracker.try_borrow_mut() {
                    guard.record_frame_complete(total_us);
                }
            });
        }

        root.child(autoscroll_overlay(self.autoscroll.clone(), theme))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn ui_frame_perf_interval_flush_aligns_render_and_complete_counts() {
        let mut tracker = UiFramePerfTracker::new();
        for _ in 0..UI_FRAME_PERF_INLINE_FLUSH_INTERVAL {
            tracker.record_render(1_200);
            assert_eq!(tracker.last_flushed_render_count, 0);
            tracker.record_frame_complete(6_400);
        }
        assert_eq!(
            tracker.last_flushed_render_count,
            UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        );
        assert_eq!(
            tracker.last_flushed_frame_count,
            UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        );
        let summary_line = tracker
            .build_summary_line("interval")
            .expect("JSON サマリを構築できること");
        let parsed: serde_json::Value =
            serde_json::from_str(&summary_line).expect("有効な JSON であること");
        assert_eq!(
            parsed["render_self_ms"]["count"].as_u64(),
            Some(UI_FRAME_PERF_INLINE_FLUSH_INTERVAL)
        );
        assert_eq!(
            parsed["frame_complete_ms"]["count"].as_u64(),
            Some(UI_FRAME_PERF_INLINE_FLUSH_INTERVAL)
        );
    }
}
