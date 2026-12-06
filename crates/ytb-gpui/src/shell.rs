//! Phase 4-3a/4-3b 共通シェル・`SetupWizard`・再生画面 `/`・プレイヤーカード・統合 `QueuePanel`。
//!
//! - 最小幅 600px で 1 行に収まるナビ 6 項目（再生・フィード・検索・ライブラリ・設定・キュー開閉）
//! - 初回セットアップ `SetupWizard`（`setup.deps_shown` + `deps_status` + 「はじめる」保存）
//! - 通知トースト（自動消去・手動 `×`・アクションボタン）＋原因別 7 カテゴリ再生エラー通知（12 秒）
//! - deep link（`PendingOpenUrls::drain()` + `app://open_url`、`seq` 重複排除、動画再生・プレイリスト取込・キュー追加・プレイリスト追加）
//! - 再生画面 `/`（URL/ID 入力、150ms デバウンス＋世代管理レジュームヒント、`pip.default` 追従、`db_status`、`ytdlp_status`/`ytdlp_update`）
//! - プレイヤーカード本体（`player_list` 同期、再生/停止/終了、音量/速度、1 コマ進み/戻り、自前 `SeekBar`＋SponsorBlock、画質/字幕、ループ 3 状態、A-B リピート、ブックマーク、キュー開閉、PiP 切替＋`PiP を整列`＋前面化、スクショ、リンクコピー、チャンネル購読、`DescPanel`）
//! - 統合 `QueuePanel`（一時キュー・プレイリストキュー群・待機タブ・ブックマークタブ）

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, App, Context, Entity, FocusHandle, Focusable, IntoElement, KeystrokeEvent,
    MouseButton, Render, ScrollStrategy, SharedString, Subscription, Window,
};
use serde::Deserialize;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, oneshot};
use ytb_core::db::Db;
use ytb_core::deep_link::{OpenUrlItem, PendingOpenUrls};
use ytb_core::deps::{collect_deps_status, setup_deps_shown_enabled, SETTING_SETUP_DEPS_SHOWN};
use ytb_core::feed::FeedPoller;
use ytb_core::filter::NgMatcher;
use ytb_core::innertube::InnerTube;
use ytb_core::livewait::LiveWaitPoller;
use ytb_core::metaresolve::MetaResolver;
use ytb_core::model::{
    normalize_video_id, Channel, DepStatus, FavoriteEntry, FeedItem, FeedNewItems, FeedReadUpdated,
    FeedStatus, LiveWait, LiveWaitAddOutcome, LiveWaitStatus, PlayStatus, PlayerAction,
    PlayerEnded, PlayerState, PlayingChannel, Playlist, SettingChanged, VideoBookmark, VideoRef,
    WatchHistory, YtDlpStatus,
};
use ytb_core::mpv::{pip_default_enabled, PlayerManager, SETTING_PIP_DEFAULT};
use ytb_core::ports::{EventSink, MonitorProvider, NotifierPort};
use ytb_core::sponsor::SETTING_SHOW_SEGMENTS;
use ytb_core::util::setting_off_disabled;
use ytb_core::workflow;
use ytb_core::yt::{self, YtDlpResolver};
use ytb_core::ytapi::YtApi;

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{modal_overlay, DismissModal};
use crate::components::related_panel::{
    render_related_panel, RelatedPanelCallbacks, RelatedPanelState,
};
use crate::components::seek_bar::{SeekBar, SeekBarEvent};
use crate::components::select::{select_group, SelectOption};
use crate::components::text_input::{TextInput, TextInputEvent};
use crate::components::toast::{toast_stack, ToastAction, ToastKind, ToastQueue};
use crate::components::video_context_menu::{
    render_video_context_menu, should_close_context_menu_on_channel_block,
    should_close_context_menu_on_feed_channel_removal, should_close_context_menu_on_feed_read,
    should_close_context_menu_on_feed_reload, should_close_context_menu_on_search_reset,
    ContextMenuSource, ContextMenuTrigger, VideoContextMenuCallbacks, VideoContextMenuState,
};
use crate::components::video_row::{ThumbResolve, ThumbnailTracker};
use crate::components::virtual_list::virtual_list;
use crate::i18n::{t, t_fmt, Language, SETTING_UI_LANGUAGE};
use crate::image_cache::{make_decoder, ImageCache};
use crate::logic::ab::{ab_advance, AbState, AbStore};
use crate::logic::bookmark::{
    bookmark_compare, bookmark_title, fmt_bookmark_sec, fmt_bookmark_sec_i64,
    normalize_bookmark_label,
};
use crate::logic::context_menu::finish_playlist_add_with;
use crate::logic::deeplink::{parse_open_url, parse_time_param_from_str, OpenTarget, SeqDeduper};
use crate::logic::desc::{parse_description, DescSegment};
use crate::logic::feed::{
    channel_matches_category_filter, feed_prefetch_window, player_navigate_on_play, FeedDisplayRow,
    FeedKindFilter, SETTING_PLAYER_NAVIGATE_ON_PLAY,
};
use crate::logic::format::{
    fmt_duration, link_copy_text, quality_label, sanitize_media_title, sub_track_label,
    QUALITY_PRESETS, SPEED_PRESETS,
};
use crate::logic::livewait::{
    format_wait_status_toast, live_wait_compare, wait_add_outcome_key, wait_start_display,
};
use crate::logic::pip_tile::{pip_tile_geometry, pip_tile_grid, pip_tile_monitor};
use crate::logic::playback_error::{
    resolve_playback_error_notice, PlaybackErrorActionKind, PLAYBACK_ERROR_TOAST_DURATION,
};
use crate::logic::queue::{
    next_rand_unit, ArmTarget, LoopMode, PersistJob, PlaylistPersistOp, QueueEffects, QueueKey,
    QueuePanelSideTab, QueueStore, MAX_QUEUE_ITEMS,
};
use crate::logic::search::{next_search_count, should_fetch_more_from_backend};
use crate::logic::seek::SponsorSegment;
use crate::logic::shortcuts::{
    can_dispatch_shortcut, has_any_focused_text_input_handle, has_visible_focused_text_input,
    is_bookmark_label_input_visible, is_save_playlist_input_visible, move_index,
    resolve_selected_index, resolve_shortcut, shortcuts_enabled, ShortcutAction, ShortcutGuard,
    ShortcutRowKey, TextInputFocusState, SETTING_UI_SHORTCUTS,
};
use crate::logic::video_actions::{
    fallback_thumbnail_url, is_allowed_thumbnail_url, video_ref_from_feed, video_ref_from_search,
};
use crate::pages::feed::{
    feed_virtual_row_height, now_epoch_ms, render_feed_channel_header_row,
    render_feed_dropdown_overlay, render_feed_load_more_row, render_feed_page, render_feed_row,
    should_close_feed_dropdown, FeedClickCb, FeedDropdownCallbacks, FeedDropdownKind,
    FeedPageCallbacks, FeedPageState, FeedReloadApplyResult, FeedRowCallbacks, FeedRowRenderCtx,
    FEED_NARROW_BREAKPOINT_PX, FEED_PREFETCH_BUCKET_SIZE, FEED_THUMB_PREFETCH_WINDOW,
};
use crate::pages::search::{
    render_search_load_more_row, render_search_page, render_search_row, search_is_narrow_layout,
    search_virtual_row_height, SearchClickCb, SearchPageCallbacks, SearchPageState,
    SearchRowCallbacks, SearchRowRenderCtx, SEARCH_PREFETCH_BUCKET_SIZE,
    SEARCH_THUMB_PREFETCH_WINDOW,
};
use crate::platform;
use crate::platform::paths::AppPaths;
use crate::theme::{Density, Theme, ThemeMode, SETTING_UI_DENSITY, SETTING_UI_THEME};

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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SponsorSegmentsEvent {
    instance_id: u32,
    video_id: String,
    segments: Vec<SponsorSegment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SponsorSkippedEvent {
    category: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayerIdEvent {
    instance_id: u32,
}

/// シェル構築時に渡す依存一式。
pub struct ShellInit {
    pub db: Db,
    pub paths: AppPaths,
    pub rt_handle: TokioHandle,
    pub players: Arc<PlayerManager>,
    pub ytdlp_resolver: YtDlpResolver,
    pub ytapi: Arc<YtApi>,
    pub innertube: Arc<InnerTube>,
    pub ng: Arc<NgMatcher>,
    pub feed_poller: Arc<FeedPoller>,
    pub meta_resolver: Arc<MetaResolver>,
    pub live_wait: Arc<LiveWaitPoller>,
    pub event_sink: Arc<dyn EventSink>,
    pub event_rx: broadcast::Receiver<(String, serde_json::Value)>,
    pub pending_urls: Arc<PendingOpenUrls>,
    pub notifier: Arc<dyn NotifierPort>,
    pub monitor_provider: Arc<dyn MonitorProvider>,
    pub image_cache: ImageCache,
    pub initial_theme: ThemeMode,
    pub initial_density: Density,
    pub initial_lang: Language,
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
    desc_error: Option<String>,
    desc_req: u64,
    desc_video_id: String,
    related: RelatedPanelState,
}

/// ショートカット移動時のスクロール先。
enum ShortcutScrollTarget {
    Related { instance_id: u32, row_idx: usize },
    Feed { display_idx: usize },
    Search { row_idx: usize },
}

/// ショートカット `Enter` 時の再生ターゲット。
#[derive(Clone)]
enum ShortcutPlayTarget {
    Related(String),
    Feed(Box<FeedItem>),
    Search(String),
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

pub struct ShellView {
    db: Db,
    paths: AppPaths,
    rt_handle: TokioHandle,
    players: Arc<PlayerManager>,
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
    thumbs: ThumbnailTracker,

    active_tab: NavTab,
    theme_mode: ThemeMode,
    theme: Theme,
    density: Density,
    lang: Language,
    first_frame_logged: bool,

    // SetupWizard & 依存検出
    setup_open: bool,
    setup_focus: FocusHandle,
    deps_list: Vec<DepStatus>,
    deps_loading: bool,

    // 再生画面 `/`
    play_input: Entity<TextInput>,
    resume_hint: Option<WatchHistory>,
    resume_req: u64,
    pip_default: bool,
    sponsor_show_segments: bool,
    db_schema_version: Option<u32>,
    db_error: Option<String>,
    ytdlp_status: Option<YtDlpStatus>,
    ytdlp_checking: bool,
    ytdlp_updating: bool,

    // プレイヤーカード群・先着 SponsorBlock 区間キャッシュ
    cards: BTreeMap<u32, PlayerCardEntry>,
    sponsor_segments: BTreeMap<u32, (String, Vec<SponsorSegment>)>,
    pip_tile_busy: bool,

    // deep link 重複排除・初期化待機キュー
    deeplink_dedup: SeqDeduper,
    queue_init_done: bool,
    pending_queue_deeplinks: Vec<OpenTarget>,

    // Phase 4-3b キュー・ループ・A-B・ブックマーク・ライブ待機
    queue_store: QueueStore,
    queue_add_pending: VecDeque<(String, u64)>,
    queue_add_in_flight: bool,
    queue_clear_gen: u64,
    arm_in_flight: HashSet<u32>,
    arm_pending: HashMap<u32, VecDeque<ArmTarget>>,
    persist_queue: VecDeque<PersistJob>,
    persist_in_flight: bool,
    persist_drain_waiters: Vec<oneshot::Sender<()>>,
    queue_starting: HashSet<QueueKey>,
    save_playlist_open: bool,
    save_playlist_busy: bool,
    save_playlist_input: Entity<TextInput>,

    ab_store: AbStore,
    ab_in_flight: HashSet<u32>,

    bookmarks: Vec<VideoBookmark>,
    bookmarks_req: u64,
    bookmark_editing_id: Option<i64>,
    bookmark_edit_gen: u64,
    bookmark_label_saving: bool,
    bookmark_label_input: Entity<TextInput>,

    live_waits: Vec<LiveWait>,
    live_waits_req: u64,
    tz_offset_minutes: i32,

    // Phase 4-3c 共有コンテキストメニュー・行アクション多重送信ガード・一覧ショートカット
    context_menu: VideoContextMenuState,
    fav_in_flight: HashSet<String>,
    watch_later_in_flight: HashSet<String>,
    live_wait_in_flight: HashSet<String>,
    shortcuts_enabled: bool,
    shortcuts_event_seen: bool,
    shortcuts_req: u64,
    shortcut_selected: Option<ShortcutRowKey>,
    _keystroke_sub: Subscription,

    // Phase 4-4 購読フィード画面 `/feed`・Phase 4-5 検索画面 `/search`・再生時自動遷移・M6 ベンチマーク
    feed: FeedPageState,
    search: SearchPageState,
    navigate_on_play: bool,
    navigate_on_play_event_seen: bool,
    navigate_on_play_req: u64,
    m6_bench: Option<M6BenchState>,

    // 通知トースト
    toasts: ToastQueue,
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

        cx.subscribe(
            &play_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    this.schedule_resume_hint(cx);
                }
                TextInputEvent::Submit(_) => {
                    this.trigger_play_from_input(false, None, cx);
                }
                TextInputEvent::Cancel => {}
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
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
                    this.save_playlist_open = false;
                    cx.notify();
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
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
                    this.bookmark_editing_id = None;
                    this.bookmark_edit_gen = this.bookmark_edit_gen.wrapping_add(1);
                    cx.notify();
                }
                TextInputEvent::Focus => {
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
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
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                    {
                        window.blur();
                    }
                    this.close_video_context_menu(cx);
                }
                TextInputEvent::Focus => {}
            },
        )
        .detach();

        let _keystroke_sub = cx.observe_keystrokes(|this, ev, window, cx| {
            this.on_global_keystroke(ev, window, cx);
        });

        // 起動時設定の先読み（pip.default / sponsor.show_segments / setup.deps_shown / db_status）
        let pip_default =
            pip_default_enabled(init.db.setting_get(SETTING_PIP_DEFAULT).ok().flatten());
        let sponsor_show_segments =
            setting_off_disabled(init.db.setting_get(SETTING_SHOW_SEGMENTS).ok().flatten());
        let setup_open = !init.paths.isolated_perf
            && !setup_deps_shown_enabled(
                init.db.setting_get(SETTING_SETUP_DEPS_SHOWN).ok().flatten(),
            );
        let (db_schema_version, db_error) = match init.db.schema_version() {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let isolated_perf = init.paths.isolated_perf;
        let tz_offset_minutes = init.db.local_tz_offset_minutes().unwrap_or(0);

        // 起動時に保留されていた deep link をドレインする
        let drained_urls = init.pending_urls.drain();
        // 既存プレイヤー一覧を初期同期する
        let initial_players = init.players.list();

        let mut view = Self {
            db: init.db,
            paths: init.paths,
            rt_handle: init.rt_handle,
            players: init.players,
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
            thumbs: ThumbnailTracker::new(),
            active_tab: NavTab::Play,
            theme_mode: init.initial_theme,
            theme,
            density: init.initial_density,
            lang: init.initial_lang,
            first_frame_logged: false,
            setup_open,
            setup_focus: cx.focus_handle(),
            deps_list: Vec::new(),
            deps_loading: false,
            play_input,
            resume_hint: None,
            resume_req: 0,
            pip_default,
            sponsor_show_segments,
            db_schema_version,
            db_error,
            ytdlp_status: None,
            ytdlp_checking: true,
            ytdlp_updating: false,
            cards: BTreeMap::new(),
            sponsor_segments: BTreeMap::new(),
            pip_tile_busy: false,
            deeplink_dedup: SeqDeduper::new(),
            queue_init_done: false,
            pending_queue_deeplinks: Vec::new(),
            queue_store: QueueStore::new(),
            queue_add_pending: VecDeque::new(),
            queue_add_in_flight: false,
            queue_clear_gen: 0,
            arm_in_flight: HashSet::new(),
            arm_pending: HashMap::new(),
            persist_queue: VecDeque::new(),
            persist_in_flight: false,
            persist_drain_waiters: Vec::new(),
            queue_starting: HashSet::new(),
            save_playlist_open: false,
            save_playlist_busy: false,
            save_playlist_input,
            ab_store: AbStore::new(),
            ab_in_flight: HashSet::new(),
            bookmarks: Vec::new(),
            bookmarks_req: 0,
            bookmark_editing_id: None,
            bookmark_edit_gen: 0,
            bookmark_label_saving: false,
            bookmark_label_input,
            live_waits: Vec::new(),
            live_waits_req: 0,
            tz_offset_minutes,
            context_menu: VideoContextMenuState::new(context_menu_input),
            fav_in_flight: HashSet::new(),
            watch_later_in_flight: HashSet::new(),
            live_wait_in_flight: HashSet::new(),
            shortcuts_enabled: false,
            shortcuts_event_seen: false,
            shortcuts_req: 0,
            shortcut_selected: None,
            _keystroke_sub,
            feed: FeedPageState::new(feed_sub_input, feed_new_cat_input),
            search: SearchPageState::new(search_query_input),
            navigate_on_play: true,
            navigate_on_play_event_seen: false,
            navigate_on_play_req: 0,
            m6_bench: init_m6_bench_state(isolated_perf),
            toasts: ToastQueue::new(5),
        };

        for state in initial_players {
            view.upsert_player_state(state, cx);
        }

        for item in drained_urls {
            view.handle_open_url_item(item, cx);
        }

        // 起動直後にキュー・ブックマーク・ライブ待機を復元し、yt-dlp / SetupWizard を初期化する
        view.init_queue(cx);
        view.refresh_bookmarks(cx);
        view.refresh_live_waits(cx);
        view.refresh_ytdlp_status(cx);
        if view.setup_open {
            window.focus(&view.setup_focus);
            view.refresh_deps_status(cx);
        }

        // イベントバス購読（イベント到着時のみ起床するためアイドル起床 M5 == 0.0）
        let mut rx = init.event_rx;
        cx.spawn_in(window, async move |this, cx| loop {
            match rx.recv().await {
                Ok((event, payload)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.handle_core_event(&event, payload, cx);
                    });
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "UI イベント購読が遅延したため一部イベントをスキップしました"
                    );
                    let _ = this.update(cx, |view, cx| {
                        let live = view.players.list();
                        let live_ids: HashSet<u32> =
                            live.iter().map(|state| state.instance_id).collect();
                        view.cards.retain(|id, _| live_ids.contains(id));
                        view.sponsor_segments.retain(|id, _| live_ids.contains(id));
                        view.ab_store.retain_instances(&live_ids);
                        let q_fx = view.queue_store.retain_live_instances(&live_ids);
                        view.apply_queue_effects(q_fx, cx);
                        for state in live {
                            view.upsert_player_state(state, cx);
                        }
                        view.refresh_resume_hint_now(cx);
                        view.refresh_live_waits(cx);
                        view.refresh_bookmarks(cx);
                        view.refresh_shortcuts(cx);
                        view.refresh_navigate_on_play(cx);
                        view.prune_shortcut_selection();
                        let close_stale_menu = matches!(
                            view.context_menu.target.as_ref(),
                            Some(target)
                                if matches!(
                                    target.source,
                                    ContextMenuSource::RelatedPanel { instance_id }
                                        if !view.cards.contains_key(&instance_id)
                                )
                        );
                        if close_stale_menu {
                            view.close_video_context_menu(cx);
                        }
                        view.refresh_all_open_related_video_actions(cx);
                        if view.active_tab == NavTab::Feed {
                            view.feed_refresh_all(cx);
                        }
                        cx.notify();
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        })
        .detach();

        // イベント購読登録後に ui.shortcuts・player.navigate_on_play を非同期初期読込する
        // （遅延読込による settings://changed 上書き防止付き）
        view.init_shortcuts(cx);
        view.init_navigate_on_play(cx);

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

    // =========================================================================
    // コアイベント処理
    // =========================================================================

    fn handle_core_event(
        &mut self,
        event: &str,
        payload: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        match event {
            "app://open_url" => {
                if let Ok(item) = serde_json::from_value::<OpenUrlItem>(payload) {
                    self.handle_open_url_item(item, cx);
                }
            }
            "player://state" => {
                if let Ok(state) = serde_json::from_value::<PlayerState>(payload) {
                    self.upsert_player_state(state, cx);
                    cx.notify();
                }
            }
            "player://ended" => {
                if let Ok(ev) = serde_json::from_value::<PlayerEnded>(payload) {
                    if ev.reason == "error" {
                        let notice = resolve_playback_error_notice(
                            self.lang,
                            &ev.video_id,
                            ev.error_kind.as_deref(),
                            ev.error_detail.as_deref(),
                        );
                        let action = notice.action_kind.map(|k| match k {
                            PlaybackErrorActionKind::OpenDeps => ToastAction::OpenDeps,
                            PlaybackErrorActionKind::OpenLogs => ToastAction::OpenLogs,
                        });
                        let action_label = notice
                            .action_label_key
                            .map(|k| SharedString::from(t(self.lang, k).to_string()));
                        self.push_toast_with_action(
                            notice.msg,
                            ToastKind::Danger,
                            action_label,
                            action,
                            PLAYBACK_ERROR_TOAST_DURATION,
                            cx,
                        );
                    }
                    // 動画終了・継続遷移とも mpv 側で A-B は解除される
                    self.ab_store.drop_instance(ev.instance_id);
                    let q_fx = self.queue_store.on_player_ended(&ev);
                    self.apply_queue_effects(q_fx, cx);
                    if ev.closed {
                        self.cards.remove(&ev.instance_id);
                        self.sponsor_segments.remove(&ev.instance_id);
                        self.close_context_menu_if_source_card(ev.instance_id, cx);
                        self.prune_shortcut_selection();
                    }
                    self.refresh_resume_hint_now(cx);
                    cx.notify();
                }
            }
            "player://closed" => {
                if let Ok(ev) = serde_json::from_value::<PlayerIdEvent>(payload) {
                    self.ab_store.drop_instance(ev.instance_id);
                    let q_fx = self.queue_store.on_player_closed(ev.instance_id);
                    self.apply_queue_effects(q_fx, cx);
                    self.cards.remove(&ev.instance_id);
                    self.sponsor_segments.remove(&ev.instance_id);
                    self.close_context_menu_if_source_card(ev.instance_id, cx);
                    self.prune_shortcut_selection();
                    self.refresh_resume_hint_now(cx);
                    cx.notify();
                }
            }
            "player://restarted" => {
                if let Ok(ev) = serde_json::from_value::<PlayerIdEvent>(payload) {
                    self.ab_store.drop_instance(ev.instance_id);
                    let id_str = ev.instance_id.to_string();
                    self.push_toast(
                        t_fmt(self.lang, "player.restarted", &[("id", &id_str)]),
                        ToastKind::Warn,
                        cx,
                    );
                }
            }
            "livewait://changed" => {
                self.refresh_live_waits(cx);
            }
            "library://playlists_changed" => {
                self.refresh_all_open_related_video_actions(cx);
            }
            "feed://new_items" => {
                if self.active_tab == NavTab::Feed {
                    if let Ok(ev) = serde_json::from_value::<FeedNewItems>(payload) {
                        let count_str = ev.count.to_string();
                        self.push_toast(
                            t_fmt(self.lang, "feed.newItems", &[("count", &count_str)]),
                            ToastKind::Info,
                            cx,
                        );
                        self.feed_load_items(cx);
                    }
                }
            }
            "feed://status" => {
                if self.active_tab == NavTab::Feed {
                    if let Ok(ev) = serde_json::from_value::<FeedStatus>(payload) {
                        let kind = match ev.level.as_str() {
                            "error" => ToastKind::Danger,
                            "warn" => ToastKind::Warn,
                            _ => ToastKind::Info,
                        };
                        self.push_toast(
                            t_fmt(self.lang, "feed.statusEvent", &[("message", &ev.message)]),
                            kind,
                            cx,
                        );
                    }
                }
            }
            "feed://kind_updated" => {
                if self.active_tab == NavTab::Feed {
                    self.feed_load_items(cx);
                }
            }
            "feed://read_updated" => {
                if self.active_tab == NavTab::Feed {
                    let _ = serde_json::from_value::<FeedReadUpdated>(payload);
                    self.feed_load_items(cx);
                }
            }
            "livewait://status" => {
                if let Ok(ev) = serde_json::from_value::<LiveWaitStatus>(payload) {
                    let kind = match ev.level.as_str() {
                        "error" => ToastKind::Danger,
                        "warn" => ToastKind::Warn,
                        _ => ToastKind::Info,
                    };
                    let msg = format_wait_status_toast(self.lang, &ev.message);
                    self.push_toast(msg, kind, cx);
                }
            }
            "sponsor://segments" => {
                if let Ok(ev) = serde_json::from_value::<SponsorSegmentsEvent>(payload) {
                    // player://state より先に届いた場合でも欠落させないよう独立マップへ保持する
                    self.sponsor_segments
                        .insert(ev.instance_id, (ev.video_id.clone(), ev.segments.clone()));
                    if let Some(entry) = self.cards.get(&ev.instance_id) {
                        if entry.state.video_id == ev.video_id {
                            entry.seek_bar.update(cx, |sb, cx| {
                                sb.set_segments(ev.segments, cx);
                            });
                        }
                    }
                }
            }
            "sponsor://skipped" => {
                if let Ok(ev) = serde_json::from_value::<SponsorSkippedEvent>(payload) {
                    let key = if ev.action == "notify" {
                        "player.sponsor.notify"
                    } else {
                        "player.sponsor.skipped"
                    };
                    self.push_toast(
                        t_fmt(self.lang, key, &[("category", &ev.category)]),
                        ToastKind::Info,
                        cx,
                    );
                }
            }
            "settings://changed" => {
                if let Ok(ev) = serde_json::from_value::<SettingChanged>(payload) {
                    if ev.key == SETTING_PIP_DEFAULT {
                        self.pip_default = pip_default_enabled(Some(ev.value));
                        cx.notify();
                    } else if ev.key == SETTING_SHOW_SEGMENTS {
                        self.sponsor_show_segments = setting_off_disabled(Some(ev.value));
                        let theme = self.theme;
                        let show = self.sponsor_show_segments;
                        for entry in self.cards.values() {
                            let pos = entry.state.position;
                            let dur = entry.state.duration;
                            entry.seek_bar.update(cx, |sb, cx| {
                                sb.update_state(pos, dur, theme, show, cx);
                            });
                        }
                        cx.notify();
                    } else if ev.key == SETTING_UI_SHORTCUTS {
                        self.shortcuts_event_seen = true;
                        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
                        self.shortcuts_enabled = shortcuts_enabled(Some(&ev.value));
                        if !self.shortcuts_enabled {
                            self.shortcut_selected = None;
                        }
                        cx.notify();
                    } else if ev.key == SETTING_PLAYER_NAVIGATE_ON_PLAY {
                        self.navigate_on_play_event_seen = true;
                        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
                        self.navigate_on_play = player_navigate_on_play(Some(&ev.value));
                    }
                }
            }
            _ => {}
        }
    }

    // =========================================================================
    // deep link 処理
    // =========================================================================

    fn handle_open_url_item(&mut self, item: OpenUrlItem, cx: &mut Context<Self>) {
        if !self.deeplink_dedup.accept(item.seq) {
            return;
        }
        match parse_open_url(&item.url) {
            Some(OpenTarget::Video {
                video_id,
                start_sec,
            }) => {
                self.switch_tab(NavTab::Play, cx);
                let players = Arc::clone(&self.players);
                let db = self.db.clone();
                let rt = self.rt_handle.clone();
                let vid_for_msg = video_id.clone();
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            workflow::player::play_video(
                                &video_id, false, None, None, start_sec, &players, &db,
                            )
                            .await
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok(_)) => {
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.playing", &[("videoId", &vid_for_msg)]),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            Some(OpenTarget::Playlist { url }) => {
                let ytapi = Arc::clone(&self.ytapi);
                let resolver = self.ytdlp_resolver.clone();
                let db = self.db.clone();
                let meta_resolver = Arc::clone(&self.meta_resolver);
                let event_sink = Arc::clone(&self.event_sink);
                let rt = self.rt_handle.clone();
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            let pl = workflow::playlist::import_playlist(
                                &url, None, &ytapi, &resolver, &db,
                            )
                            .await?;
                            if pl.item_count > 0 {
                                meta_resolver.wake_now();
                            }
                            if let Ok(val) = serde_json::to_value(&pl) {
                                event_sink.emit_json("library://playlists_changed", val);
                            }
                            Ok::<_, workflow::WorkflowError>(pl)
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok(pl)) => {
                            let count_s = pl.item_count.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "deeplink.imported",
                                    &[("name", &pl.name), ("count", &count_s)],
                                ),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            Some(target @ (OpenTarget::Queue { .. } | OpenTarget::PlaylistAdd { .. })) => {
                if self.queue_init_done {
                    self.dispatch_queue_or_playlist_add(target, cx);
                } else {
                    self.pending_queue_deeplinks.push(target);
                }
            }
            None => {
                self.push_toast(
                    t(self.lang, "deeplink.unsupported").to_string(),
                    ToastKind::Warn,
                    cx,
                );
            }
        }
    }

    // =========================================================================
    // テーマ・密度・言語・トースト
    // =========================================================================

    fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        self.theme = Theme::from_mode(mode);
        let theme = self.theme;
        self.play_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.context_menu.input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        self.feed.sync_theme(theme, cx);
        self.search.sync_theme(theme, cx);
        let show = self.sponsor_show_segments;
        for entry in self.cards.values() {
            let pos = entry.state.position;
            let dur = entry.state.duration;
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(pos, dur, theme, show, cx);
            });
        }
        if let Err(e) = self.db.setting_set(SETTING_UI_THEME, mode.as_str()) {
            tracing::warn!(error = %e, "ui.theme の保存に失敗");
        }
        cx.notify();
    }

    fn set_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.density = density;
        if let Err(e) = self.db.setting_set(SETTING_UI_DENSITY, density.as_str()) {
            tracing::warn!(error = %e, "ui.density の保存に失敗");
        }
        cx.notify();
    }

    fn set_language(&mut self, lang: Language, cx: &mut Context<Self>) {
        self.lang = lang;
        let placeholder = t(lang, "play.input.placeholder");
        self.play_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
        });
        let save_pl_placeholder = t(lang, "library.playlist.newPlaceholder");
        self.save_playlist_input.update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        self.context_menu.input.update(cx, |input, cx| {
            input.set_placeholder(save_pl_placeholder, cx);
        });
        let bm_placeholder = t(lang, "bookmark.labelPlaceholder");
        self.bookmark_label_input.update(cx, |input, cx| {
            input.set_placeholder(bm_placeholder, cx);
        });
        self.feed.sync_theme_and_lang(self.theme, lang, cx);
        self.search.sync_theme_and_lang(self.theme, lang, cx);
        if let Err(e) = self.db.setting_set(SETTING_UI_LANGUAGE, lang.as_str()) {
            tracing::warn!(error = %e, "ui.language の保存に失敗");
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
        let id = self
            .toasts
            .push_with_action(message, kind, action_label, action);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                if view.toasts.dismiss(id) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn handle_toast_action(&mut self, id: u64, action: ToastAction, cx: &mut Context<Self>) {
        self.toasts.dismiss(id);
        match action {
            ToastAction::OpenDeps => {
                self.switch_tab(NavTab::Settings, cx);
                self.refresh_deps_status(cx);
            }
            ToastAction::OpenLogs => {
                if let Err(e) = platform::reveal_path(&self.paths.log_dir) {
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
        self.setup_open = false;
        window.blur();
        if let Err(e) = self.db.setting_set(SETTING_SETUP_DEPS_SHOWN, "on") {
            tracing::warn!(error = %e, "setup.deps_shown の保存に失敗");
        }
        cx.notify();
    }

    fn refresh_deps_status(&mut self, cx: &mut Context<Self>) {
        self.deps_loading = true;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { collect_deps_status(&db, &resolver).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.deps_loading = false;
                if let Ok(list) = res {
                    view.deps_list = list;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_ytdlp_status(&mut self, cx: &mut Context<Self>) {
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
    // 再生画面 `/`（150ms デバウンス＋世代管理レジュームヒント・再生開始）
    // =========================================================================

    fn schedule_resume_hint(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        self.resume_req = self.resume_req.saturating_add(1);
        let req = self.resume_req;
        if query.is_empty() {
            self.resume_hint = None;
            cx.notify();
            return;
        }
        // 入力の動画 ID が既存の resume_hint と一致しなくなったらデバウンス完了を待たず即クリアする
        if let Some(hint) = &self.resume_hint {
            if normalize_video_id(&query).as_deref() != Some(hint.video_id.as_str()) {
                self.resume_hint = None;
                cx.notify();
            }
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.resume_req == req {
                    view.fetch_resume_hint(req, query, cx);
                }
            });
        })
        .detach();
    }

    fn refresh_resume_hint_now(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        self.resume_req = self.resume_req.saturating_add(1);
        let req = self.resume_req;
        if query.is_empty() {
            self.resume_hint = None;
            return;
        }
        self.fetch_resume_hint(req, query, cx);
    }

    fn fetch_resume_hint(&mut self, req: u64, query: String, cx: &mut Context<Self>) {
        let Some(video_id) = normalize_video_id(&query) else {
            self.resume_hint = None;
            cx.notify();
            return;
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || db.history_get(&video_id))
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten();
            let _ = this.update(cx, |view, cx| {
                if view.resume_req != req {
                    return;
                }
                let current_query = view.play_input.read(cx).text().trim().to_string();
                if current_query != query {
                    return;
                }
                view.resume_hint = res.filter(|h| !h.completed && h.position_sec > 0);
                cx.notify();
            });
        })
        .detach();
    }

    fn trigger_play_from_input(&mut self, resume: bool, pip: Option<bool>, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        if query.is_empty() {
            return;
        }
        let query_video_id = normalize_video_id(&query);
        let resume_pos_if_applied = if resume && parse_time_param_from_str(&query).is_none() {
            self.resume_hint
                .as_ref()
                .filter(|h| query_video_id.as_deref() == Some(h.video_id.as_str()))
                .map(|h| h.position_sec as f64)
        } else {
            None
        };
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&query, resume, pip, None, None, &players, &db)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if let Some(pos) = resume_pos_if_applied {
                        let pos_str = fmt_duration(pos);
                        view.push_toast(
                            t_fmt(view.lang, "player.resumeApplied", &[("position", &pos_str)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    // =========================================================================
    // プレイヤーカード管理・操作・PiP 整列・購読・概要欄
    // =========================================================================

    fn upsert_player_state(&mut self, state: PlayerState, cx: &mut Context<Self>) {
        let instance_id = state.instance_id;
        let video_id = state.video_id.clone();
        let theme = self.theme;
        let show_segments = self.sponsor_show_segments;

        let mut need_channel_fetch = false;
        let mut need_desc_fetch = false;

        let cached_segments = self
            .sponsor_segments
            .get(&instance_id)
            .filter(|(vid, _)| vid == &video_id)
            .map(|(_, segs)| segs.clone());

        if let Some(entry) = self.cards.get_mut(&instance_id) {
            let video_changed = entry.state.video_id != video_id;
            if video_changed {
                self.ab_store.drop_instance(instance_id);
            }
            entry.state = state.clone();
            entry.seek_bar.update(cx, |sb, cx| {
                sb.update_state(state.position, state.duration, theme, show_segments, cx);
                if video_changed {
                    sb.set_segments(cached_segments.unwrap_or_default(), cx);
                }
            });
            if entry.channel_video_id != video_id {
                entry.channel_video_id = video_id.clone();
                entry.channel = None;
                entry.subscribing = false;
                need_channel_fetch = true;
            }
            if entry.desc_open && entry.desc_video_id != video_id {
                need_desc_fetch = true;
            }
        } else {
            let seek_bar = cx.new(|cx| SeekBar::new(cx, theme, show_segments));
            seek_bar.update(cx, |sb, cx| {
                sb.update_state(state.position, state.duration, theme, show_segments, cx);
                if let Some(segs) = cached_segments {
                    sb.set_segments(segs, cx);
                }
            });
            cx.subscribe(
                &seek_bar,
                move |this, _, event: &SeekBarEvent, cx| match *event {
                    SeekBarEvent::Seek(seconds) => {
                        this.send_player_action(instance_id, PlayerAction::Seek { seconds }, cx);
                    }
                    SeekBarEvent::Focus => {
                        this.close_video_context_menu(cx);
                    }
                },
            )
            .detach();

            self.cards.insert(
                instance_id,
                PlayerCardEntry {
                    state,
                    seek_bar,
                    channel: None,
                    channel_video_id: video_id.clone(),
                    channel_req: 0,
                    subscribing: false,
                    desc_open: false,
                    desc_loading: false,
                    desc_text: None,
                    desc_error: None,
                    desc_req: 0,
                    desc_video_id: String::new(),
                    related: RelatedPanelState::new(),
                },
            );
            need_channel_fetch = true;
        }

        if need_channel_fetch {
            self.fetch_playing_channel(instance_id, video_id.clone(), cx);
        }
        if need_desc_fetch {
            self.fetch_description_for_card(instance_id, video_id, cx);
        }

        // フォールバック表示のキュー項目を、再生で届いた実タイトルで補完する（仕様決定 BD）
        if let Some(entry) = self.cards.get(&instance_id) {
            let vid = entry.state.video_id.clone();
            let title = entry.state.media_title.clone();
            let q_fx = self.queue_store.on_player_media_title(&vid, &title);
            self.apply_queue_effects(q_fx, cx);
        }
    }

    fn send_player_action(
        &mut self,
        instance_id: u32,
        action: PlayerAction,
        cx: &mut Context<Self>,
    ) {
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { players.control(instance_id, &action).await })
                .await;
            if let Ok(Err(e)) = res {
                let msg = e.to_string();
                let _ = this.update(cx, |view, cx| {
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn close_player(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move { players.close(instance_id).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.cards.remove(&instance_id);
                view.sponsor_segments.remove(&instance_id);
                view.close_context_menu_if_source_card(instance_id, cx);
                view.prune_shortcut_selection();
                view.refresh_resume_hint_now(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn take_screenshot(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let dir = self.paths.data_dir.join("screenshots");
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::player_screenshot(instance_id, &dir, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(path)) => {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("screenshot.png")
                        .to_string();
                    let label = SharedString::from(
                        t(view.lang, "player.screenshot.openFolder").to_string(),
                    );
                    view.push_toast_with_action(
                        t_fmt(view.lang, "player.screenshot.saved", &[("name", &name)]),
                        ToastKind::Success,
                        Some(label),
                        Some(ToastAction::OpenFolder(path)),
                        NORMAL_TOAST_DURATION,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn tile_pip_windows(&mut self, cx: &mut Context<Self>) {
        if self.pip_tile_busy {
            return;
        }
        let pip_ids: Vec<u32> = self
            .cards
            .values()
            .filter(|c| c.state.pip)
            .map(|c| c.state.instance_id)
            .collect();
        if pip_ids.is_empty() {
            return;
        }
        self.pip_tile_busy = true;
        let monitor_provider = Arc::clone(&self.monitor_provider);
        let db = self.db.clone();
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let total = pip_ids.len();
            let outcome = rt
                .spawn(async move {
                    let monitors = monitor_provider.list_monitors();
                    let saved = db.setting_get(SETTING_WINDOW_SCREEN).ok().flatten();
                    let Some(target) = pip_tile_monitor(&monitors, saved.as_deref()) else {
                        return Err::<(usize, Option<String>), &'static str>("no_monitor");
                    };
                    let (cols, rows) = pip_tile_grid(pip_ids.len());
                    let mut ok_count = 0usize;
                    let mut first_err: Option<String> = None;
                    for (idx, id) in pip_ids.into_iter().enumerate() {
                        let geometry =
                            pip_tile_geometry(idx, cols, rows, target.width, target.height);
                        match players
                            .control(id, &PlayerAction::PipTile { geometry })
                            .await
                        {
                            Ok(()) => ok_count += 1,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e.to_string());
                                }
                            }
                        }
                    }
                    Ok((ok_count, first_err))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.pip_tile_busy = false;
                match outcome {
                    Ok(Err("no_monitor")) => {
                        view.push_toast(
                            t(view.lang, "player.pipTile.noMonitor").to_string(),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Ok(Ok((ok, None))) => {
                        let count_s = ok.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.done", &[("count", &count_s)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Ok((ok, Some(err)))) if ok > 0 => {
                        let ok_s = ok.to_string();
                        let total_s = total.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "player.pipTile.partial",
                                &[("ok", &ok_s), ("total", &total_s), ("message", &err)],
                            ),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Ok(Ok((_, Some(err)))) => {
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", &err)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Ok(Err(other)) => {
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", other)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", &msg)]),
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

    fn fetch_playing_channel(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.channel_req = entry.channel_req.saturating_add(1);
        let req = entry.channel_req;
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        let vid_clone = video_id.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::channel::playing_channel(
                        &vid_clone, &db, &ytapi, &innertube, &resolver,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if entry.channel_req == req && entry.state.video_id == video_id {
                        if let Ok(Ok(ch)) = res {
                            entry.channel = Some(ch);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn subscribe_card_channel(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        if entry.subscribing {
            return;
        }
        let Some(input) = entry.channel.as_ref().and_then(|c| c.input.clone()) else {
            return;
        };
        let target_video_id = entry.channel_video_id.clone();
        let raw_input = input.clone();
        entry.subscribing = true;
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel(
                        &input, None, &db, &poller, &ytapi, &resolver,
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if entry.channel_video_id == target_video_id {
                        entry.subscribing = false;
                        if let Ok(Ok(ch)) = &res {
                            entry.channel = Some(PlayingChannel {
                                input: Some(ch.channel_id.clone()),
                                title: Some(ch.title.clone()),
                                subscribed: true,
                            });
                        }
                    }
                }
                if let Ok(Ok(ch)) = &res {
                    view.sync_subscribed_channel(ch, &raw_input, cx);
                }
                match res {
                    Ok(Ok(ch)) => {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "player.channel.subscribeDone",
                                &[("title", &ch.title)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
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

    fn toggle_description(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.desc_open = !entry.desc_open;
        if entry.desc_open {
            let video_id = entry.state.video_id.clone();
            self.fetch_description_for_card(instance_id, video_id, cx);
        } else {
            // キャッシュしない（FR-33: 開くたびに再取得）
            entry.desc_req = entry.desc_req.saturating_add(1);
            entry.desc_loading = false;
            entry.desc_text = None;
            entry.desc_error = None;
            entry.desc_video_id.clear();
            cx.notify();
        }
    }

    fn fetch_description_for_card(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.desc_req = entry.desc_req.saturating_add(1);
        let req = entry.desc_req;
        entry.desc_loading = true;
        entry.desc_text = None;
        entry.desc_error = None;
        entry.desc_video_id = video_id.clone();

        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let rt = self.rt_handle.clone();
        let vid_clone = video_id.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::get_description(&vid_clone, &ytapi, &innertube).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if !entry.desc_open || entry.desc_req != req || entry.state.video_id != video_id
                    {
                        return;
                    }
                    entry.desc_loading = false;
                    match res {
                        Ok(Ok(text)) => entry.desc_text = Some(text),
                        Ok(Err(e)) => entry.desc_error = Some(e.to_string()),
                        Err(e) => entry.desc_error = Some(e.to_string()),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    // =========================================================================
    // Phase 4-3b キュー・ループ・A-B・ブックマーク・ライブ待機・deep link
    // =========================================================================

    /// 起動時の一時キュー＋プレイリストキュー復元（`initQueue` 相当）。
    /// 完了後に保留していた `queue` / `playlist_add` deep link を順次処理する。
    fn init_queue(&mut self, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let temp = workflow::queue::queue_load(&db).await;
                    let pl_states = workflow::queue::queue_playlist_load(&db).await;
                    let mut restored_pls = Vec::new();
                    let pl_err = match pl_states {
                        Ok(states) => {
                            for state in states {
                                if let Ok(entries) =
                                    workflow::playlist::playlist_items(state.playlist_id, &db).await
                                {
                                    restored_pls.push((state, entries));
                                }
                            }
                            None
                        }
                        Err(e) => Some(e.to_string()),
                    };
                    (temp, restored_pls, pl_err)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                let mut fallback_ids = Vec::new();
                match res {
                    Ok((temp_res, restored_pls, pl_err)) => {
                        match temp_res {
                            Ok(snap) => {
                                fallback_ids = view.queue_store.apply_restored_temp_queue(snap);
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                view.push_toast(
                                    t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                                    ToastKind::Danger,
                                    cx,
                                );
                            }
                        }
                        if let Some(msg) = pl_err {
                            view.push_toast(
                                t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        for (state, entries) in restored_pls {
                            let fx = view
                                .queue_store
                                .apply_restored_playlist_queue(&state, &entries);
                            view.apply_queue_effects(fx, cx);
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }

                view.queue_init_done = true;
                let pending = std::mem::take(&mut view.pending_queue_deeplinks);
                for target in pending {
                    view.dispatch_queue_or_playlist_add(target, cx);
                }

                // フォールバック表示で保存されていた一時キュー項目を台帳・履歴から再補完
                if !fallback_ids.is_empty() {
                    let db_lookup = view.db.clone();
                    let rt_lookup = view.rt_handle.clone();
                    cx.spawn(async move |this, cx| {
                        let resolved = rt_lookup
                            .spawn(async move {
                                let mut out = Vec::new();
                                for id in fallback_ids {
                                    if let Ok(Some(v)) =
                                        workflow::queue::video_meta_lookup(&id, &db_lookup).await
                                    {
                                        if !v.title.is_empty() {
                                            out.push(v);
                                        }
                                    }
                                }
                                out
                            })
                            .await;
                        if let Ok(list) = resolved {
                            if !list.is_empty() {
                                let _ = this.update(cx, |view, cx| {
                                    for v in list {
                                        let fx = view.queue_store.remember_meta_if_present(&v);
                                        view.apply_queue_effects(fx, cx);
                                    }
                                    cx.notify();
                                });
                            }
                        }
                    })
                    .detach();
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn selected_queue_has_items(&self) -> bool {
        self.queue_store
            .queue_at(self.queue_store.selected_queue_key())
            .is_some_and(|q| !q.items.is_empty())
    }

    fn apply_queue_effects(&mut self, fx: QueueEffects, cx: &mut Context<Self>) {
        if self.save_playlist_open && !self.selected_queue_has_items() {
            self.save_playlist_open = false;
            self.save_playlist_input
                .update(cx, |i, cx| i.set_text("", cx));
        }
        for job in fx.persist_jobs {
            self.enqueue_persist(job, cx);
        }
        for target in fx.arm_targets {
            self.enqueue_arm(target, cx);
        }
    }

    /// インスタンス別 `player_set_queue` 直列化チェーンへ武装要求を投入する。
    fn enqueue_arm(&mut self, target: ArmTarget, cx: &mut Context<Self>) {
        let instance_id = match target {
            ArmTarget::Latest { instance_id, .. } | ArmTarget::Detached { instance_id } => {
                instance_id
            }
        };
        self.arm_pending
            .entry(instance_id)
            .or_default()
            .push_back(target);
        if !self.arm_in_flight.contains(&instance_id) {
            self.pump_arm_queue(instance_id, cx);
        }
    }

    fn pump_arm_queue(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        if self.arm_in_flight.contains(&instance_id) {
            return;
        }
        let next = self
            .arm_pending
            .get_mut(&instance_id)
            .and_then(VecDeque::pop_front);
        let Some(target) = next else {
            self.arm_pending.remove(&instance_id);
            return;
        };

        self.arm_in_flight.insert(instance_id);
        let playing_vid = self
            .cards
            .get(&instance_id)
            .map(|c| c.state.video_id.clone());
        let (is_cycle_loop, is_detached, override_vid) = match target {
            ArmTarget::Latest {
                is_cycle_loop,
                override_video_id,
                ..
            } => (is_cycle_loop, false, override_video_id),
            ArmTarget::Detached { .. } => (false, true, None),
        };
        let effective_vid = override_vid.as_deref().or(playing_vid.as_deref());
        let plan = self.queue_store.latest_plan(instance_id, effective_vid);
        let sent_seq = self.queue_store.armed_seq(instance_id);
        let arm_items = plan.to_arm_items();
        let loop_all = plan.loop_all;

        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::player_set_queue(
                        instance_id,
                        arm_items,
                        loop_all,
                        Some(sent_seq),
                        &players,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.arm_in_flight.remove(&instance_id);
                match res {
                    Ok(Ok(applied)) => {
                        if view
                            .queue_store
                            .on_arm_applied(instance_id, sent_seq, applied)
                        {
                            view.arm_pending.entry(instance_id).or_default().push_back(
                                ArmTarget::Latest {
                                    instance_id,
                                    is_cycle_loop: false,
                                    override_video_id: None,
                                },
                            );
                        }
                    }
                    Ok(Err(_)) | Err(_) => {
                        if !is_detached {
                            let fx = view.queue_store.on_arm_error(instance_id, is_cycle_loop);
                            view.apply_queue_effects(fx, cx);
                        }
                    }
                }
                view.pump_arm_queue(instance_id, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 一時キュー・プレイリストキューの write-through 永続化を直列実行する。
    fn enqueue_persist(&mut self, job: PersistJob, cx: &mut Context<Self>) {
        self.persist_queue.push_back(job);
        if !self.persist_in_flight {
            self.pump_persist_queue(cx);
        }
    }

    fn pump_persist_queue(&mut self, cx: &mut Context<Self>) {
        loop {
            let Some(job) = self.persist_queue.pop_front() else {
                for tx in self.persist_drain_waiters.drain(..) {
                    let _ = tx.send(());
                }
                return;
            };
            if let PersistJob::Playlist { gen, .. } = &job {
                if !self.queue_store.should_persist_playlist(*gen) {
                    continue;
                }
            }

            self.persist_in_flight = true;
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move {
                        match job {
                            PersistJob::SaveTemp {
                                items,
                                current_index,
                            } => workflow::queue::queue_save(items, current_index, &db).await,
                            PersistJob::Playlist {
                                playlist_id,
                                op: PlaylistPersistOp::Save { current_index },
                                ..
                            } => {
                                workflow::queue::queue_playlist_save(
                                    playlist_id,
                                    current_index,
                                    &db,
                                )
                                .await
                            }
                            PersistJob::Playlist {
                                playlist_id,
                                op: PlaylistPersistOp::Clear,
                                ..
                            } => workflow::queue::queue_playlist_clear(playlist_id, &db).await,
                        }
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.persist_in_flight = false;
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "queue.persistFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "queue.persistFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    view.pump_persist_queue(cx);
                });
            })
            .detach();
            return;
        }
    }

    /// 将来の `data_import` 連携用: 進行中永続化を出し切り、旧プレイリストキュー保存を抑止する。
    #[allow(dead_code)]
    fn begin_import_queue_guard(&mut self) -> oneshot::Receiver<()> {
        self.queue_store.begin_import_queue_guard();
        let (tx, rx) = oneshot::channel();
        if !self.persist_in_flight && self.persist_queue.is_empty() {
            let _ = tx.send(());
        } else {
            self.persist_drain_waiters.push(tx);
        }
        rx
    }

    /// 将来の `data_import` 連携用: インポートガード解除（未コミット時は保留操作を再送出）。
    #[allow(dead_code)]
    fn end_import_queue_guard(&mut self, committed: bool, cx: &mut Context<Self>) {
        let fx = self.queue_store.end_import_queue_guard(committed);
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    /// 将来の `data_import` 連携用: プレイリストキューを破棄して DB から再復元する（一時キューは保持）。
    #[allow(dead_code)]
    fn refresh_queues(&mut self, cx: &mut Context<Self>) {
        let fx = self.queue_store.prepare_refresh_queues();
        self.apply_queue_effects(fx, cx);
        let drain_rx = if !self.persist_in_flight && self.persist_queue.is_empty() {
            None
        } else {
            let (tx, rx) = oneshot::channel();
            self.persist_drain_waiters.push(tx);
            Some(rx)
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = drain_rx {
                let _ = rx.await;
            }
            let res = rt
                .spawn(async move {
                    let states = workflow::queue::queue_playlist_load(&db).await?;
                    let mut restored = Vec::new();
                    for s in states {
                        if let Ok(entries) =
                            workflow::playlist::playlist_items(s.playlist_id, &db).await
                        {
                            restored.push((s, entries));
                        }
                    }
                    Ok::<_, workflow::WorkflowError>(restored)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(restored)) => {
                        for (state, entries) in restored {
                            let fx = view
                                .queue_store
                                .apply_restored_playlist_queue(&state, &entries);
                            view.apply_queue_effects(fx, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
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

    /// deep link `queue` / `playlist_add` を実行する（`init_queue` 完了後に呼ばれる）。
    fn dispatch_queue_or_playlist_add(&mut self, target: OpenTarget, cx: &mut Context<Self>) {
        match target {
            OpenTarget::Queue { video_id } => {
                self.dispatch_queue_add(video_id, cx);
            }
            OpenTarget::PlaylistAdd {
                video_id,
                playlist_id,
            } => {
                let db = self.db.clone();
                let meta_resolver = Arc::clone(&self.meta_resolver);
                let ytapi = Arc::clone(&self.ytapi);
                let innertube = Arc::clone(&self.innertube);
                let rt = self.rt_handle.clone();
                let vid_add = video_id.clone();
                let db_add = db.clone();
                let mr_add = Arc::clone(&meta_resolver);
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            let meta = workflow::queue::video_meta_lookup(&vid_add, &db_add)
                                .await
                                .ok()
                                .flatten();
                            let needs_resolve =
                                meta.as_ref().map(|m| m.title.is_empty()).unwrap_or(true);
                            let video = VideoRef {
                                video_id: vid_add.clone(),
                                title: meta
                                    .as_ref()
                                    .filter(|m| !m.title.is_empty())
                                    .map(|m| m.title.clone())
                                    .unwrap_or_else(|| vid_add.clone()),
                                channel_id: meta.as_ref().and_then(|m| m.channel_id.clone()),
                                channel_title: meta.as_ref().and_then(|m| m.channel_title.clone()),
                                thumbnail_url: meta.as_ref().and_then(|m| m.thumbnail_url.clone()),
                            };
                            workflow::playlist::playlist_add(playlist_id, video, &db_add, &mr_add)
                                .await?;
                            let name = workflow::playlist::playlist_list(&db_add)
                                .await
                                .ok()
                                .and_then(|list| {
                                    list.into_iter()
                                        .find(|p| p.id == playlist_id)
                                        .map(|p| p.name)
                                })
                                .unwrap_or_else(|| format!("#{playlist_id}"));
                            Ok::<_, workflow::WorkflowError>((name, needs_resolve))
                        })
                        .await;
                    let mut should_resolve = false;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok((name, needs_resolve))) => {
                            should_resolve = needs_resolve;
                            view.refresh_all_open_related_video_actions(cx);
                            view.push_toast(
                                t_fmt(view.lang, "library.playlist.added", &[("name", &name)]),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "library.playlist.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "library.playlist.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                    // 遅延メタ解決は playlist_items へ再挿入せず、文字列主キー video_id の
                    // 既存 videos 行のみを補完する（import_epoch 越え誤挿入・削除済み復活を防止）。
                    if should_resolve {
                        let resolved = rt
                            .spawn(async move {
                                let v = workflow::queue::video_meta_resolve(
                                    &video_id, &ytapi, &innertube,
                                )
                                .await
                                .ok()
                                .flatten()?;
                                if v.title.is_empty() {
                                    return None;
                                }
                                let _ = workflow::queue::video_enrich_existing(
                                    v.clone(),
                                    &db,
                                    &meta_resolver,
                                )
                                .await;
                                Some(v)
                            })
                            .await
                            .ok()
                            .flatten();
                        if let Some(v) = resolved {
                            let _ = this.update(cx, |view, cx| {
                                let fx = view.queue_store.remember_meta_if_present(&v);
                                view.apply_queue_effects(fx, cx);
                                cx.notify();
                            });
                        }
                    }
                })
                .detach();
            }
            _ => {}
        }
    }

    /// 動画 ID をキュー追加 FIFO キューへ積み、到着順を保って
    /// `video_meta_lookup` → `queue_add` → 未解決時 `video_meta_resolve` でメタ補完する。
    fn dispatch_queue_add(&mut self, video_id: String, cx: &mut Context<Self>) {
        self.queue_add_pending
            .push_back((video_id, self.queue_clear_gen));
        if !self.queue_add_in_flight {
            self.pump_queue_add(cx);
        }
    }

    fn pump_queue_add(&mut self, cx: &mut Context<Self>) {
        if self.queue_add_in_flight {
            return;
        }
        let next = loop {
            let Some((vid, gen)) = self.queue_add_pending.pop_front() else {
                return;
            };
            if gen == self.queue_clear_gen {
                break (vid, gen);
            }
        };
        let (video_id, captured_clear_gen) = next;
        self.queue_add_in_flight = true;

        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let rt = self.rt_handle.clone();
        let vid_lookup = video_id.clone();
        cx.spawn(async move |this, cx| {
            let meta = rt
                .spawn(async move {
                    workflow::queue::video_meta_lookup(&vid_lookup, &db)
                        .await
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();

            let needs_resolve = meta.as_ref().map(|m| m.title.is_empty()).unwrap_or(true);
            let video_ref = meta.unwrap_or_else(|| VideoRef {
                video_id: video_id.clone(),
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            });

            let mut added = false;
            let _ = this.update(cx, |view, cx| {
                view.queue_add_in_flight = false;
                if view.queue_clear_gen == captured_clear_gen {
                    match view.queue_store.queue_add(&video_ref) {
                        Ok(fx) => {
                            added = true;
                            view.apply_queue_effects(fx, cx);
                            view.push_toast(
                                t(view.lang, "queue.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Err(_) => {
                            let max_s = MAX_QUEUE_ITEMS.to_string();
                            let limit_msg =
                                t_fmt(view.lang, "queue.limitExceeded", &[("max", &max_s)]);
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "deeplink.queueFailed",
                                    &[("message", &limit_msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                view.pump_queue_add(cx);
                cx.notify();
            });

            // 低速な外部メタ解決は FIFO キュー解放後に非同期継続し、
            // 完了時点でいずれかのキューに現存する動画のみへ反映する。
            if added && needs_resolve {
                let resolved = rt
                    .spawn(async move {
                        workflow::queue::video_meta_resolve(&video_id, &ytapi, &innertube)
                            .await
                            .ok()
                            .flatten()
                    })
                    .await
                    .ok()
                    .flatten();
                if let Some(v) = resolved {
                    let _ = this.update(cx, |view, cx| {
                        let fx = view.queue_store.remember_meta_if_present(&v);
                        view.apply_queue_effects(fx, cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn trigger_queue_add_from_input(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        if query.is_empty() {
            return;
        }
        let Some(video_id) = normalize_video_id(&query) else {
            self.push_toast(
                t(self.lang, "deeplink.unsupported").to_string(),
                ToastKind::Warn,
                cx,
            );
            return;
        };
        let target = OpenTarget::Queue { video_id };
        if self.queue_init_done {
            self.dispatch_queue_or_playlist_add(target, cx);
        } else {
            self.pending_queue_deeplinks.push(target);
        }
    }

    fn cycle_player_loop(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let fx = self.queue_store.cycle_loop(instance_id);
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    fn cycle_player_ab(&mut self, instance_id: u32, video_id: String, cx: &mut Context<Self>) {
        if self.ab_in_flight.contains(&instance_id) {
            return;
        }
        let cur = self.ab_store.state_for(instance_id, &video_id);
        let expected_gen = self.ab_store.generation(instance_id);
        let step = ab_advance(cur);
        self.ab_in_flight.insert(instance_id);

        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        let next_state = step.next;
        let action = step.action;
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { players.control(instance_id, &action).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ab_in_flight.remove(&instance_id);
                match res {
                    Ok(Ok(())) => {
                        // 実行中に動画切替・再起動・ループ解除が起きていない場合のみ更新する
                        if view
                            .cards
                            .get(&instance_id)
                            .is_some_and(|c| c.state.video_id == video_id)
                        {
                            view.ab_store.apply_success_if_gen(
                                instance_id,
                                &video_id,
                                expected_gen,
                                next_state,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn queue_play_start(&mut self, key: QueueKey, cx: &mut Context<Self>) {
        if self.queue_starting.contains(&key) {
            return;
        }
        let Some(q) = self.queue_store.queue_at(key) else {
            return;
        };
        if q.instance_id.is_some() {
            return;
        }
        let Some((launched_uid, vid)) = q.items.get(q.index).map(|e| (e.uid, e.video_id.clone()))
        else {
            return;
        };
        self.queue_starting.insert(key);
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&vid, true, None, None, None, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.queue_starting.remove(&key);
                match res {
                    Ok(Ok(instance_id)) => {
                        let fx = view.queue_store.start_queue_from_launched(
                            key,
                            launched_uid,
                            instance_id,
                        );
                        view.apply_queue_effects(fx, cx);
                        view.switch_tab(NavTab::Play, cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.startFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.startFailed", &[("message", &msg)]),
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

    fn submit_save_queue_as_playlist(&mut self, cx: &mut Context<Self>) {
        if self.save_playlist_busy {
            return;
        }
        let name = self.save_playlist_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        let sel_key = self.queue_store.selected_queue_key();
        let Some(items) = self.queue_store.save_items_for(sel_key) else {
            return;
        };
        self.save_playlist_busy = true;
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::queue::queue_save_as_playlist(
                        &name,
                        items,
                        &db,
                        &meta_resolver,
                        event_sink.as_ref(),
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.save_playlist_busy = false;
                match res {
                    Ok(Ok(pl)) => {
                        view.save_playlist_open = false;
                        view.save_playlist_input.update(cx, |inp, cx| {
                            inp.set_text("", cx);
                        });
                        view.push_toast(
                            t_fmt(view.lang, "queue.savedAsPlaylist", &[("name", &pl.name)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "queue.saveAsPlaylistFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "queue.saveAsPlaylistFailed",
                                &[("message", &msg)],
                            ),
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

    fn refresh_bookmarks(&mut self, cx: &mut Context<Self>) {
        self.bookmarks_req = self.bookmarks_req.wrapping_add(1);
        let req = self.bookmarks_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.bookmarks_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(bookmark_compare);
                        if let Some(editing_id) = view.bookmark_editing_id {
                            if !list.iter().any(|b| b.id == editing_id) {
                                view.bookmark_editing_id = None;
                                view.bookmark_label_input
                                    .update(cx, |i, cx| i.set_text("", cx));
                            }
                        }
                        view.bookmarks = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_bookmark(&mut self, video_id: String, position_sec: f64, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::bookmark::bookmark_add(&video_id, position_sec, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(Some(saved))) => {
                    let pos = fmt_bookmark_sec_i64(saved.position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.saved", &[("position", &pos)]),
                        ToastKind::Success,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Ok(None)) => {
                    let pos = fmt_bookmark_sec(position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.duplicate", &[("position", &pos)]),
                        ToastKind::Info,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn remove_bookmark(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.bookmark_editing_id == Some(id) {
            self.bookmark_editing_id = None;
            self.bookmark_edit_gen = self.bookmark_edit_gen.wrapping_add(1);
            self.bookmark_label_input
                .update(cx, |i, cx| i.set_text("", cx));
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_remove(id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    view.push_toast(
                        t(view.lang, "bookmark.removed").to_string(),
                        ToastKind::Info,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn commit_bookmark_label_edit(&mut self, cx: &mut Context<Self>) {
        if self.bookmark_label_saving {
            return;
        }
        let Some(id) = self.bookmark_editing_id else {
            return;
        };
        let pos_sec = self
            .bookmarks
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.position_sec)
            .unwrap_or(0);
        let raw = self.bookmark_label_input.read(cx).text().to_string();
        let label = normalize_bookmark_label(&raw, pos_sec);
        let edit_gen = self.bookmark_edit_gen;
        self.bookmark_label_saving = true;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_set_label(id, &label, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.bookmark_label_saving = false;
                match res {
                    Ok(Ok(_)) => {
                        if view.bookmark_editing_id == Some(id)
                            && view.bookmark_edit_gen == edit_gen
                        {
                            view.bookmark_editing_id = None;
                        }
                        view.push_toast(
                            t(view.lang, "bookmark.labelSaved").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_bookmarks(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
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

    fn play_bookmark(&mut self, video_id: String, position_sec: i64, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(
                        &video_id,
                        false,
                        None,
                        None,
                        Some(position_sec.max(0) as f64),
                        &players,
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    view.switch_tab(NavTab::Play, cx);
                    cx.notify();
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.playFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.playFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn refresh_live_waits(&mut self, cx: &mut Context<Self>) {
        self.live_waits_req = self.live_waits_req.wrapping_add(1);
        let req = self.live_waits_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::livewait::live_wait_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.live_waits_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(live_wait_compare);
                        view.live_waits = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_live_wait(&mut self, video_id: String, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::livewait::live_wait_remove(&video_id, &db, event_sink.as_ref()).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    view.push_toast(
                        t(view.lang, "livewait.removed").to_string(),
                        ToastKind::Info,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    // =========================================================================
    // Phase 4-3c 共通動画行・関連動画パネル・コンテキストメニュー・一覧ショートカット
    // =========================================================================

    fn switch_tab(&mut self, tab: NavTab, cx: &mut Context<Self>) {
        let changed = self.active_tab != tab;
        self.active_tab = tab;
        if changed {
            self.close_video_context_menu(cx);
            self.close_feed_dropdown(cx);
            self.shortcut_selected = None;
            if tab == NavTab::Play {
                // `/` 復帰時は開いている関連動画パネルの行アクション状態と未取得サムネイルを同期する
                self.refresh_all_open_related_video_actions(cx);
                self.ensure_visible_related_thumbnails(cx);
            } else if tab == NavTab::Feed {
                self.feed.initialized = true;
                self.feed_refresh_all(cx);
                self.refresh_feed_video_actions(cx);
            } else if tab == NavTab::Search {
                self.search.session.initialized = true;
                self.search.session.last_prefetched_bucket = None;
                self.refresh_search_video_actions(cx);
            }
        }
    }

    /// 起動時に `player.navigate_on_play` を非同期読込する（既定 `true`、イベント上書き防止付き）。
    fn init_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || {
                    db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY)
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, _| {
                if !view.navigate_on_play_event_seen && view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(raw.as_deref());
                }
            });
        })
        .detach();
    }

    /// DB から `player.navigate_on_play` を再読込して反映する（Lagged 再同期用）。
    fn refresh_navigate_on_play(&mut self, cx: &mut Context<Self>) {
        self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
        let req = self.navigate_on_play_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_PLAYER_NAVIGATE_ON_PLAY))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, _| {
                if view.navigate_on_play_req == req {
                    view.navigate_on_play = player_navigate_on_play(val.as_deref());
                }
            });
        })
        .detach();
    }

    /// 起動時に `ui.shortcuts` を非同期読込する。
    /// 読込完了前に `settings://changed` または後続の `refresh_shortcuts` が走った場合は上書きしない。
    fn init_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS).ok().flatten())
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, cx| {
                if !view.shortcuts_event_seen && view.shortcuts_req == req {
                    view.shortcuts_enabled = shortcuts_enabled(raw.as_deref());
                    if !view.shortcuts_enabled {
                        view.shortcut_selected = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// DB から `ui.shortcuts` を再読込して反映する（データインポート後・Lagged 再同期用）。
    pub fn refresh_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
        let req = self.shortcuts_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let raw = rt
                .spawn_blocking(move || db.setting_get(SETTING_UI_SHORTCUTS))
                .await
                .ok()
                .and_then(|r| r.ok());
            let Some(val) = raw else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                if view.shortcuts_req != req {
                    return;
                }
                view.shortcuts_enabled = shortcuts_enabled(val.as_deref());
                if !view.shortcuts_enabled {
                    view.shortcut_selected = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 全 7 `TextInput`（`feed` の 2 入力は 1 スロットへ集約）の可視状態と `FocusHandle` 状態を一元収集する。
    fn text_input_focus_states(&self, window: &Window, cx: &App) -> [TextInputFocusState; 6] {
        [
            TextInputFocusState {
                visible: self.active_tab == NavTab::Play,
                handle_focused: self.play_input.read(cx).focus_handle(cx).is_focused(window),
            },
            TextInputFocusState {
                visible: is_save_playlist_input_visible(
                    self.queue_store.panel_open,
                    self.queue_store.panel_side_tab.is_none(),
                    self.save_playlist_open,
                    self.selected_queue_has_items(),
                ),
                handle_focused: self
                    .save_playlist_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
            },
            TextInputFocusState {
                visible: is_bookmark_label_input_visible(
                    self.queue_store.panel_open,
                    self.queue_store.panel_side_tab == Some(QueuePanelSideTab::Bookmarks),
                    self.bookmark_editing_id
                        .is_some_and(|id| self.bookmarks.iter().any(|b| b.id == id)),
                ),
                handle_focused: self
                    .bookmark_label_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
            },
            TextInputFocusState {
                visible: self.context_menu.is_open(),
                handle_focused: self
                    .context_menu
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
            },
            TextInputFocusState {
                visible: self.active_tab == NavTab::Feed,
                handle_focused: self.feed.is_any_text_input_focused(window, cx),
            },
            TextInputFocusState {
                visible: self.active_tab == NavTab::Search,
                handle_focused: self.search.is_any_text_input_focused(window, cx),
            },
        ]
    }

    /// 現在可視状態の `TextInput` がフォーカス中か（ショートカット抑止専用）。
    fn is_any_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        has_visible_focused_text_input(&self.text_input_focus_states(window, cx))
    }

    /// 全 `TextInput` の孤立し得る MS-IME 未確定変換範囲のみを解除する（入力文字列は保持）。
    fn clear_all_text_input_marked_text(&self, cx: &mut Context<Self>) {
        for input in [
            &self.play_input,
            &self.save_playlist_input,
            &self.bookmark_label_input,
            &self.context_menu.input,
        ] {
            if input.read(cx).has_marked_text() {
                input.update(cx, |i, cx| i.clear_marked_text(cx));
            }
        }
        self.feed.clear_marked_text(cx);
        self.search.clear_marked_text(cx);
    }

    /// 可視・非表示を問わずいずれかの `TextInput` の `FocusHandle` がフォーカス中なら `window.blur()` し、
    /// 孤立した MS-IME 未確定変換範囲も併せて解除する
    /// （共有オーバーレイ開始・トグル前の残存フォーカス掃除用。`SeekBar` 等の非入力フォーカスには触れない）。
    fn blur_any_focused_text_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        if has_any_focused_text_input_handle(&self.text_input_focus_states(window, cx)) {
            window.blur();
        }
        self.clear_all_text_input_marked_text(cx);
    }

    fn is_activate_target_focused(&self, _window: &Window, _cx: &App) -> bool {
        // 現行 GPUI のボタン類は FocusHandle を持たず、SeekBar・SetupWizard へ残る
        // フォーカスで Enter（選択行再生）を恒久抑止しないよう false とする。
        // 将来フォーカス可能なボタン／リンクを導入した際はここへ判定を追加する。
        false
    }

    fn visible_video_rows(&self) -> Vec<VisibleVideoRow> {
        let mut out = Vec::new();
        match self.active_tab {
            NavTab::Play => {
                for (&instance_id, entry) in &self.cards {
                    if entry.related.open && !entry.related.loading {
                        for (row_idx, item) in entry.related.items.iter().enumerate() {
                            out.push(VisibleVideoRow {
                                key: ShortcutRowKey::Related(instance_id, item.video_id.clone()),
                                scroll_target: ShortcutScrollTarget::Related {
                                    instance_id,
                                    row_idx,
                                },
                                video: video_ref_from_search(item),
                                play_target: ShortcutPlayTarget::Related(item.video_id.clone()),
                            });
                        }
                    }
                }
            }
            NavTab::Feed => {
                for (display_idx, item) in self.feed.display_order_items() {
                    let vref = video_ref_from_feed(&item);
                    out.push(VisibleVideoRow {
                        key: ShortcutRowKey::Feed(item.video_id.clone()),
                        scroll_target: ShortcutScrollTarget::Feed { display_idx },
                        video: vref,
                        play_target: ShortcutPlayTarget::Feed(Box::new(item)),
                    });
                }
            }
            NavTab::Search => {
                for (row_idx, item) in self.search.session.pagination.results.iter().enumerate() {
                    out.push(VisibleVideoRow {
                        key: ShortcutRowKey::Search(item.video_id.clone()),
                        scroll_target: ShortcutScrollTarget::Search { row_idx },
                        video: video_ref_from_search(item),
                        play_target: ShortcutPlayTarget::Search(item.video_id.clone()),
                    });
                }
            }
            _ => {}
        }
        out
    }

    fn selected_related_row_for_instance(&self, instance_id: u32) -> Option<usize> {
        if !self.shortcuts_enabled {
            return None;
        }
        let Some(ShortcutRowKey::Related(sel_inst, sel_vid)) = self.shortcut_selected.as_ref()
        else {
            return None;
        };
        if *sel_inst != instance_id {
            return None;
        }
        let entry = self.cards.get(&instance_id)?;
        if !entry.related.open || entry.related.loading {
            return None;
        }
        entry
            .related
            .items
            .iter()
            .position(|item| item.video_id == *sel_vid)
    }

    fn selected_feed_video_id(&self) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Feed {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Feed(vid) => Some(vid.as_str()),
            ShortcutRowKey::Related(_, _) | ShortcutRowKey::Search(_) => None,
        }
    }

    fn selected_search_video_id(&self) -> Option<&str> {
        if !self.shortcuts_enabled || self.active_tab != NavTab::Search {
            return None;
        }
        match self.shortcut_selected.as_ref()? {
            ShortcutRowKey::Search(vid) => Some(vid.as_str()),
            ShortcutRowKey::Related(_, _) | ShortcutRowKey::Feed(_) => None,
        }
    }

    fn prune_shortcut_selection(&mut self) {
        let Some(selected) = self.shortcut_selected.as_ref() else {
            return;
        };
        let still_visible = match selected {
            ShortcutRowKey::Related(sel_inst, sel_vid) => {
                self.active_tab == NavTab::Play
                    && self.cards.get(sel_inst).is_some_and(|e| {
                        e.related.open
                            && !e.related.loading
                            && e.related.items.iter().any(|it| it.video_id == *sel_vid)
                    })
            }
            ShortcutRowKey::Feed(sel_vid) => {
                self.active_tab == NavTab::Feed
                    && self.feed.items.iter().any(|it| it.video_id == *sel_vid)
            }
            ShortcutRowKey::Search(sel_vid) => {
                self.active_tab == NavTab::Search
                    && self
                        .search
                        .session
                        .pagination
                        .results
                        .iter()
                        .any(|it| it.video_id == *sel_vid)
            }
        };
        if !still_visible {
            self.shortcut_selected = None;
        }
    }

    fn on_global_keystroke(
        &mut self,
        ev: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(ev.keystroke.key.as_str(), "escape" | "Escape")
            && !self.setup_open
            && !self.context_menu.input.read(cx).has_marked_text()
            && !self.feed.has_marked_text(cx)
            && !self.search.has_marked_text(cx)
        {
            if self.context_menu.is_open() {
                if self
                    .context_menu
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                {
                    window.blur();
                }
                self.close_video_context_menu(cx);
                return;
            }
            if self.feed.dropdown.is_some() {
                self.close_feed_dropdown(cx);
                return;
            }
        }

        let mods = &ev.keystroke.modifiers;
        let Some(action) = resolve_shortcut(
            &ev.keystroke.key,
            mods.control,
            mods.alt,
            mods.platform,
            mods.shift,
        ) else {
            return;
        };

        let guard = ShortcutGuard {
            modal_open: false,
            setup_open: self.setup_open,
            context_menu_open: self.context_menu.is_open() || self.feed.dropdown.is_some(),
            text_input_focused: self.is_any_text_input_focused(window, cx),
            activate_target_focused: self.is_activate_target_focused(window, cx),
        };
        if !can_dispatch_shortcut(self.shortcuts_enabled, action, guard) {
            return;
        }

        match action {
            ShortcutAction::ListNext | ShortcutAction::ListPrev => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                let delta = if action == ShortcutAction::ListNext {
                    1
                } else {
                    -1
                };
                let next = move_index(cur, delta, rows.len());
                self.shortcut_selected = (next >= 0)
                    .then(|| rows.get(next as usize).map(|r| r.key.clone()))
                    .flatten();
                if let Some(sel) = (next >= 0).then(|| rows.get(next as usize)).flatten() {
                    match sel.scroll_target {
                        ShortcutScrollTarget::Related {
                            instance_id,
                            row_idx,
                        } => {
                            if let Some(entry) = self.cards.get(&instance_id) {
                                entry.related.scroll_handle.scroll_to_item(row_idx);
                            }
                        }
                        ShortcutScrollTarget::Feed { display_idx } => {
                            self.feed
                                .list_scroll_handle
                                .scroll_to_item(display_idx, ScrollStrategy::Center);
                            self.ensure_feed_thumbnails_around(display_idx, cx);
                        }
                        ShortcutScrollTarget::Search { row_idx } => {
                            self.search
                                .list_scroll_handle
                                .scroll_to_item(row_idx, ScrollStrategy::Center);
                            self.ensure_search_thumbnails_around(row_idx, cx);
                        }
                    }
                }
                cx.notify();
            }
            ShortcutAction::ListPlay => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                if cur < 0 {
                    self.shortcut_selected = None;
                    return;
                }
                if let Some(sel) = rows.get(cur as usize) {
                    match sel.play_target.clone() {
                        ShortcutPlayTarget::Feed(feed_item) => {
                            self.feed_play_item(*feed_item, cx);
                        }
                        ShortcutPlayTarget::Related(video_id) => {
                            self.play_related_video(video_id, cx);
                        }
                        ShortcutPlayTarget::Search(video_id) => {
                            self.search_play_item(video_id, cx);
                        }
                    }
                }
            }
            ShortcutAction::ListQueueAdd => {
                let rows = self.visible_video_rows();
                let keys: Vec<ShortcutRowKey> = rows.iter().map(|r| r.key.clone()).collect();
                let cur = resolve_selected_index(self.shortcut_selected.as_ref(), &keys);
                if cur < 0 {
                    self.shortcut_selected = None;
                    return;
                }
                if let Some(sel) = rows.get(cur as usize) {
                    self.queue_add_video_ref(sel.video.clone(), cx);
                }
            }
            ShortcutAction::QueueToggle => {
                self.queue_store.panel_open = !self.queue_store.panel_open;
                if !self.queue_store.panel_open {
                    self.save_playlist_open = false;
                    self.bookmark_editing_id = None;
                }
                cx.notify();
            }
        }
    }

    // ---- サムネイル非同期取得（ImageCache + mqdefault.jpg フォールバック） ----

    fn ensure_visible_related_thumbnails(&mut self, cx: &mut Context<Self>) {
        if self.active_tab != NavTab::Play {
            return;
        }
        let mut pending: Vec<(String, Option<String>)> = Vec::new();
        for entry in self.cards.values() {
            if entry.related.open && !entry.related.loading {
                for item in &entry.related.items {
                    pending.push((item.video_id.clone(), item.thumbnail_url.clone()));
                }
            }
        }
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    fn ensure_thumbnail_fetch(
        &mut self,
        video_id: &str,
        thumbnail_url: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let ThumbResolve::NeedsFetch {
            video_id,
            url,
            is_fallback,
        } = self
            .thumbs
            .resolve(&self.image_cache, video_id, thumbnail_url)
        else {
            return;
        };
        if !self.thumbs.mark_in_flight(&url) {
            return;
        }
        let cache = self.image_cache.clone();
        let decoder = make_decoder(cx);
        let rt = self.rt_handle.clone();
        let url_req = url.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    cache
                        .fetch_or_get_validated(url_req, decoder, is_allowed_thumbnail_url)
                        .await
                })
                .await;
            let ok = matches!(res, Ok(Ok(_)));
            let _ = this.update(cx, |view, cx| {
                if ok {
                    view.thumbs.finish_ok(&url);
                } else {
                    view.thumbs.finish_err(&url);
                    if !is_fallback {
                        let fb = fallback_thumbnail_url(&video_id);
                        view.ensure_thumbnail_fetch(&video_id, Some(&fb), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- 関連動画パネル操作 ----

    fn toggle_related_panel(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let (opened_gen, video_id) = {
            let Some(entry) = self.cards.get_mut(&instance_id) else {
                return;
            };
            (entry.related.toggle_open(), entry.state.video_id.clone())
        };

        let Some(gen) = opened_gen else {
            self.close_context_menu_if_source_card(instance_id, cx);
            self.prune_shortcut_selection();
            cx.notify();
            return;
        };

        // パネル再展開時は該当カードに残っていた旧選択をリセットする
        if matches!(
            self.shortcut_selected.as_ref(),
            Some(ShortcutRowKey::Related(inst, _)) if *inst == instance_id
        ) {
            self.shortcut_selected = None;
        }

        // パネル開時に行アクション状態（お気に入り・プレイリスト・あとで見る）を同期する
        self.refresh_related_video_actions(instance_id, cx);

        let db = self.db.clone();
        let innertube = Arc::clone(&self.innertube);
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::get_related(&video_id, &db, &innertube, &ng).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        let applied = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_ok(gen, items))
                            .unwrap_or(false);
                        if applied {
                            view.ensure_visible_related_thumbnails(cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_all_open_related_video_actions(&mut self, cx: &mut Context<Self>) {
        let open_ids: Vec<u32> = self
            .cards
            .iter()
            .filter(|(_, e)| e.related.open)
            .map(|(&id, _)| id)
            .collect();
        for id in open_ids {
            self.refresh_related_video_actions(id, cx);
        }
        if self.feed.initialized || self.active_tab == NavTab::Feed {
            self.refresh_feed_video_actions(cx);
        }
        if self.search.session.initialized || self.active_tab == NavTab::Search {
            self.refresh_search_video_actions(cx);
        }
    }

    fn refresh_related_video_actions(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        let seq = entry.related.video_actions.begin_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    if let Some(entry) = view.cards.get_mut(&instance_id) {
                        if entry
                            .related
                            .video_actions
                            .apply_load(seq, fav_ids, playlists, wl_ids)
                        {
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();
    }

    fn play_related_video(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, true, None, None, None, &players, &db)
                        .await
                })
                .await;
            if let Ok(Err(e)) = res {
                let msg = e.to_string();
                let _ = this.update(cx, |view, cx| {
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                });
            } else if let Err(e) = res {
                let msg = e.to_string();
                let _ = this.update(cx, |view, cx| {
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn block_related_channel(
        &mut self,
        instance_id: u32,
        channel_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if !self
            .search
            .session
            .block_in_flight
            .insert(channel_id.clone())
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let ch_id_req = channel_id.clone();
        let title_req = title.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res =
                rt.spawn(async move {
                    workflow::filter::block_channel(&ch_id_req, &title_req, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search.session.block_in_flight.remove(&channel_id);
                match res {
                    Ok(Ok(())) => {
                        let _ = instance_id;
                        for entry in view.cards.values_mut() {
                            entry.related.remove_channel(&channel_id);
                        }
                        view.feed.remove_channel_items(&channel_id);
                        view.search.session.remove_blocked_channel(&channel_id);
                        if should_close_context_menu_on_channel_block(
                            view.context_menu.target.as_ref(),
                            &channel_id,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.added", &[("title", &title)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- 共有 VideoActions 操作（お気に入り・あとで見る・キュー・ライブ待機） ----

    fn toggle_favorite_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_faved: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_faved {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::favorite_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::favorite_add(video, &db, &meta_resolver)
                        .await
                        .map(|()| None)
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(removed_snapshot)) => {
                        let next_faved = !currently_faved;
                        let _ = source;
                        let mut resync_ids = Vec::new();
                        for (&id, card) in &mut view.cards {
                            if card.related.open
                                && card.related.video_actions.on_fav_change(&vid, next_faved)
                            {
                                resync_ids.push(id);
                            }
                        }
                        for id in resync_ids {
                            view.refresh_related_video_actions(id, cx);
                        }
                        if (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, next_faved)
                        {
                            view.refresh_feed_video_actions(cx);
                        }
                        if (view.search.session.initialized || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_fav_change(&vid, next_faved)
                        {
                            view.refresh_search_video_actions(cx);
                        }
                        if currently_faved {
                            if let Some(snapshot) = removed_snapshot {
                                view.push_toast_with_action(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    Some(t(view.lang, "library.undo").into()),
                                    Some(ToastAction::RestoreFavorite(snapshot)),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    cx,
                                );
                            }
                        } else {
                            view.push_toast(
                                t(view.lang, "library.favorite.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    fn restore_favorite(&mut self, entry: FavoriteEntry, cx: &mut Context<Self>) {
        let vid = entry.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::library::favorite_restore(entry, &db, &meta_resolver).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let mut resync_ids = Vec::new();
                        for (&id, card) in &mut view.cards {
                            if card.related.open
                                && card.related.video_actions.on_fav_change(&vid, true)
                            {
                                resync_ids.push(id);
                            }
                        }
                        for id in resync_ids {
                            view.refresh_related_video_actions(id, cx);
                        }
                        if (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, true)
                        {
                            view.refresh_feed_video_actions(cx);
                        }
                        if (view.search.session.initialized || view.active_tab == NavTab::Search)
                            && view.search.session.video_actions.on_fav_change(&vid, true)
                        {
                            view.refresh_search_video_actions(cx);
                        }
                        view.push_toast(
                            t(view.lang, "library.restored").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    fn toggle_watch_later_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_watch_later: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.watch_later_in_flight.insert(vid.clone()) {
            return;
        }
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_watch_later {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::watch_later_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::watch_later_add(video, &db, &meta_resolver).await
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.watch_later_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let next_wl = !currently_watch_later;
                        let _ = source;
                        let mut resync_ids = Vec::new();
                        for (&id, card) in &mut view.cards {
                            if card.related.open
                                && card
                                    .related
                                    .video_actions
                                    .on_watch_later_change(&vid, next_wl)
                            {
                                resync_ids.push(id);
                            }
                        }
                        for id in resync_ids {
                            view.refresh_related_video_actions(id, cx);
                        }
                        if (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_watch_later_change(&vid, next_wl)
                        {
                            view.refresh_feed_video_actions(cx);
                        }
                        if (view.search.session.initialized || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_watch_later_change(&vid, next_wl)
                        {
                            view.refresh_search_video_actions(cx);
                        }
                        let msg_key = if currently_watch_later {
                            "library.watchLater.removed"
                        } else {
                            "library.watchLater.added"
                        };
                        view.push_toast(t(view.lang, msg_key).to_string(), ToastKind::Info, cx);
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// 動画行からのキュー末尾追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    fn queue_add_video_ref(&mut self, video: VideoRef, cx: &mut Context<Self>) {
        match self.queue_store.queue_add(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(t(self.lang, "queue.added").to_string(), ToastKind::Info, cx);
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// 動画行からの「次に再生」追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    fn queue_play_next_video_ref(&mut self, video: VideoRef, cx: &mut Context<Self>) {
        match self.queue_store.queue_play_next(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(
                    t(self.lang, "queue.addedNext").to_string(),
                    ToastKind::Info,
                    cx,
                );
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn toggle_live_wait(
        &mut self,
        video: VideoRef,
        currently_waiting: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.live_wait_in_flight.insert(vid.clone()) {
            return;
        }
        let title = video.title.clone();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let live_wait = Arc::clone(&self.live_wait);
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if currently_waiting {
                let vid_req = vid.clone();
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_remove(&vid_req, &db, event_sink.as_ref())
                            .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
                        Ok(Ok(())) => {
                            view.push_toast(
                                t(view.lang, "livewait.removed").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                });
            } else {
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_add(
                            video,
                            &db,
                            &ytapi,
                            &innertube,
                            &live_wait,
                            event_sink.as_ref(),
                        )
                        .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
                        Ok(Ok(outcome)) => {
                            let key = wait_add_outcome_key(&outcome);
                            let msg = t_fmt(view.lang, key, &[("title", &title)]);
                            if matches!(outcome, LiveWaitAddOutcome::Live) {
                                view.push_toast_with_action(
                                    msg,
                                    ToastKind::Info,
                                    Some(t(view.lang, "livewait.playNow").into()),
                                    Some(ToastAction::PlayVideo(vid.clone())),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(msg, ToastKind::Info, cx);
                            }
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                });
            }
        })
        .detach();
    }

    fn play_video_from_toast(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, false, None, None, None, &players, &db)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    view.switch_tab(NavTab::Play, cx);
                    cx.notify();
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    // ---- 共有 VideoContextMenu 操作 ----

    fn open_video_context_menu(
        &mut self,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.feed.close_dropdown();
        self.context_menu.open_at(
            video,
            anchor_x,
            anchor_y,
            ContextMenuTrigger::RowRightClick,
            source,
        );
        self.context_menu
            .input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    fn toggle_video_context_menu_from_button(
        &mut self,
        trigger_key: String,
        video: VideoRef,
        anchor: (f32, f32),
        source: ContextMenuSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        self.feed.close_dropdown();
        let _opened =
            self.context_menu
                .toggle_from_button(trigger_key, video, anchor.0, anchor.1, source);
        self.context_menu
            .input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    fn close_video_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.is_open() {
            self.context_menu.close();
            self.context_menu
                .input
                .update(cx, |i, cx| i.set_text("", cx));
            cx.notify();
        }
    }

    fn close_feed_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.feed.close_dropdown() {
            cx.notify();
        }
    }

    fn close_context_menu_if_source_card(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let should_close = matches!(
            self.context_menu.target.as_ref(),
            Some(target)
                if matches!(
                    target.source,
                    ContextMenuSource::RelatedPanel {
                        instance_id: src_id,
                    } if src_id == instance_id
                )
        );
        if should_close {
            self.close_video_context_menu(cx);
        }
    }

    fn playlists_for_context_menu_source(&self, source: ContextMenuSource) -> Vec<Playlist> {
        match source {
            ContextMenuSource::RelatedPanel { instance_id } => self
                .cards
                .get(&instance_id)
                .map(|e| e.related.video_actions.playlists.clone())
                .unwrap_or_default(),
            ContextMenuSource::Feed => self.feed.video_actions.playlists.clone(),
            ContextMenuSource::Search => self.search.session.video_actions.playlists.clone(),
        }
    }

    fn on_context_menu_playlist_added(
        &mut self,
        _source: ContextMenuSource,
        cx: &mut Context<Self>,
    ) {
        let resync_ids: Vec<u32> = self
            .cards
            .iter()
            .filter(|(_, e)| e.related.open && e.related.video_actions.on_playlist_added())
            .map(|(&id, _)| id)
            .collect();
        for id in resync_ids {
            self.refresh_related_video_actions(id, cx);
        }
        if (self.feed.initialized || self.active_tab == NavTab::Feed)
            && self.feed.video_actions.on_playlist_added()
        {
            self.refresh_feed_video_actions(cx);
        }
        if (self.search.session.initialized || self.active_tab == NavTab::Search)
            && self.search.session.video_actions.on_playlist_added()
        {
            self.refresh_search_video_actions(cx);
        }
    }

    fn context_menu_select_playlist(
        &mut self,
        playlist_id: i64,
        playlist_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.context_menu.submitting {
            return;
        }
        let Some(target) = self.context_menu.target.clone() else {
            return;
        };
        let menu_gen = self.context_menu.session_gen;
        self.context_menu.submitting = true;
        cx.notify();

        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        let video = target.video;
        let source = target.source;

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_add(playlist_id, video, &db, &meta_resolver).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.context_menu.submitting = false;
                match res {
                    Ok(Ok(())) => {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.added",
                                &[("name", &playlist_name)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
                        finish_playlist_add_with(
                            &mut (&mut *view, &mut *cx),
                            playlist_id,
                            Some(|(v, cx): &mut (&mut ShellView, &mut Context<ShellView>)| {
                                if v.context_menu.session_gen == menu_gen {
                                    v.close_video_context_menu(cx);
                                }
                            }),
                            Some(
                                |(v, cx): &mut (&mut ShellView, &mut Context<ShellView>),
                                 _pl_id| {
                                    v.on_context_menu_playlist_added(source, cx);
                                },
                            ),
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.addFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.addFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn context_menu_create_and_add(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.submitting {
            return;
        }
        let name = self.context_menu.input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some(target) = self.context_menu.target.clone() else {
            return;
        };
        let menu_gen = self.context_menu.session_gen;
        self.context_menu.submitting = true;
        cx.notify();

        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        let video = target.video;
        let source = target.source;

        cx.spawn(async move |this, cx| {
            // 作成と初回動画追加を単一トランザクションで原子実行し、`.await` 越えの整数 ID 競合を防ぐ（[PRG-001]）
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_create_and_add(&name, video, &db, &meta_resolver)
                        .await
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.context_menu.submitting = false;
                match res {
                    Ok(Ok(pl)) => {
                        let pl_id = pl.id;
                        let pl_name = pl.name.clone();
                        for card in view.cards.values_mut() {
                            if card.related.open {
                                let _ = card.related.video_actions.on_playlist_created(pl.clone());
                            }
                        }
                        if view.feed.initialized || view.active_tab == NavTab::Feed {
                            let _ = view.feed.video_actions.on_playlist_created(pl.clone());
                        }
                        if view.search.session.initialized || view.active_tab == NavTab::Search {
                            let _ = view
                                .search
                                .session
                                .video_actions
                                .on_playlist_created(pl.clone());
                        }
                        view.push_toast(
                            t_fmt(view.lang, "library.playlist.added", &[("name", &pl_name)]),
                            ToastKind::Success,
                            cx,
                        );
                        finish_playlist_add_with(
                            &mut (&mut *view, &mut *cx),
                            pl_id,
                            Some(|(v, cx): &mut (&mut ShellView, &mut Context<ShellView>)| {
                                if v.context_menu.session_gen == menu_gen {
                                    v.close_video_context_menu(cx);
                                }
                            }),
                            Some(
                                |(v, cx): &mut (&mut ShellView, &mut Context<ShellView>), _id| {
                                    v.on_context_menu_playlist_added(source, cx);
                                },
                            ),
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // =========================================================================
    // Phase 4-4 購読フィード画面 `/feed` 配線・M6 ベンチマーク
    // =========================================================================

    fn ensure_feed_thumbnails_around(&mut self, display_anchor: usize, cx: &mut Context<Self>) {
        if self.active_tab != NavTab::Feed || self.feed.display_rows.is_empty() {
            return;
        }
        if self.paths.isolated_perf && self.m6_bench.is_some() {
            return;
        }
        let range = feed_prefetch_window(
            self.feed.display_rows.len(),
            display_anchor,
            FEED_THUMB_PREFETCH_WINDOW,
        );
        let pending: Vec<(String, Option<String>)> = self.feed.display_rows[range]
            .iter()
            .filter_map(|row| match row {
                FeedDisplayRow::Item { item_index } => self
                    .feed
                    .items
                    .get(*item_index)
                    .map(|it| (it.video_id.clone(), it.thumbnail_url.clone())),
                FeedDisplayRow::ChannelHeader { .. } | FeedDisplayRow::LoadMore => None,
            })
            .collect();
        self.feed.last_prefetched_bucket = Some(display_anchor / FEED_PREFETCH_BUCKET_SIZE);
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    fn refresh_feed_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.feed.video_actions.begin_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    if view
                        .feed
                        .video_actions
                        .apply_load(seq, fav_ids, playlists, wl_ids)
                    {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn feed_load_items(&mut self, cx: &mut Context<Self>) {
        let (seq, filter, filter_key) = self.feed.begin_reload();
        let db = self.db.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::list_feed(filter, &db, &ng).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(items)) => {
                    if let FeedReloadApplyResult::Applied { same_filter } =
                        view.feed.apply_reload(seq, filter_key, items)
                    {
                        if should_close_context_menu_on_feed_reload(
                            view.context_menu.target.as_ref(),
                            same_filter,
                            |vid| view.feed.items.iter().any(|it| it.video_id == vid),
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.ensure_feed_thumbnails_around(0, cx);
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if !view.feed.finish_reload_err(seq) {
                        return;
                    }
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
                Err(e) => {
                    if !view.feed.finish_reload_err(seq) {
                        return;
                    }
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn feed_load_more(&mut self, cx: &mut Context<Self>) {
        if !self.feed.can_load_more() {
            return;
        }
        let Some(cursor) = self.feed.feed_cursor.clone() else {
            return;
        };
        self.feed.loading_more = true;
        let seq = self.feed.load_seq;
        let filter = self.feed.build_filter(Some(cursor));
        let db = self.db.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::list_feed(filter, &db, &ng).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.feed.load_seq != seq {
                    return;
                }
                view.feed.loading_more = false;
                match res {
                    Ok(Ok(items)) => {
                        let prev_len = view.feed.display_rows.len();
                        if view.feed.apply_load_more(seq, items) {
                            view.ensure_feed_thumbnails_around(prev_len, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_refresh_meta(&mut self, cx: &mut Context<Self>) {
        let meta_seq = self.feed.bump_meta_seq();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let chs = workflow::feed::list_channels(&db).await?;
                    let cats = workflow::feed::list_categories(&db).await?;
                    Ok::<_, workflow::WorkflowError>((chs, cats))
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok((chs, cats))) => {
                    if view.feed.apply_meta(meta_seq, chs, cats) {
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if view.feed.meta_seq != meta_seq {
                        return;
                    }
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    if view.feed.meta_seq != meta_seq {
                        return;
                    }
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn feed_refresh_all(&mut self, cx: &mut Context<Self>) {
        self.feed_load_items(cx);
        self.feed_refresh_meta(cx);
    }

    fn feed_subscribe(&mut self, cx: &mut Context<Self>) {
        if self.feed.subscribe_busy {
            return;
        }
        let input = self.feed.sub_input.read(cx).text().trim().to_string();
        if input.is_empty() {
            return;
        }
        self.feed.subscribe_busy = true;
        self.feed.close_dropdown();
        let category_id = self.feed.sub_category;
        let raw_input = input.clone();
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel(
                        &input,
                        category_id,
                        &db,
                        &poller,
                        &ytapi,
                        &resolver,
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.subscribe_busy = false;
                match res {
                    Ok(Ok(ch)) => {
                        view.feed
                            .sub_input
                            .update(cx, |inp, cx| inp.set_text("", cx));
                        view.sync_subscribed_channel(&ch, &raw_input, cx);
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribed", &[("title", &ch.title)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_unsubscribe(&mut self, ch: Channel, cx: &mut Context<Self>) {
        let ch_id = ch.channel_id.clone();
        if !self.feed.unsubscribe_in_flight.insert(ch_id.clone()) {
            return;
        }
        self.feed.close_dropdown();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let ch_id_req = ch_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::unsubscribe_channel(&ch_id_req, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.unsubscribe_in_flight.remove(&ch_id);
                match res {
                    Ok(Ok(())) => {
                        view.feed.remove_unsubscribed_channel(&ch_id);
                        if should_close_context_menu_on_feed_channel_removal(
                            view.context_menu.target.as_ref(),
                            &ch_id,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        view.prune_shortcut_selection();
                        for card in view.cards.values_mut() {
                            if let Some(c) = card.channel.as_mut() {
                                if c.input.as_deref() == Some(ch_id.as_str()) {
                                    c.subscribed = false;
                                }
                            }
                        }
                        view.push_toast(
                            t_fmt(view.lang, "feed.unsubscribed", &[("title", &ch.title)]),
                            ToastKind::Info,
                            cx,
                        );
                        view.feed_refresh_all(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_set_channel_category(
        &mut self,
        channel_id: String,
        category_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.feed.close_dropdown();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let cid_req = channel_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::feed::set_channel_category(&cid_req, category_id, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    if let Some(ch) = view
                        .feed
                        .channels
                        .iter_mut()
                        .find(|c| c.channel_id == channel_id)
                    {
                        ch.category_id = category_id;
                    }
                    if should_close_feed_dropdown(
                        view.feed.dropdown.as_ref(),
                        &view.feed.channels,
                        view.feed.chan_cat_filter,
                    ) {
                        view.close_feed_dropdown(cx);
                    }
                    view.feed_refresh_meta(cx);
                    if view.feed.filter_cat.is_some() {
                        if !channel_matches_category_filter(category_id, view.feed.filter_cat) {
                            view.feed.remove_channel_items(&channel_id);
                            if should_close_context_menu_on_feed_channel_removal(
                                view.context_menu.target.as_ref(),
                                &channel_id,
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                        }
                        view.feed_load_items(cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn feed_create_category(&mut self, cx: &mut Context<Self>) {
        if self.feed.create_cat_busy {
            return;
        }
        let name = self.feed.new_cat_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        self.feed.create_cat_busy = true;
        self.feed.close_dropdown();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::create_category(&name, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.create_cat_busy = false;
                match res {
                    Ok(Ok(cat)) => {
                        let cat_name = cat.name.clone();
                        view.feed.categories.push(cat);
                        view.feed
                            .new_cat_input
                            .update(cx, |inp, cx| inp.set_text("", cx));
                        view.feed_refresh_meta(cx);
                        view.push_toast(
                            t_fmt(view.lang, "feed.categoryAdded", &[("name", &cat_name)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_mark_read(&mut self, video_id: String, cx: &mut Context<Self>) {
        if !self.feed.mark_read_in_flight.insert(video_id.clone()) {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let vid_req = video_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(
                    async move { workflow::feed::mark_read(Some(vec![vid_req]), None, &db).await },
                )
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.mark_read_in_flight.remove(&video_id);
                match res {
                    Ok(Ok(_)) => {
                        view.feed.mark_item_read_local(&video_id);
                        if should_close_context_menu_on_feed_read(
                            view.context_menu.target.as_ref(),
                            &video_id,
                            view.feed.unread_only,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_mark_all_read(&mut self, cx: &mut Context<Self>) {
        if self.feed.mark_all_read_busy {
            return;
        }
        self.feed.mark_all_read_busy = true;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::mark_read(None, Some(true), &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.mark_all_read_busy = false;
                match res {
                    Ok(Ok(_)) => {
                        view.feed_load_items(cx);
                        view.push_toast(
                            t(view.lang, "feed.markedAllRead").to_string(),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_play_item(&mut self, item: FeedItem, cx: &mut Context<Self>) {
        let vid = item.video_id.clone();
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let db_read = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            // 再生成功時のみ個別既読化する（失敗したら未読のまま残し遷移もしない）
            let vid_play = vid.clone();
            let play_res = rt
                .spawn(async move {
                    workflow::player::play_video(&vid_play, false, None, None, None, &players, &db)
                        .await
                })
                .await;
            match play_res {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                    return;
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                    return;
                }
            }

            // 既読化の失敗は通知に留めて遷移を止めない
            let vid_read = vid.clone();
            let read_res = rt
                .spawn(async move {
                    workflow::feed::mark_read(Some(vec![vid_read]), None, &db_read).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match read_res {
                    Ok(Ok(_)) => {
                        view.feed.mark_item_read_local(&vid);
                        if should_close_context_menu_on_feed_read(
                            view.context_menu.target.as_ref(),
                            &vid,
                            view.feed.unread_only,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.readMarkFailed", &[("message", &msg)]),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.readMarkFailed", &[("message", &msg)]),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                }
                if view.navigate_on_play && view.active_tab != NavTab::Play {
                    view.switch_tab(NavTab::Play, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_refresh_now(&mut self, cx: &mut Context<Self>) {
        workflow::feed::feed_refresh(None, &self.feed_poller, &self.meta_resolver);
        self.push_toast(
            t(self.lang, "feed.refreshQueued").to_string(),
            ToastKind::Info,
            cx,
        );
    }

    fn feed_select_channel(&mut self, ch: Channel, cx: &mut Context<Self>) {
        let ch_id = ch.channel_id.clone();
        self.feed.select_channel_feed(ch);
        self.feed_load_items(cx);
        workflow::feed::feed_refresh(Some(&ch_id), &self.feed_poller, &self.meta_resolver);
        cx.notify();
    }

    fn feed_clear_channel(&mut self, cx: &mut Context<Self>) {
        self.feed.clear_channel_feed();
        self.feed_load_items(cx);
        cx.notify();
    }

    fn feed_backfill(&mut self, cx: &mut Context<Self>) {
        let Some(ch) = self.feed.filter_channel.clone() else {
            return;
        };
        if self.feed.backfilling {
            return;
        }
        self.feed.backfilling = true;
        let ch_id = ch.channel_id;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let poller = Arc::clone(&self.feed_poller);
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::feed::feed_backfill(&ch_id, &db, &resolver, &poller, &meta_resolver)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.backfilling = false;
                match res {
                    Ok(Ok(outcome)) => {
                        if !outcome.errors.is_empty() {
                            let joined = outcome.errors.join(" / ");
                            view.push_toast(
                                t_fmt(view.lang, "feed.backfillPartial", &[("message", &joined)]),
                                ToastKind::Warn,
                                cx,
                            );
                        } else {
                            let count_str = outcome.inserted.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "feed.backfilled", &[("count", &count_str)]),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        view.feed_load_items(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.backfillFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.backfillFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_row_callbacks(&self, cx: &mut Context<Self>) -> FeedRowCallbacks {
        let e_play = cx.entity().clone();
        let e_read = cx.entity().clone();
        let e_block = cx.entity().clone();
        let e_fav = cx.entity().clone();
        let e_pl = cx.entity().clone();
        let e_ctx = cx.entity().clone();
        let e_wl = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();
        let e_lw = cx.entity().clone();

        FeedRowCallbacks {
            on_play: Rc::new(move |item, _, cx| {
                e_play.update(cx, |this, cx| this.feed_play_item(item, cx));
            }),
            on_mark_read: Rc::new(move |vid, _, cx| {
                e_read.update(cx, |this, cx| this.feed_mark_read(vid, cx));
            }),
            on_block: Rc::new(move |ch_id, title, _, cx| {
                e_block.update(cx, |this, cx| {
                    this.block_related_channel(0, ch_id, title, cx);
                });
            }),
            on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                e_fav.update(cx, |this, cx| {
                    this.toggle_favorite_for_source(ContextMenuSource::Feed, video, faved, cx);
                });
            }),
            on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                e_pl.update(cx, |this, cx| {
                    this.toggle_video_context_menu_from_button(
                        trigger_key,
                        video,
                        (x, y),
                        ContextMenuSource::Feed,
                        win,
                        cx,
                    );
                });
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Feed, win, cx);
                });
            }),
            on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                e_wl.update(cx, |this, cx| {
                    this.toggle_watch_later_for_source(ContextMenuSource::Feed, video, wl, cx);
                });
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
            on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
            }),
        }
    }

    fn render_feed_tab(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let sub_non_empty = !self.feed.sub_input.read(cx).text().trim().is_empty();
        let cat_non_empty = !self.feed.new_cat_input.read(cx).text().trim().is_empty();
        let now_ms = now_epoch_ms();
        let row_callbacks = self.feed_row_callbacks(cx);
        let row_height = feed_virtual_row_height(self.density);

        let e_load_more = cx.entity().clone();
        let on_load_more: FeedClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.feed_load_more(cx));
        });

        let flat_list_el = if !self.feed.display_rows.is_empty() {
            let item_count = self.feed.display_rows.len();
            let scroll_handle = self.feed.list_scroll_handle.clone();
            let row_cbs_vlist = row_callbacks;
            let on_more_vlist = Rc::clone(&on_load_more);
            let vlist = virtual_list(
                "ytb-feed-virtual-list",
                item_count,
                &scroll_handle,
                cx,
                move |this, range, window, cx| {
                    // 可視範囲バケットが変化したときのみイベント駆動で表示順サムネイル先読みを予約する
                    // （通常・グループ両モード共通、毎フレーム自動再取得は行わない）
                    if !this.feed.display_rows.is_empty()
                        && range.start < this.feed.display_rows.len()
                    {
                        let bucket = range.start / FEED_PREFETCH_BUCKET_SIZE;
                        if this.feed.last_prefetched_bucket != Some(bucket) {
                            this.feed.last_prefetched_bucket = Some(bucket);
                            let anchor = range.start;
                            let entity = cx.entity().clone();
                            window.defer(cx, move |_, cx| {
                                entity.update(cx, |view, cx| {
                                    view.ensure_feed_thumbnails_around(anchor, cx);
                                });
                            });
                        }
                    }

                    let waiting_ids: HashSet<String> =
                        this.live_waits.iter().map(|w| w.video_id.clone()).collect();
                    let active_trigger =
                        this.context_menu
                            .target
                            .as_ref()
                            .and_then(|t| match &t.trigger {
                                ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                ContextMenuTrigger::RowRightClick => None,
                            });
                    let selected_vid = this.selected_feed_video_id().map(str::to_string);
                    let render_ctx = FeedRowRenderCtx {
                        state: &this.feed,
                        image_cache: &this.image_cache,
                        thumbs: &this.thumbs,
                        waiting_ids: &waiting_ids,
                        active_menu_trigger_key: active_trigger,
                        selected_video_id: selected_vid.as_deref(),
                        tz_offset_minutes: this.tz_offset_minutes,
                        now_ms,
                        metrics: this.density.metrics(),
                        theme: this.theme,
                        lang: this.lang,
                    };

                    let mut out = Vec::with_capacity(range.len());
                    for idx in range {
                        match this.feed.display_rows.get(idx) {
                            Some(FeedDisplayRow::ChannelHeader { title, count, .. }) => {
                                out.push(render_feed_channel_header_row(
                                    idx, title, *count, row_height, this.theme,
                                ));
                            }
                            Some(FeedDisplayRow::Item { item_index }) => {
                                if let Some(item) = this.feed.items.get(*item_index) {
                                    out.push(render_feed_row(
                                        idx,
                                        item,
                                        &render_ctx,
                                        &row_cbs_vlist,
                                        Some(row_height),
                                    ));
                                }
                            }
                            Some(FeedDisplayRow::LoadMore) => {
                                out.push(render_feed_load_more_row(
                                    this.feed.loading_more,
                                    this.feed.reloading,
                                    row_height,
                                    this.theme,
                                    this.lang,
                                    Rc::clone(&on_more_vlist),
                                ));
                            }
                            None => {}
                        }
                    }
                    out
                },
            )
            .size_full();
            Some(vlist.into_any_element())
        } else {
            None
        };

        let waiting_ids: HashSet<String> =
            self.live_waits.iter().map(|w| w.video_id.clone()).collect();
        let active_trigger = self
            .context_menu
            .target
            .as_ref()
            .and_then(|t| match &t.trigger {
                ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                ContextMenuTrigger::RowRightClick => None,
            });
        let selected_vid = self.selected_feed_video_id().map(str::to_string);
        let render_ctx = FeedRowRenderCtx {
            state: &self.feed,
            image_cache: &self.image_cache,
            thumbs: &self.thumbs,
            waiting_ids: &waiting_ids,
            active_menu_trigger_key: active_trigger,
            selected_video_id: selected_vid.as_deref(),
            tz_offset_minutes: self.tz_offset_minutes,
            now_ms,
            metrics: self.density.metrics(),
            theme: self.theme,
            lang: self.lang,
        };

        let e_sub = cx.entity().clone();
        let e_cat = cx.entity().clone();
        let e_dd = cx.entity().clone();
        let e_sel_ch = cx.entity().clone();
        let e_unsub = cx.entity().clone();
        let e_unread = cx.entity().clone();
        let e_group = cx.entity().clone();
        let e_refresh = cx.entity().clone();
        let e_mark_all = cx.entity().clone();
        let e_bf = cx.entity().clone();
        let e_clr = cx.entity().clone();

        render_feed_page(
            &render_ctx,
            sub_non_empty,
            cat_non_empty,
            viewport_width,
            viewport_height,
            flat_list_el,
            FeedPageCallbacks {
                on_subscribe: Rc::new(move |_, cx| {
                    e_sub.update(cx, |this, cx| this.feed_subscribe(cx));
                }),
                on_create_category: Rc::new(move |_, cx| {
                    e_cat.update(cx, |this, cx| this.feed_create_category(cx));
                }),
                on_toggle_dropdown: Rc::new(move |kind: FeedDropdownKind, x, y, win, cx| {
                    e_dd.update(cx, |this, cx| {
                        this.blur_any_focused_text_input(win, cx);
                        this.close_video_context_menu(cx);
                        this.feed.toggle_dropdown(kind, x, y);
                        cx.notify();
                    });
                }),
                on_select_channel_feed: Rc::new(move |ch, _, cx| {
                    e_sel_ch.update(cx, |this, cx| this.feed_select_channel(ch, cx));
                }),
                on_unsubscribe: Rc::new(move |ch, _, cx| {
                    e_unsub.update(cx, |this, cx| this.feed_unsubscribe(ch, cx));
                }),
                on_toggle_unread_only: Rc::new(move |_, cx| {
                    e_unread.update(cx, |this, cx| {
                        this.feed.unread_only = !this.feed.unread_only;
                        this.feed.close_dropdown();
                        this.feed_load_items(cx);
                        cx.notify();
                    });
                }),
                on_toggle_group_by_channel: Rc::new(move |_, cx| {
                    e_group.update(cx, |this, cx| {
                        this.feed.toggle_group_by_channel();
                        this.ensure_feed_thumbnails_around(0, cx);
                        cx.notify();
                    });
                }),
                on_refresh_now: Rc::new(move |_, cx| {
                    e_refresh.update(cx, |this, cx| this.feed_refresh_now(cx));
                }),
                on_mark_all_read: Rc::new(move |_, cx| {
                    e_mark_all.update(cx, |this, cx| this.feed_mark_all_read(cx));
                }),
                on_backfill: Rc::new(move |_, cx| {
                    e_bf.update(cx, |this, cx| this.feed_backfill(cx));
                }),
                on_clear_channel_feed: Rc::new(move |_, cx| {
                    e_clr.update(cx, |this, cx| this.feed_clear_channel(cx));
                }),
                on_load_more,
            },
        )
    }

    // =========================================================================
    // Phase 4-5 検索画面 `/search` 配線・横断同期
    // =========================================================================

    fn sync_subscribed_channel(
        &mut self,
        ch: &ytb_core::model::Channel,
        raw_input: &str,
        cx: &mut Context<Self>,
    ) {
        for card in self.cards.values_mut() {
            if let Some(c) = card.channel.as_mut() {
                if c.input.as_deref() == Some(ch.channel_id.as_str())
                    || c.input.as_deref() == Some(raw_input)
                {
                    c.input = Some(ch.channel_id.clone());
                    if c.title.is_none() {
                        c.title = Some(ch.title.clone());
                    }
                    c.subscribed = true;
                }
            }
        }
        if self.feed.initialized || self.active_tab == NavTab::Feed {
            self.feed_refresh_all(cx);
        }
    }

    fn ensure_search_thumbnails_around(&mut self, anchor: usize, cx: &mut Context<Self>) {
        if self.active_tab != NavTab::Search || self.search.session.pagination.results.is_empty() {
            return;
        }
        let range = feed_prefetch_window(
            self.search.session.pagination.results.len(),
            anchor,
            SEARCH_THUMB_PREFETCH_WINDOW,
        );
        let pending: Vec<(String, Option<String>)> = self.search.session.pagination.results[range]
            .iter()
            .map(|r| (r.video_id.clone(), r.thumbnail_url.clone()))
            .collect();
        self.search.session.last_prefetched_bucket = Some(anchor / SEARCH_PREFETCH_BUCKET_SIZE);
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    fn refresh_search_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.search.session.video_actions.begin_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    if view
                        .search
                        .session
                        .video_actions
                        .apply_load(seq, fav_ids, playlists, wl_ids)
                    {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn search_submit(&mut self, cx: &mut Context<Self>) {
        if self.search.session.searching {
            return;
        }
        let q = self.search.query_input.read(cx).text().trim().to_string();
        if q.is_empty() {
            return;
        }
        let seq = self.search.session.begin_initial_request();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        let query_req = q.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::search(
                        &query_req,
                        Some(workflow::discovery::SEARCH_LIMIT),
                        &db,
                        &ytapi,
                        &resolver,
                        &ng,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        if view.search.apply_initial(seq, q, page) {
                            if should_close_context_menu_on_search_reset(
                                view.context_menu.target.as_ref(),
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            if matches!(view.shortcut_selected, Some(ShortcutRowKey::Search(_))) {
                                view.shortcut_selected = None;
                            }
                            view.prune_shortcut_selection();
                            view.ensure_search_thumbnails_around(0, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_load_more(&mut self, cx: &mut Context<Self>) {
        if self.search.session.searching
            || self.search.session.searched_query.is_empty()
            || !self.search.session.pagination.has_more
        {
            return;
        }
        if !should_fetch_more_from_backend(&self.search.session.pagination) {
            let prev_len = self.search.session.pagination.results.len();
            self.search.session.consume_pending();
            self.prune_shortcut_selection();
            self.ensure_search_thumbnails_around(prev_len, cx);
            cx.notify();
            return;
        }
        let next_limit = next_search_count(&self.search.session.pagination);
        let query = self.search.session.searched_query.clone();
        let seq = self.search.session.begin_request();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        let count_req = next_limit.min(u32::MAX as usize) as u32;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::search(
                        &query,
                        Some(count_req),
                        &db,
                        &ytapi,
                        &resolver,
                        &ng,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        let prev_len = view.search.session.pagination.results.len();
                        if view.search.session.apply_load_more(seq, page, next_limit) {
                            view.prune_shortcut_selection();
                            view.ensure_search_thumbnails_around(prev_len, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.search.session.finish_err(seq) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "search.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_play_item(&mut self, video_id: String, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, true, None, None, None, &players, &db)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if view.navigate_on_play && view.active_tab != NavTab::Play {
                        view.switch_tab(NavTab::Play, cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn search_subscribe(&mut self, input: String, display_title: String, cx: &mut Context<Self>) {
        let key = input.trim().to_string();
        if key.is_empty() || !self.search.session.subscribe_in_flight.insert(key.clone()) {
            return;
        }
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        let raw_input = key.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel(
                        &raw_input, None, &db, &poller, &ytapi, &resolver,
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search.session.subscribe_in_flight.remove(&key);
                match res {
                    Ok(Ok(ch)) => {
                        view.sync_subscribed_channel(&ch, &key, cx);
                        let title = if ch.title.trim().is_empty() {
                            display_title.as_str()
                        } else {
                            ch.title.as_str()
                        };
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribed", &[("title", title)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_row_callbacks(&self, cx: &mut Context<Self>) -> SearchRowCallbacks {
        let e_play = cx.entity().clone();
        let e_sub = cx.entity().clone();
        let e_block = cx.entity().clone();
        let e_fav = cx.entity().clone();
        let e_pl = cx.entity().clone();
        let e_ctx = cx.entity().clone();
        let e_wl = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();
        let e_lw = cx.entity().clone();

        SearchRowCallbacks {
            on_play: Rc::new(move |vid, _, cx| {
                e_play.update(cx, |this, cx| this.search_play_item(vid, cx));
            }),
            on_subscribe: Rc::new(move |input, title, _, cx| {
                e_sub.update(cx, |this, cx| this.search_subscribe(input, title, cx));
            }),
            on_block: Rc::new(move |ch_id, title, _, cx| {
                e_block.update(cx, |this, cx| {
                    this.block_related_channel(0, ch_id, title, cx);
                });
            }),
            on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                e_fav.update(cx, |this, cx| {
                    this.toggle_favorite_for_source(ContextMenuSource::Search, video, faved, cx);
                });
            }),
            on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                e_pl.update(cx, |this, cx| {
                    this.toggle_video_context_menu_from_button(
                        trigger_key,
                        video,
                        (x, y),
                        ContextMenuSource::Search,
                        win,
                        cx,
                    );
                });
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Search, win, cx);
                });
            }),
            on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                e_wl.update(cx, |this, cx| {
                    this.toggle_watch_later_for_source(ContextMenuSource::Search, video, wl, cx);
                });
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
            on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
            }),
        }
    }

    fn render_search_tab(
        &mut self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query_non_empty = !self.search.query_input.read(cx).text().trim().is_empty();
        let row_callbacks = self.search_row_callbacks(cx);
        let narrow = search_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let row_height = search_virtual_row_height(self.density, narrow);

        let e_load_more = cx.entity().clone();
        let on_load_more: SearchClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.search_load_more(cx));
        });

        let item_count = self.search.session.display_row_count();
        let list_el = if item_count > 0 {
            let scroll_handle = self.search.list_scroll_handle.clone();
            let row_cbs_vlist = row_callbacks;
            let on_more_vlist = Rc::clone(&on_load_more);
            let vlist = virtual_list(
                "ytb-search-virtual-list",
                item_count,
                &scroll_handle,
                cx,
                move |this, range, window, cx| {
                    let results_len = this.search.session.pagination.results.len();
                    if results_len > 0 && range.start < results_len {
                        let bucket = range.start / SEARCH_PREFETCH_BUCKET_SIZE;
                        if this.search.session.last_prefetched_bucket != Some(bucket) {
                            this.search.session.last_prefetched_bucket = Some(bucket);
                            let anchor = range.start;
                            let entity = cx.entity().clone();
                            window.defer(cx, move |_, cx| {
                                entity.update(cx, |view, cx| {
                                    view.ensure_search_thumbnails_around(anchor, cx);
                                });
                            });
                        }
                    }

                    let waiting_ids: HashSet<String> =
                        this.live_waits.iter().map(|w| w.video_id.clone()).collect();
                    let active_trigger =
                        this.context_menu
                            .target
                            .as_ref()
                            .and_then(|t| match &t.trigger {
                                ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                ContextMenuTrigger::RowRightClick => None,
                            });
                    let selected_vid = this.selected_search_video_id().map(str::to_string);
                    let render_ctx = SearchRowRenderCtx {
                        state: &this.search,
                        image_cache: &this.image_cache,
                        thumbs: &this.thumbs,
                        waiting_ids: &waiting_ids,
                        active_menu_trigger_key: active_trigger,
                        selected_video_id: selected_vid.as_deref(),
                        metrics: this.density.metrics(),
                        theme: this.theme,
                        lang: this.lang,
                    };

                    let mut out = Vec::with_capacity(range.len());
                    for idx in range {
                        if let Some(item) = this.search.session.pagination.results.get(idx) {
                            out.push(render_search_row(
                                idx,
                                item,
                                &render_ctx,
                                &row_cbs_vlist,
                                Some(row_height),
                                narrow,
                            ));
                        } else if this.search.session.pagination.has_more && idx == results_len {
                            out.push(render_search_load_more_row(
                                this.search.session.searching,
                                row_height,
                                this.theme,
                                this.lang,
                                Rc::clone(&on_more_vlist),
                            ));
                        }
                    }
                    out
                },
            )
            .size_full();
            Some(vlist.into_any_element())
        } else {
            None
        };

        let e_search = cx.entity().clone();
        render_search_page(
            &self.search,
            query_non_empty,
            list_el,
            self.theme,
            self.lang,
            SearchPageCallbacks {
                on_search: Rc::new(move |_, cx| {
                    e_search.update(cx, |this, cx| this.search_submit(cx));
                }),
                on_load_more,
            },
        )
    }

    // ---- M6（500 件フィード初回描画）ベンチマーク状態機械 ----

    fn fail_m6_benchmark(&mut self, reason: &str) {
        if self.m6_bench.take().is_some() {
            tracing::warn!(reason, "M6 フィード描画計測に失敗");
            ytb_core::util::perf::log_startup_phase(
                "m6_error",
                ytb_core::util::perf::elapsed_ms(),
                None,
            );
        }
    }

    fn advance_m6_benchmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m6) = self.m6_bench.as_mut() else {
            return;
        };
        if m6.pending_next_frame {
            return;
        }
        match m6.phase {
            M6BenchPhase::HomeFrame => {
                if self.active_tab != NavTab::Play {
                    self.active_tab = NavTab::Play;
                    self.feed.reset_for_m6_run();
                }
                m6.pending_next_frame = true;
                let entity = cx.entity().clone();
                window.refresh();
                window.on_next_frame(move |_, cx| {
                    entity.update(cx, |view, cx| {
                        let Some(m6) = view.m6_bench.as_mut() else {
                            return;
                        };
                        m6.pending_next_frame = false;
                        m6.phase = M6BenchPhase::FeedData {
                            started_at: Instant::now(),
                        };
                        view.switch_tab(NavTab::Feed, cx);
                        cx.notify();
                    });
                });
            }
            M6BenchPhase::FeedData { started_at } => {
                if self.active_tab == NavTab::Feed && self.feed.items.len() >= m6.item_count {
                    m6.phase = M6BenchPhase::FeedPainted;
                    m6.pending_next_frame = true;
                    let entity = cx.entity().clone();
                    // 現在の 500 件描画フレーム（レイアウト・ペイント・GPU 提出）完了後の次フレーム先頭で計測終了
                    window.refresh();
                    window.on_next_frame(move |_, cx| {
                        entity.update(cx, |view, cx| {
                            let Some(m6) = view.m6_bench.as_mut() else {
                                return;
                            };
                            let duration_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                            ytb_core::util::perf::log_startup_phase(
                                "m6_feed_render",
                                ytb_core::util::perf::elapsed_ms(),
                                Some(duration_ms),
                            );
                            m6.completed_runs += 1;
                            m6.pending_next_frame = false;
                            if m6.completed_runs >= m6.total_runs {
                                ytb_core::util::perf::log_startup_phase(
                                    "m6_done",
                                    ytb_core::util::perf::elapsed_ms(),
                                    None,
                                );
                                view.m6_bench = None;
                            } else {
                                m6.phase = M6BenchPhase::HomeFrame;
                                view.switch_tab(NavTab::Play, cx);
                                view.feed.reset_for_m6_run();
                                cx.notify();
                            }
                        });
                    });
                }
            }
            M6BenchPhase::FeedPainted => {}
        }
    }

    // =========================================================================
    // 描画ヘルパ
    // =========================================================================

    fn render_nav_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut nav_items = div().flex().items_center().gap_1().flex_shrink_0();
        for tab in NavTab::ALL {
            let active = self.active_tab == tab;
            let label = t(lang, tab.label_key()).to_string();
            nav_items = nav_items.child(
                div()
                    .id(("ytb-nav", tab as usize))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .bg(if active {
                        theme.bg_highlight
                    } else {
                        theme.bg_panel
                    })
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .text_color(if active { theme.fg } else { theme.fg_muted })
                    .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_tab(tab, cx);
                        if tab == NavTab::Settings && this.deps_list.is_empty() {
                            this.refresh_deps_status(cx);
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        // 共通ナビのキュー入口（一時キュー件数バッジ付きトグル）
        let temp_count = self.queue_store.temp_queue().items.len();
        let queue_open = self.queue_store.panel_open;
        let queue_label = if temp_count > 0 {
            format!("{} ({temp_count})", t(lang, "nav.queue"))
        } else {
            t(lang, "nav.queue").to_string()
        };
        nav_items = nav_items.child(
            div()
                .id("ytb-nav-queue")
                .px_2p5()
                .py_1()
                .rounded_md()
                .text_xs()
                .whitespace_nowrap()
                .cursor_pointer()
                .bg(if queue_open {
                    theme.bg_highlight
                } else {
                    theme.bg_panel
                })
                .border_1()
                .border_color(if queue_open {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if queue_open { theme.fg } else { theme.fg_muted })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.queue_store.panel_open = !this.queue_store.panel_open;
                    if !this.queue_store.panel_open {
                        this.save_playlist_open = false;
                        this.bookmark_editing_id = None;
                    }
                    cx.notify();
                }))
                .child(queue_label),
        );

        div()
            .w_full()
            .px_3()
            .py_2()
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child("yt-browser"),
            )
            .child(nav_items)
    }

    fn render_play_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();

        let force_btn_label = if self.pip_default {
            t(lang, "play.btn.forceNormal")
        } else {
            t(lang, "play.btn.forcePip")
        };
        let force_pip_value = !self.pip_default;

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(button(
                "play-btn-start",
                t(lang, "play.btn.play"),
                ButtonVariant::Primary,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(false, None, cx);
                }),
            ));

        if let Some(hint) = &self.resume_hint {
            let pos = fmt_duration(hint.position_sec as f64);
            action_row = action_row.child(button(
                "play-btn-resume",
                t_fmt(lang, "play.btn.resume", &[("position", &pos)]),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(true, None, cx);
                }),
            ));
        }

        action_row = action_row
            .child(button(
                "play-btn-force-mode",
                force_btn_label,
                ButtonVariant::Ghost,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.trigger_play_from_input(false, Some(force_pip_value), cx);
                }),
            ))
            .child(button(
                "play-btn-queue-add",
                t(lang, "queue.add"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_queue_add_from_input(cx);
                }),
            ));

        // ステータス行（DB + yt-dlp + 更新ボタン）
        let db_text = match (self.db_schema_version, &self.db_error) {
            (Some(v), _) => {
                let vs = v.to_string();
                t_fmt(lang, "play.dbStatus", &[("version", &vs)])
            }
            (None, Some(err)) => t_fmt(lang, "play.dbError", &[("message", err)]),
            (None, None) => "...".to_string(),
        };

        let ytdlp_text = if self.ytdlp_checking {
            t(lang, "play.ytdlp.checking").to_string()
        } else if let Some(st) = &self.ytdlp_status {
            match (&st.path, &st.version) {
                (Some(p), Some(v)) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", v), ("path", p)])
                }
                (Some(p), None) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", "?"), ("path", p)])
                }
                (None, _) => t(lang, "play.ytdlp.missing").to_string(),
            }
        } else {
            t(lang, "play.ytdlp.missing").to_string()
        };

        let play_form = div()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg)
                    .child(t(lang, "play.title").to_string()),
            )
            .child(self.play_input.clone())
            .when_some(self.resume_hint.as_ref(), |el, hint| {
                let pos = fmt_duration(hint.position_sec as f64);
                let title = if hint.title.trim().is_empty() {
                    hint.video_id.as_str()
                } else {
                    hint.title.as_str()
                };
                el.child(div().text_xs().text_color(theme.accent).child(t_fmt(
                    lang,
                    "play.resumeHint",
                    &[("position", &pos), ("title", title)],
                )))
            })
            .child(action_row)
            .child(
                div()
                    .pt_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(db_text)
                            .child(ytdlp_text),
                    )
                    .child(button(
                        "play-ytdlp-update",
                        if self.ytdlp_updating {
                            t(lang, "play.ytdlp.updating")
                        } else {
                            t(lang, "play.ytdlp.update")
                        },
                        ButtonVariant::Ghost,
                        self.ytdlp_updating,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.run_ytdlp_update(cx);
                        }),
                    )),
            );

        // プレイヤーカードセクション
        let pip_count = self.cards.values().filter(|c| c.state.pip).count();
        let pip_count_s = pip_count.to_string();

        let mut cards_section = div().flex().flex_col().gap_3().child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(t(lang, "player.section.title").to_string()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "player.pipTile.count",
                            &[("count", &pip_count_s)],
                        )))
                        .child(button(
                            "player-pip-tile",
                            t(lang, "player.pipTile"),
                            ButtonVariant::Default,
                            self.pip_tile_busy || pip_count == 0,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.tile_pip_windows(cx);
                            }),
                        )),
                ),
        );

        if self.cards.is_empty() {
            cards_section = cards_section.child(
                div()
                    .p(px(metrics.row_pad_y + 4.0))
                    .rounded_md()
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.empty").to_string()),
            );
        } else {
            for (&instance_id, entry) in &self.cards {
                cards_section =
                    cards_section.child(self.render_player_card(instance_id, entry, cx));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap + 4.0))
            .child(play_form)
            .child(cards_section)
    }

    fn render_player_card(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let st = &entry.state;

        let display_title = {
            let clean = sanitize_media_title(&st.media_title);
            if clean.is_empty() {
                st.video_id.clone()
            } else {
                clean.to_string()
            }
        };
        let status_label = match st.state {
            PlayStatus::Idle => "IDLE",
            PlayStatus::Playing => "PLAYING",
            PlayStatus::Paused => "PAUSED",
            PlayStatus::Buffering => "BUFFERING",
            PlayStatus::Ended => "ENDED",
        };

        // チャンネル名＋購読ボタン
        let channel_title = entry
            .channel
            .as_ref()
            .and_then(|c| c.title.clone())
            .unwrap_or_default();
        let can_subscribe = entry
            .channel
            .as_ref()
            .is_some_and(|c| c.input.is_some() && !c.subscribed);
        let is_subscribed = entry.channel.as_ref().is_some_and(|c| c.subscribed);

        let pause_next = !st.pause;
        let vol_down = (st.volume - 10.0).clamp(0.0, 130.0);
        let vol_up = (st.volume + 10.0).clamp(0.0, 130.0);
        let vol_pct = st.volume.round() as i64;
        let pip_next = !st.pip;
        let video_id_copy = st.video_id.clone();
        let media_title_copy = st.media_title.clone();

        // 速度切替ボタン群
        let mut speed_row = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(format!("{}:", t(lang, "player.speed"))),
        );
        for (idx, &spd) in SPEED_PRESETS.iter().enumerate() {
            let active = (st.speed - spd).abs() < 0.01;
            speed_row = speed_row.child(button(
                SharedString::from(format!("p-{instance_id}-spd-{idx}")),
                format!("{spd}x"),
                if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.send_player_action(instance_id, PlayerAction::Speed { value: spd }, cx);
                }),
            ));
        }

        // 画質プリセット群
        let mut quality_row = div().flex().flex_wrap().items_center().gap_1().child(
            div().text_xs().text_color(theme.fg_muted).child(format!(
                "{}: {}",
                t(lang, "player.quality"),
                quality_label(lang, &st.format)
            )),
        );
        for (idx, preset) in QUALITY_PRESETS.iter().enumerate() {
            let active = st.format == preset.format;
            let fmt_str = preset.format.to_string();
            quality_row = quality_row.child(button(
                SharedString::from(format!("p-{instance_id}-q-{idx}")),
                t(lang, preset.label_key),
                if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.send_player_action(
                        instance_id,
                        PlayerAction::Quality {
                            format: fmt_str.clone(),
                        },
                        cx,
                    );
                }),
            ));
        }

        // 字幕トラック切替群
        let mut sub_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(format!("{}:", t(lang, "player.subtitle"))),
            )
            .child(button(
                SharedString::from(format!("p-{instance_id}-sub-no")),
                t(lang, "player.subtitle.off"),
                if st.sid == "no" {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.send_player_action(
                        instance_id,
                        PlayerAction::SubTrack { sid: "no".into() },
                        cx,
                    );
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-sub-auto")),
                t(lang, "player.subtitle.auto"),
                if st.sid == "auto" {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.send_player_action(
                        instance_id,
                        PlayerAction::SubTrack { sid: "auto".into() },
                        cx,
                    );
                }),
            ));
        for track in &st.sub_tracks {
            let sid_str = track.id.to_string();
            let active = st.sid == sid_str;
            let label = sub_track_label(track);
            sub_row = sub_row.child(button(
                SharedString::from(format!("p-{instance_id}-sub-{}", track.id)),
                label,
                if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.send_player_action(
                        instance_id,
                        PlayerAction::SubTrack {
                            sid: sid_str.clone(),
                        },
                        cx,
                    );
                }),
            ));
        }

        // Phase 4-3b 本接続ボタン（キュー・ループ・A-B・ブックマーク）＋後続フェーズ（4-3c / 4-7）準備中ボタン
        let loop_mode = self.queue_store.loop_mode(instance_id);
        let ab_state = self.ab_store.state_for(instance_id, &st.video_id);
        let ab_busy = self.ab_in_flight.contains(&instance_id);
        let carrying_queue = self.queue_store.queue_key_of_instance(instance_id);
        let vid_for_ab = st.video_id.clone();
        let vid_for_bm = st.video_id.clone();
        let pos_for_bm = st.position;

        let coming_soon_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(button(
                SharedString::from(format!("p-{instance_id}-queue")),
                t(lang, "queue.show"),
                if carrying_queue.is_some() {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Default
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let target_key = this
                        .queue_store
                        .queue_key_of_instance(instance_id)
                        .unwrap_or(None);
                    this.queue_store.panel_selected = target_key;
                    this.queue_store.panel_side_tab = None;
                    this.queue_store.panel_open = true;
                    cx.notify();
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-loop")),
                t(lang, loop_mode.label_key()),
                if loop_mode != LoopMode::None {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Default
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.cycle_player_loop(instance_id, cx);
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-ab")),
                t(lang, ab_state.label_key()),
                if ab_state != AbState::Off {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Default
                },
                ab_busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.cycle_player_ab(instance_id, vid_for_ab.clone(), cx);
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-bookmark")),
                t(lang, "bookmark.add"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.add_bookmark(vid_for_bm.clone(), pos_for_bm, cx);
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-related")),
                if entry.related.open {
                    t(lang, "related.hide")
                } else {
                    t(lang, "related.show")
                },
                if entry.related.open {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Default
                },
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_related_panel(instance_id, cx);
                }),
            ))
            .child(button(
                SharedString::from(format!("p-{instance_id}-soon-chat")),
                t(lang, "player.comingSoon.chat"),
                ButtonVariant::Ghost,
                true,
                theme,
                |_, _, _| {},
            ));

        let mut card = div()
            .id(("ytb-player-card", instance_id as usize))
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            // タイトル + 状態バッジ + チャンネル購読
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.fg)
                                    .child(format!("#{instance_id} {display_title}")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme.fg_muted)
                                    .child(status_label)
                                    .when(st.pip, |el| {
                                        el.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(theme.bg_highlight)
                                                .text_color(theme.fg)
                                                .child("PiP"),
                                        )
                                    })
                                    .when(!channel_title.is_empty(), |el| el.child(channel_title)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(can_subscribe || is_subscribed || entry.subscribing, |el| {
                                let label = if entry.subscribing {
                                    t(lang, "player.channel.subscribing")
                                } else if is_subscribed {
                                    t(lang, "player.channel.subscribed")
                                } else {
                                    t(lang, "player.channel.subscribe")
                                };
                                el.child(button(
                                    SharedString::from(format!("p-{instance_id}-subch")),
                                    label,
                                    if is_subscribed {
                                        ButtonVariant::Default
                                    } else {
                                        ButtonVariant::Primary
                                    },
                                    is_subscribed || entry.subscribing,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.subscribe_card_channel(instance_id, cx);
                                    }),
                                ))
                            })
                            .child(button(
                                SharedString::from(format!("p-{instance_id}-close")),
                                t(lang, "player.close"),
                                ButtonVariant::Danger,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.close_player(instance_id, cx);
                                }),
                            )),
                    ),
            )
            // 自前シークバー
            .child(entry.seek_bar.clone())
            // トランスポート・音量・コマ送り
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-pause")),
                        if st.pause {
                            t(lang, "player.resume")
                        } else {
                            t(lang, "player.pause")
                        },
                        ButtonVariant::Primary,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(
                                instance_id,
                                PlayerAction::Pause { value: pause_next },
                                cx,
                            );
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-fb")),
                        t(lang, "player.frameBack"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(instance_id, PlayerAction::FrameBackStep, cx);
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-ff")),
                        t(lang, "player.frameForward"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(instance_id, PlayerAction::FrameStep, cx);
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-vdown")),
                        format!("{} -10", t(lang, "player.volume")),
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(
                                instance_id,
                                PlayerAction::Volume { value: vol_down },
                                cx,
                            );
                        }),
                    ))
                    .child(
                        div()
                            .px_1p5()
                            .text_xs()
                            .text_color(theme.fg)
                            .child(format!("{vol_pct}%")),
                    )
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-vup")),
                        "+10",
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(
                                instance_id,
                                PlayerAction::Volume { value: vol_up },
                                cx,
                            );
                        }),
                    )),
            )
            .child(speed_row)
            .child(quality_row)
            .child(sub_row)
            // PiP・前面化・スクショ・リンクコピー・概要欄
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-pip")),
                        if st.pip {
                            t(lang, "player.pip.on")
                        } else {
                            t(lang, "player.pip.off")
                        },
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(
                                instance_id,
                                PlayerAction::Pip { enabled: pip_next },
                                cx,
                            );
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-focus")),
                        t(lang, "player.focus"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(instance_id, PlayerAction::FocusWindow, cx);
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-shot")),
                        t(lang, "player.screenshot"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.take_screenshot(instance_id, cx);
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-copy")),
                        t(lang, "player.copyLink"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            let text = link_copy_text(&video_id_copy, &media_title_copy);
                            platform::write_clipboard_text(cx, text);
                            this.push_toast(
                                t(this.lang, "player.copyLink.done").to_string(),
                                ToastKind::Success,
                                cx,
                            );
                        }),
                    ))
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-desc")),
                        if entry.desc_open {
                            t(lang, "player.desc.close")
                        } else {
                            t(lang, "player.desc.open")
                        },
                        if entry.desc_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Default
                        },
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_description(instance_id, cx);
                        }),
                    )),
            )
            .child(coming_soon_row);

        if entry.desc_open {
            card = card.child(self.render_desc_panel(instance_id, entry, cx));
        }

        if entry.related.open {
            let waiting_ids: HashSet<String> =
                self.live_waits.iter().map(|w| w.video_id.clone()).collect();
            let active_trigger = match self.context_menu.target.as_ref().map(|t| &t.trigger) {
                Some(ContextMenuTrigger::ActionButton(k)) => Some(k.as_str()),
                _ => None,
            };
            let selected_row = self.selected_related_row_for_instance(instance_id);
            let source = ContextMenuSource::RelatedPanel { instance_id };

            let e_play = cx.entity().clone();
            let e_block = cx.entity().clone();
            let e_fav = cx.entity().clone();
            let e_pl_menu = cx.entity().clone();
            let e_ctx = cx.entity().clone();
            let e_wl = cx.entity().clone();
            let e_qadd = cx.entity().clone();
            let e_qnext = cx.entity().clone();
            let e_lw = cx.entity().clone();

            card = card.child(render_related_panel(
                instance_id,
                &entry.related,
                &self.image_cache,
                &self.thumbs,
                &waiting_ids,
                active_trigger,
                selected_row,
                metrics,
                theme,
                lang,
                RelatedPanelCallbacks {
                    on_play: Rc::new(move |vid, _, cx| {
                        e_play.update(cx, |this, cx| this.play_related_video(vid, cx));
                    }),
                    on_block: Rc::new(move |ch_id, ch_title, _, cx| {
                        e_block.update(cx, |this, cx| {
                            this.block_related_channel(instance_id, ch_id, ch_title, cx);
                        });
                    }),
                    on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                        e_fav.update(cx, |this, cx| {
                            this.toggle_favorite_for_source(source, video, faved, cx);
                        });
                    }),
                    on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                        e_pl_menu.update(cx, |this, cx| {
                            this.toggle_video_context_menu_from_button(
                                trigger_key,
                                video,
                                (x, y),
                                source,
                                win,
                                cx,
                            );
                        });
                    }),
                    on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                        e_ctx.update(cx, |this, cx| {
                            this.open_video_context_menu(video, x, y, source, win, cx);
                        });
                    }),
                    on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                        e_wl.update(cx, |this, cx| {
                            this.toggle_watch_later_for_source(source, video, wl, cx);
                        });
                    }),
                    on_queue_add: Rc::new(move |video, _, cx| {
                        e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
                    }),
                    on_queue_play_next: Rc::new(move |video, _, cx| {
                        e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
                    }),
                    on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                        e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
                    }),
                },
            ));
        }

        card
    }

    fn render_desc_panel(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut panel = div()
            .p_3()
            .rounded_md()
            .bg(theme.bg_inset)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_1();

        if entry.desc_loading {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.loading").to_string()),
            );
        }

        if let Some(err) = &entry.desc_error {
            return panel.child(div().text_xs().text_color(theme.danger).child(t_fmt(
                lang,
                "player.desc.failed",
                &[("message", err)],
            )));
        }

        let Some(text) = &entry.desc_text else {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        };

        if text.trim().is_empty() {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        }

        for (line_idx, raw_line) in text.split('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                panel = panel.child(div().h(px(6.0)));
                continue;
            }
            let segs = parse_description(line);
            let mut row = div().flex().flex_wrap().items_center().gap_1().text_xs();
            for (seg_idx, seg) in segs.into_iter().enumerate() {
                match seg {
                    DescSegment::Text(s) => {
                        row = row.child(div().text_color(theme.fg).child(s));
                    }
                    DescSegment::Url { text: label, url } => {
                        row = row.child(
                            div()
                                .id((
                                    "ytb-desc-url",
                                    (instance_id as usize) * 10000 + line_idx * 100 + seg_idx,
                                ))
                                .text_color(theme.accent)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.bg_hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(e) = platform::open_url(&url) {
                                        this.push_toast(e, ToastKind::Danger, cx);
                                    }
                                }))
                                .child(label),
                        );
                    }
                    DescSegment::Seek {
                        text: label,
                        seconds,
                    } => {
                        row = row.child(
                            div()
                                .id((
                                    "ytb-desc-seek",
                                    (instance_id as usize) * 10000 + line_idx * 100 + seg_idx,
                                ))
                                .px_1()
                                .rounded_sm()
                                .bg(theme.bg_highlight)
                                .text_color(theme.fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::Seek { seconds },
                                        cx,
                                    );
                                }))
                                .child(label),
                        );
                    }
                }
            }
            panel = panel.child(row);
        }

        panel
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

    fn render_settings_placeholder(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();

        let theme_options = vec![
            SelectOption::new("dark", t(lang, "settings.ui.theme.dark")),
            SelectOption::new("light", t(lang, "settings.ui.theme.light")),
            SelectOption::new("system", t(lang, "settings.ui.theme.system")),
        ];
        let density_options = vec![
            SelectOption::new("comfortable", t(lang, "settings.ui.density.comfortable")),
            SelectOption::new("compact", t(lang, "settings.ui.density.compact")),
        ];
        let lang_options = vec![
            SelectOption::new("ja", t(lang, "settings.ui.language.ja")),
            SelectOption::new("en", t(lang, "settings.ui.language.en")),
        ];

        let entity = cx.entity().clone();
        let entity_density = entity.clone();
        let entity_lang = entity.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap + 4.0))
            .child(
                div()
                    .p(px(metrics.row_pad_y + 4.0))
                    .rounded_md()
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_sm().text_color(theme.fg).child(t_fmt(
                        lang,
                        "nav.comingSoon.title",
                        &[("name", t(lang, "nav.settings"))],
                    )))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(t(lang, "nav.comingSoon.body").to_string()),
                    )
                    .child(select_group(
                        "set-theme",
                        t(lang, "settings.ui.theme"),
                        &theme_options,
                        self.theme_mode.as_str(),
                        theme,
                        move |value, _, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.set_theme_mode(
                                    ThemeMode::from_setting(Some(value.as_ref())),
                                    cx,
                                );
                            });
                        },
                    ))
                    .child(select_group(
                        "set-density",
                        t(lang, "settings.ui.density"),
                        &density_options,
                        self.density.as_str(),
                        theme,
                        move |value, _, _, cx| {
                            entity_density.update(cx, |this, cx| {
                                this.set_density(Density::from_setting(Some(value.as_ref())), cx);
                            });
                        },
                    ))
                    .child(select_group(
                        "set-lang",
                        t(lang, "settings.ui.language"),
                        &lang_options,
                        self.lang.as_str(),
                        theme,
                        move |value, _, _, cx| {
                            entity_lang.update(cx, |this, cx| {
                                this.set_language(Language::from_setting(Some(value.as_ref())), cx);
                            });
                        },
                    )),
            )
            .child(
                div()
                    .p(px(metrics.row_pad_y + 4.0))
                    .rounded_md()
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.fg)
                            .child(t(lang, "setup.title").to_string()),
                    )
                    .child(self.render_deps_list(cx)),
            )
    }

    fn render_coming_soon(&self, tab: NavTab) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let name = t(lang, tab.label_key());
        div()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_sm().text_color(theme.fg).child(t_fmt(
                lang,
                "nav.comingSoon.title",
                &[("name", name)],
            )))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "nav.comingSoon.body").to_string()),
            )
    }

    // =========================================================================
    // 統合 QueuePanel（一時キュー・プレイリストキュー・待機タブ・ブックマークタブ）
    // =========================================================================

    fn render_queue_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let sel_key = self.queue_store.selected_queue_key();
        let side_tab = self.queue_store.panel_side_tab;

        // 上部タブバー（一時キュー・プレイリストキュー群・待機・ブックマーク + 閉じる）
        let mut tabs = div().flex().flex_wrap().items_center().gap_1();

        let temp_active = side_tab.is_none() && sel_key.is_none();
        tabs = tabs.child(
            div()
                .id("qp-tab-temp")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .cursor_pointer()
                .bg(if temp_active {
                    theme.bg_highlight
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if temp_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if temp_active {
                    theme.fg
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.queue_store.panel_selected = None;
                    this.queue_store.panel_side_tab = None;
                    cx.notify();
                }))
                .child(t(lang, "queue.tab.temp").to_string()),
        );

        for (&key, q) in self.queue_store.queues() {
            let Some(pid) = key else { continue };
            let active = side_tab.is_none() && sel_key == key;
            let name = q.playlist_name.clone();
            tabs = tabs.child(
                div()
                    .id(("qp-tab-pl", pid as usize))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_xs()
                    .cursor_pointer()
                    .bg(if active { theme.bg_highlight } else { theme.bg })
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .text_color(if active { theme.fg } else { theme.fg_muted })
                    .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.queue_store.panel_selected = Some(pid);
                        this.queue_store.panel_side_tab = None;
                        cx.notify();
                    }))
                    .child(name),
            );
        }

        let waits_active = side_tab == Some(QueuePanelSideTab::Waits);
        let waits_label = if self.live_waits.is_empty() {
            t(lang, "livewait.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "livewait.tab"), self.live_waits.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-waits")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .cursor_pointer()
                .bg(if waits_active {
                    theme.bg_highlight
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if waits_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if waits_active {
                    theme.fg
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Waits);
                    cx.notify();
                }))
                .child(waits_label),
        );

        let bm_active = side_tab == Some(QueuePanelSideTab::Bookmarks);
        let bm_label = if self.bookmarks.is_empty() {
            t(lang, "bookmark.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "bookmark.tab"), self.bookmarks.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-bookmarks")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .cursor_pointer()
                .bg(if bm_active {
                    theme.bg_highlight
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if bm_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if bm_active { theme.fg } else { theme.fg_muted })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Bookmarks);
                    cx.notify();
                }))
                .child(bm_label),
        );

        let top_bar = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(theme.border)
            .child(tabs)
            .child(button(
                "qp-close",
                "×",
                ButtonVariant::Ghost,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.queue_store.panel_open = false;
                    this.save_playlist_open = false;
                    this.bookmark_editing_id = None;
                    cx.notify();
                }),
            ));

        let panel_body = match side_tab {
            Some(QueuePanelSideTab::Waits) => self.render_queue_waits_body(cx).into_any_element(),
            Some(QueuePanelSideTab::Bookmarks) => {
                self.render_queue_bookmarks_body(cx).into_any_element()
            }
            None => self.render_queue_items_body(sel_key, cx).into_any_element(),
        };

        div()
            .id("ytb-queue-panel")
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .bg(theme.bg_panel)
            .border_l_1()
            .border_color(theme.border)
            .p(px(metrics.row_pad_y + 2.0))
            .flex()
            .flex_col()
            .gap_2()
            .child(top_bar)
            .child(panel_body)
    }

    fn render_queue_items_body(
        &self,
        sel_key: QueueKey,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let sel = self.queue_store.queue_at(sel_key);
        let item_count = sel.map_or(0, |q| q.items.len());
        let is_running = sel.is_some_and(|q| q.instance_id.is_some());
        let starting = self.queue_starting.contains(&sel_key);
        let can_shuffle = sel.is_some_and(|q| q.items.len().saturating_sub(q.index + 1) >= 2);

        let mut controls = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.fg)
                .child(format!("{} ({item_count})", t(lang, "queue.panel.title"))),
        );

        if is_running {
            controls = controls.child(button(
                "qp-stop",
                t(lang, "library.playlist.queueStop"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_stop(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));
        } else {
            controls = controls.child(button(
                "qp-play",
                t(lang, "queue.play"),
                ButtonVariant::Primary,
                item_count == 0 || starting,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.queue_play_start(sel_key, cx);
                }),
            ));
        }

        controls = controls
            .child(button(
                "qp-shuffle",
                t(lang, "queue.shuffle"),
                ButtonVariant::Default,
                !can_shuffle,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_shuffle_rest(sel_key, next_rand_unit);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-save-pl-toggle",
                t(lang, "queue.saveAsPlaylist"),
                ButtonVariant::Default,
                item_count == 0,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.save_playlist_open = !this.save_playlist_open;
                    if this.save_playlist_open {
                        let fh = this.save_playlist_input.read(cx).focus_handle(cx);
                        window.focus(&fh);
                    }
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-clear",
                t(lang, "queue.clear"),
                ButtonVariant::Danger,
                item_count == 0,
                theme,
                cx.listener(move |this, _, _, cx| {
                    // 進行中・待機中の video_meta_lookup 完了による全消去後追加を無効化する
                    this.queue_clear_gen = this.queue_clear_gen.wrapping_add(1);
                    this.queue_add_pending.clear();
                    let fx = this.queue_store.discard_queue(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));

        let mut container = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(controls);

        if self.save_playlist_open && item_count > 0 {
            let name_empty = self.save_playlist_input.read(cx).text().trim().is_empty();
            container = container.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.save_playlist_input.clone()),
                    )
                    .child(button(
                        "qp-save-pl-submit",
                        t(lang, "library.playlist.create"),
                        ButtonVariant::Primary,
                        name_empty || self.save_playlist_busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.submit_save_queue_as_playlist(cx);
                        }),
                    )),
            );
        }

        if let Some(q) = sel.filter(|q| !q.items.is_empty()) {
            let mut list = div()
                .id("qp-items-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1();
            let total = q.items.len();
            for (i, item) in q.items.iter().enumerate() {
                let meta = self.queue_store.meta_of(&item.video_id);
                let is_playing = q.instance_id.is_some() && q.playing_current && i == q.index;
                let row = div()
                    .id(("qp-item", item.uid as usize))
                    .p_1p5()
                    .rounded_sm()
                    .bg(if is_playing {
                        theme.bg_highlight
                    } else {
                        theme.bg
                    })
                    .border_1()
                    .border_color(if is_playing {
                        theme.accent
                    } else {
                        theme.border
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.fg_muted)
                                            .child(format!("{}.", i + 1)),
                                    )
                                    .when(is_playing, |el| {
                                        el.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(theme.accent)
                                                .text_xs()
                                                .text_color(theme.fg_strong)
                                                .child(t(lang, "queue.playingBadge").to_string()),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(theme.fg)
                                            .child(meta.title),
                                    ),
                            )
                            .when_some(meta.channel_title, |el, ch| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .child(ch),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(button(
                                SharedString::from(format!("qp-up-{}", item.uid)),
                                "↑",
                                ButtonVariant::Ghost,
                                i == 0,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    if i > 0 {
                                        let fx = this.queue_store.queue_move(sel_key, i, i - 1);
                                        this.apply_queue_effects(fx, cx);
                                        cx.notify();
                                    }
                                }),
                            ))
                            .child(button(
                                SharedString::from(format!("qp-down-{}", item.uid)),
                                "↓",
                                ButtonVariant::Ghost,
                                i + 1 >= total,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    let fx = this.queue_store.queue_move(sel_key, i, i + 1);
                                    this.apply_queue_effects(fx, cx);
                                    cx.notify();
                                }),
                            ))
                            .child(button(
                                SharedString::from(format!("qp-rm-{}", item.uid)),
                                "×",
                                ButtonVariant::Danger,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    let fx = this.queue_store.queue_remove_at(sel_key, i);
                                    this.apply_queue_effects(fx, cx);
                                    cx.notify();
                                }),
                            )),
                    );
                list = list.child(row);
            }
            container = container.child(list);
        } else {
            container = container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "queue.empty").to_string()),
            );
        }

        container
    }

    fn render_queue_waits_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "livewait.tab"),
                self.live_waits.len()
            )),
        );

        if self.live_waits.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "livewait.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-waits-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();

        for (idx, w) in self.live_waits.iter().enumerate() {
            let vid = w.video_id.clone();
            let start_text = wait_start_display(w.scheduled_start_ms, self.tz_offset_minutes, lang);
            list = list.child(
                div()
                    .id(("qp-wait", idx))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.fg)
                                    .child(w.title.clone()),
                            )
                            .when_some(w.channel_title.clone(), |el, ch| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .child(ch),
                                )
                            })
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.accent)
                                    .child(start_text),
                            ),
                    )
                    .child(button(
                        SharedString::from(format!("qp-wait-rm-{idx}")),
                        "×",
                        ButtonVariant::Danger,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.remove_live_wait(vid.clone(), cx);
                        }),
                    )),
            );
        }
        container = container.child(list);
        container
    }

    fn render_queue_bookmarks_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "bookmark.tab"),
                self.bookmarks.len()
            )),
        );

        if self.bookmarks.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "bookmark.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-bookmarks-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();

        for b in &self.bookmarks {
            let id = b.id;
            let vid = b.video_id.clone();
            let pos_sec = b.position_sec;
            let pos_label = fmt_bookmark_sec_i64(pos_sec);
            let title = bookmark_title(b).to_string();
            let label = b.label.clone();
            let editing = self.bookmark_editing_id == Some(id);

            let mut text_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().truncate().text_xs().text_color(theme.fg).child(title));
            if editing {
                text_col = text_col.child(self.bookmark_label_input.clone());
            } else {
                text_col = text_col.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(label.clone()),
                );
            }

            let mut actions = div().flex().items_center().gap_0p5().flex_shrink_0();
            if editing {
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-save-{id}")),
                    t(lang, "bookmark.labelSave"),
                    ButtonVariant::Primary,
                    self.bookmark_label_saving,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.commit_bookmark_label_edit(cx);
                    }),
                ));
            } else {
                let edit_label = label;
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-edit-{id}")),
                    t(lang, "bookmark.edit"),
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        this.bookmark_editing_id = Some(id);
                        this.bookmark_edit_gen = this.bookmark_edit_gen.wrapping_add(1);
                        let initial = edit_label.clone();
                        this.bookmark_label_input.update(cx, |inp, cx| {
                            inp.set_text(initial, cx);
                        });
                        let fh = this.bookmark_label_input.read(cx).focus_handle(cx);
                        window.focus(&fh);
                        cx.notify();
                    }),
                ));
            }
            actions = actions.child(button(
                SharedString::from(format!("qp-bm-rm-{id}")),
                "×",
                ButtonVariant::Danger,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.remove_bookmark(id, cx);
                }),
            ));

            list = list.child(
                div()
                    .id(("qp-bm", id as usize))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(button(
                        SharedString::from(format!("qp-bm-play-{id}")),
                        pos_label,
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.play_bookmark(vid.clone(), pos_sec, cx);
                        }),
                    ))
                    .child(text_col)
                    .child(actions),
            );
        }

        container = container.child(list);
        container
    }
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let feed_wide = self.active_tab == NavTab::Feed && vp_w >= FEED_NARROW_BREAKPOINT_PX;
        let fixed_scroll = feed_wide || self.active_tab == NavTab::Search;

        let body = match self.active_tab {
            NavTab::Play => self.render_play_tab(cx).into_any_element(),
            NavTab::Feed => self.render_feed_tab(vp_w, vp_h, cx).into_any_element(),
            NavTab::Search => self.render_search_tab(vp_w, cx).into_any_element(),
            NavTab::Settings => self.render_settings_placeholder(cx).into_any_element(),
            other => self.render_coming_soon(other).into_any_element(),
        };

        let toast_dismiss_entity = cx.entity().clone();
        let toast_action_entity = cx.entity().clone();

        let main_scroll = if fixed_scroll {
            div()
                .id("ytb-main-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .p(px(metrics.row_pad_y + 4.0))
                .child(body)
        } else {
            div()
                .id("ytb-main-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(metrics.row_pad_y + 4.0))
                .child(body)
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
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.blur();
                    this.clear_all_text_input_marked_text(cx);
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    window.blur();
                    this.clear_all_text_input_marked_text(cx);
                    this.close_video_context_menu(cx);
                    this.close_feed_dropdown(cx);
                }),
            )
            .child(self.render_nav_bar(cx))
            .child(main_area);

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
                                this.feed.chan_cat_filter = cat;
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
        if let Some(target) = self.context_menu.target.clone() {
            let playlists = self.playlists_for_context_menu_source(target.source);
            let input_non_empty = !self.context_menu.input.read(cx).text().trim().is_empty();
            let e_select = cx.entity().clone();
            let e_create = cx.entity().clone();
            root = root.child(render_video_context_menu(
                &target,
                &playlists,
                self.context_menu.input.clone(),
                input_non_empty,
                self.context_menu.submitting,
                vp_w,
                vp_h,
                theme,
                lang,
                VideoContextMenuCallbacks {
                    on_select_playlist: Box::new(move |pl_id, pl_name, win, cx| {
                        e_select.update(cx, |this, cx| {
                            if this
                                .context_menu
                                .input
                                .read(cx)
                                .focus_handle(cx)
                                .is_focused(win)
                            {
                                win.blur();
                                this.context_menu
                                    .input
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

        root = root.child(toast_stack(
            self.toasts.items(),
            theme,
            move |id, _, _, cx| {
                toast_dismiss_entity.update(cx, |this, cx| {
                    if this.toasts.dismiss(id) {
                        cx.notify();
                    }
                });
            },
            move |id, act, _, _, cx| {
                toast_action_entity.update(cx, |this, cx| {
                    this.handle_toast_action(id, act, cx);
                });
            },
        ));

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
                .child(div().flex().justify_end().pt_2().child(button(
                    "setup-wizard-ok",
                    t(lang, "setup.ok"),
                    ButtonVariant::Primary,
                    false,
                    theme,
                    cx.listener(|this, _, window, cx| {
                        this.dismiss_setup_wizard(window, cx);
                    }),
                )))
                .into_any_element();
            root = root.child(modal_overlay(
                &self.setup_focus,
                t(lang, "setup.title"),
                t(lang, "common.close"),
                wizard_body,
                theme,
                cx.listener(|this, _: &DismissModal, window, cx| {
                    this.dismiss_setup_wizard(window, cx);
                }),
                cx.listener(|this, _, window, cx| {
                    this.dismiss_setup_wizard(window, cx);
                }),
            ));
        }

        root
    }
}
