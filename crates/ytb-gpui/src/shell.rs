//! Phase 4-3a 共通シェル・`SetupWizard`・再生画面 `/`・プレイヤーカード本体。
//!
//! - 最小幅 600px で 1 行に収まるナビ 6 項目（再生・フィード・検索・ライブラリ・設定・キュー）
//! - 初回セットアップ `SetupWizard`（`setup.deps_shown` + `deps_status` + 「はじめる」保存）
//! - 通知トースト（自動消去・手動 `×`・アクションボタン）＋原因別 7 カテゴリ再生エラー通知（12 秒）
//! - deep link（`PendingOpenUrls::drain()` + `app://open_url`、`seq` 重複排除、動画再生・プレイリスト取込）
//! - 再生画面 `/`（URL/ID 入力、150ms デバウンス＋世代管理レジュームヒント、`pip.default` 追従、`db_status`、`ytdlp_status`/`ytdlp_update`）
//! - プレイヤーカード本体（`player_list` 同期、再生/停止/終了、音量/速度、1 コマ進み/戻り、自前 `SeekBar`＋SponsorBlock、画質/字幕、PiP 切替＋`PiP を整列`＋前面化、スクショ、リンクコピー、チャンネル購読、`DescPanel`）

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, Context, Entity, FocusHandle, IntoElement, Render, SharedString, Window,
};
use serde::Deserialize;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::broadcast;
use ytb_core::db::Db;
use ytb_core::deep_link::{OpenUrlItem, PendingOpenUrls};
use ytb_core::deps::{collect_deps_status, setup_deps_shown_enabled, SETTING_SETUP_DEPS_SHOWN};
use ytb_core::feed::FeedPoller;
use ytb_core::innertube::InnerTube;
use ytb_core::metaresolve::MetaResolver;
use ytb_core::model::{
    normalize_video_id, DepStatus, FeedNewItems, PlayStatus, PlayerAction, PlayerEnded,
    PlayerState, PlayingChannel, SettingChanged, WatchHistory, YtDlpStatus,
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
use crate::components::seek_bar::{SeekBar, SeekBarEvent};
use crate::components::select::{select_group, SelectOption};
use crate::components::text_input::{TextInput, TextInputEvent};
use crate::components::toast::{toast_stack, ToastAction, ToastKind, ToastQueue};
use crate::i18n::{t, t_fmt, Language, SETTING_UI_LANGUAGE};
use crate::image_cache::ImageCache;
use crate::logic::deeplink::{parse_open_url, parse_time_param_from_str, OpenTarget, SeqDeduper};
use crate::logic::desc::{parse_description, DescSegment};
use crate::logic::format::{
    fmt_duration, link_copy_text, quality_label, sanitize_media_title, sub_track_label,
    QUALITY_PRESETS, SPEED_PRESETS,
};
use crate::logic::pip_tile::{pip_tile_geometry, pip_tile_grid, pip_tile_monitor};
use crate::logic::playback_error::{
    resolve_playback_error_notice, PlaybackErrorActionKind, PLAYBACK_ERROR_TOAST_DURATION,
};
use crate::logic::seek::SponsorSegment;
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
    Queue,
}

impl NavTab {
    const ALL: [NavTab; 6] = [
        NavTab::Play,
        NavTab::Feed,
        NavTab::Search,
        NavTab::Library,
        NavTab::Settings,
        NavTab::Queue,
    ];

    fn label_key(self) -> &'static str {
        match self {
            NavTab::Play => "nav.play",
            NavTab::Feed => "nav.feed",
            NavTab::Search => "nav.search",
            NavTab::Library => "nav.library",
            NavTab::Settings => "nav.settings",
            NavTab::Queue => "nav.queue",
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
    pub feed_poller: Arc<FeedPoller>,
    pub meta_resolver: Arc<MetaResolver>,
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
}

pub struct ShellView {
    db: Db,
    paths: AppPaths,
    rt_handle: TokioHandle,
    players: Arc<PlayerManager>,
    ytdlp_resolver: YtDlpResolver,
    ytapi: Arc<YtApi>,
    innertube: Arc<InnerTube>,
    feed_poller: Arc<FeedPoller>,
    meta_resolver: Arc<MetaResolver>,
    event_sink: Arc<dyn EventSink>,
    _notifier: Arc<dyn NotifierPort>,
    monitor_provider: Arc<dyn MonitorProvider>,
    _image_cache: ImageCache,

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

    // deep link 重複排除
    deeplink_dedup: SeqDeduper,

    // 通知トースト
    toasts: ToastQueue,
}

impl ShellView {
    pub fn new(init: ShellInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::from_mode(init.initial_theme);
        let placeholder = t(init.initial_lang, "play.input.placeholder");
        let play_input = cx.new(|cx| TextInput::new(cx, placeholder, theme));

        cx.subscribe(
            &play_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(_) => {
                    this.schedule_resume_hint(cx);
                }
                TextInputEvent::Submit(_) => {
                    this.trigger_play_from_input(false, None, cx);
                }
            },
        )
        .detach();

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
            feed_poller: init.feed_poller,
            meta_resolver: init.meta_resolver,
            event_sink: init.event_sink,
            _notifier: init.notifier,
            monitor_provider: init.monitor_provider,
            _image_cache: init.image_cache,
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
            toasts: ToastQueue::new(5),
        };

        for state in initial_players {
            view.upsert_player_state(state, cx);
        }

        for item in drained_urls {
            view.handle_open_url_item(item, cx);
        }

        // 起動直後に yt-dlp 状態（および必要なら SetupWizard 用の依存一覧と初期フォーカス）を設定する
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
                        for state in live {
                            view.upsert_player_state(state, cx);
                        }
                        view.refresh_resume_hint_now(cx);
                        cx.notify();
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        })
        .detach();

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
                    if ev.closed {
                        self.cards.remove(&ev.instance_id);
                        self.sponsor_segments.remove(&ev.instance_id);
                    }
                    self.refresh_resume_hint_now(cx);
                    cx.notify();
                }
            }
            "player://closed" => {
                if let Ok(ev) = serde_json::from_value::<PlayerIdEvent>(payload) {
                    self.cards.remove(&ev.instance_id);
                    self.sponsor_segments.remove(&ev.instance_id);
                    self.refresh_resume_hint_now(cx);
                    cx.notify();
                }
            }
            "player://restarted" => {
                if let Ok(ev) = serde_json::from_value::<PlayerIdEvent>(payload) {
                    let id_str = ev.instance_id.to_string();
                    self.push_toast(
                        t_fmt(self.lang, "player.restarted", &[("id", &id_str)]),
                        ToastKind::Warn,
                        cx,
                    );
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
                self.active_tab = NavTab::Play;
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
            Some(OpenTarget::Queue { .. }) | Some(OpenTarget::PlaylistAdd { .. }) => {
                self.push_toast(
                    t(self.lang, "deeplink.deferred").to_string(),
                    ToastKind::Info,
                    cx,
                );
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
                self.active_tab = NavTab::Settings;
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
        }
        cx.notify();
    }

    // =========================================================================
    // SetupWizard & 依存検出 / yt-dlp
    // =========================================================================

    fn dismiss_setup_wizard(&mut self, cx: &mut Context<Self>) {
        self.setup_open = false;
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
            cx.subscribe(&seek_bar, move |this, _, event: &SeekBarEvent, cx| {
                let SeekBarEvent::Seek(seconds) = *event;
                this.send_player_action(instance_id, PlayerAction::Seek { seconds }, cx);
            })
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
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel(
                        &input, None, &db, &poller, &ytapi, &resolver,
                    )
                    .await?;
                    if sub.touched_count > 0 {
                        if let Ok(val) = serde_json::to_value(FeedNewItems {
                            count: sub.touched_count,
                        }) {
                            event_sink.emit_json("feed://new_items", val);
                        }
                    }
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
                    for card in view.cards.values_mut() {
                        if let Some(c) = card.channel.as_mut() {
                            if c.input.as_deref() == Some(ch.channel_id.as_str())
                                || c.input.as_deref() == Some(raw_input.as_str())
                            {
                                c.input = Some(ch.channel_id.clone());
                                if c.title.is_none() {
                                    c.title = Some(ch.title.clone());
                                }
                                c.subscribed = true;
                            }
                        }
                    }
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
                        this.active_tab = tab;
                        if tab == NavTab::Settings && this.deps_list.is_empty() {
                            this.refresh_deps_status(cx);
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }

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

        action_row = action_row.child(button(
            "play-btn-force-mode",
            force_btn_label,
            ButtonVariant::Ghost,
            false,
            theme,
            cx.listener(move |this, _, _, cx| {
                this.trigger_play_from_input(false, Some(force_pip_value), cx);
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

        // 後続フェーズ（4-3b / 4-3c / 4-7）の準備中ボタン
        let coming_soon_row = div().flex().flex_wrap().items_center().gap_1().children(
            [
                ("queue", "player.comingSoon.queue"),
                ("loop", "player.comingSoon.loop"),
                ("ab", "player.comingSoon.ab"),
                ("bookmark", "player.comingSoon.bookmark"),
                ("related", "player.comingSoon.related"),
                ("chat", "player.comingSoon.chat"),
            ]
            .into_iter()
            .map(|(tag, key)| {
                button(
                    SharedString::from(format!("p-{instance_id}-soon-{tag}")),
                    t(lang, key),
                    ButtonVariant::Ghost,
                    true,
                    theme,
                    |_, _, _| {},
                )
            }),
        );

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
}

impl Render for ShellView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            ytb_core::util::perf::log_startup_phase(
                "first_frame",
                ytb_core::util::perf::elapsed_ms(),
                None,
            );
        }

        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();

        let body = match self.active_tab {
            NavTab::Play => self.render_play_tab(cx).into_any_element(),
            NavTab::Settings => self.render_settings_placeholder(cx).into_any_element(),
            other => self.render_coming_soon(other).into_any_element(),
        };

        let toast_dismiss_entity = cx.entity().clone();
        let toast_action_entity = cx.entity().clone();

        let mut root = div()
            .relative()
            .size_full()
            .bg(theme.bg)
            .text_color(theme.fg)
            .flex()
            .flex_col()
            .child(self.render_nav_bar(cx))
            .child(
                div()
                    .id("ytb-main-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(metrics.row_pad_y + 4.0))
                    .child(body),
            )
            .child(toast_stack(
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
                    cx.listener(|this, _, _, cx| {
                        this.dismiss_setup_wizard(cx);
                    }),
                )))
                .into_any_element();
            root = root.child(modal_overlay(
                &self.setup_focus,
                t(lang, "setup.title"),
                t(lang, "common.close"),
                wizard_body,
                theme,
                cx.listener(|this, _: &DismissModal, _, cx| {
                    this.dismiss_setup_wizard(cx);
                }),
                cx.listener(|this, _, _, cx| {
                    this.dismiss_setup_wizard(cx);
                }),
            ));
        }

        root
    }
}
