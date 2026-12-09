//! `ytb-gpui`: GPUI ネイティブシェル・最小自社 UI 基盤・Windows OS 連携代替。

mod adapters;
pub mod components;
pub mod i18n;
pub mod image_cache;
pub mod logic;
pub mod nav_icons;
pub mod pages;
pub mod platform;
mod shell;
pub mod theme;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    px, size, AnyWindowHandle, AppContext, Application, Bounds, SharedString, TitlebarOptions,
    WindowBounds, WindowOptions,
};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};
use ytb_core::{
    chat, db, deep_link, feed, filter, innertube, livewait, metaresolve, mpv, native_host, ports,
    util, workflow, yt, ytapi,
};

use crate::adapters::{GpuiEventSink, GpuiMonitorProvider, GpuiPopupWindow, WinNotifier};
use crate::i18n::{Language, SETTING_UI_LANGUAGE};
use crate::image_cache::{ImageCache, ImageCacheConfig};
use crate::platform::single_instance::{
    acquire_or_forward, bring_current_process_window_to_front, clear_main_window_hwnd,
    find_current_process_first_window, register_main_window_hwnd, run_pipe_server,
    SingleInstanceOutcome, DEFAULT_MUTEX_NAME, DEFAULT_PIPE_NAME,
};
use crate::shell::{ShellInit, ShellView};
use crate::theme::{
    Density, ThemeMode, UiFontFamily, MIN_WINDOW_HEIGHT_PX, MIN_WINDOW_WIDTH_PX,
    SETTING_UI_DENSITY, SETTING_UI_FONT_FAMILY, SETTING_UI_THEME,
};

/// stderr と日次ローリングファイルへ tracing を初期化する。
fn init_tracing(log_dir: Option<PathBuf>) -> Option<WorkerGuard> {
    let file = log_dir.and_then(|dir| {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("ログディレクトリを作成できません: {e}。stderr のみに出力します");
            return None;
        }
        match RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("yt-browser.log")
            .build(&dir)
        {
            Ok(appender) => {
                let (writer, guard) = tracing_appender::non_blocking(appender);
                Some((writer, guard))
            }
            Err(e) => {
                eprintln!("ログファイル出力を初期化できません: {e}。stderr のみに出力します");
                None
            }
        }
    });

    let (file_layer, guard) = match file {
        Some((w, g)) => (Some(fmt::layer().with_writer(w).with_ansi(false)), Some(g)),
        None => (None, None),
    };

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if cfg!(debug_assertions) {
            "debug"
        } else {
            "info"
        })
    });
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(file_layer)
        .try_init();
    guard
}

/// ホスト OS 統合機能（単一インスタンス制御・Native Messaging 登録・deep-link 登録・Native Messaging IPC）の有効化方針。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostIntegrationPolicy {
    acquire_single_instance: bool,
    register_native_host: bool,
    register_deep_link: bool,
    start_native_ipc: bool,
}

/// `isolated_perf` および `YB_DATA_DIR`（`custom_data_dir`）時は本番レジストリ上書きや
/// 単一インスタンス Mutex・固定 Named Pipe 競合を防ぐため既定でホスト OS 統合を抑止する。
fn resolve_host_integration_policy(
    paths: &platform::paths::AppPaths,
    no_nm_env: bool,
    no_dl_env: bool,
) -> HostIntegrationPolicy {
    if paths.isolated_perf || paths.custom_data_dir {
        return HostIntegrationPolicy {
            acquire_single_instance: false,
            register_native_host: false,
            register_deep_link: false,
            start_native_ipc: false,
        };
    }
    HostIntegrationPolicy {
        acquire_single_instance: true,
        register_native_host: !no_nm_env,
        register_deep_link: !no_dl_env,
        start_native_ipc: true,
    }
}

/// `wheel.lua` を埋め込み内容と同期する（既存一致時は書き込みスキップ）。
fn sync_wheel_lua(path: &Path) -> Option<PathBuf> {
    if let Ok(existing) = std::fs::read(path) {
        if existing == mpv::WHEEL_LUA.as_bytes() {
            return Some(path.to_path_buf());
        }
    }
    let write_res = path
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| std::fs::write(path, mpv::WHEEL_LUA));
    match write_res {
        Ok(()) => Some(path.to_path_buf()),
        Err(e) => {
            tracing::warn!(error = %e, "wheel.lua の書き出しに失敗");
            None
        }
    }
}

/// GPUI ネイティブアプリケーションのエントリポイント。
pub fn run() {
    util::perf::mark_process_start();
    let setup_start_ms = util::perf::elapsed_ms();

    let paths = match platform::paths::resolve_app_paths() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("データパスの解決に失敗しました: {e}");
            return;
        }
    };

    let argv: Vec<String> = std::env::args().collect();

    let host_policy = resolve_host_integration_policy(
        &paths,
        std::env::var_os("YB_DEV_NO_NM").is_some_and(|v| v == "1"),
        std::env::var_os("YB_DEV_NO_DEEP_LINK").is_some_and(|v| v == "1"),
    );

    // `isolated_perf` / `YB_DATA_DIR` 時は本番インスタンスとの競合を防ぐため single-instance を抑止する
    let single_instance_guard = if !host_policy.acquire_single_instance {
        None
    } else {
        match acquire_or_forward(DEFAULT_MUTEX_NAME, DEFAULT_PIPE_NAME, &argv) {
            Ok(SingleInstanceOutcome::Primary(guard)) => Some(guard),
            Ok(SingleInstanceOutcome::SecondaryForwarded) => return,
            Err(e) => {
                eprintln!("単一インスタンス初期化に失敗（続行）: {e}");
                None
            }
        }
    };

    if let Err(e) = std::fs::create_dir_all(&paths.data_dir) {
        eprintln!("データディレクトリを作成できません: {e}");
        return;
    }
    if let Err(e) = std::fs::create_dir_all(&paths.socket_dir) {
        eprintln!("ソケットディレクトリを作成できません: {e}");
        return;
    }

    let _log_guard = init_tracing(Some(paths.log_dir.clone()));
    util::perf::log_startup_phase("setup_start", setup_start_ms, None);

    let db = match db::Db::connect(&paths.data_dir.join("yt-browser.db")) {
        Ok(db) => db,
        Err(e) => {
            tracing::error!(error = %e, "DB 接続に失敗");
            return;
        }
    };
    util::perf::log_startup_phase("db_ready", util::perf::elapsed_ms(), None);
    tracing::info!(path = %paths.data_dir.display(), "DB 接続を確立");

    // 起動時 UI 設定の先読み（ui.theme / ui.density / ui.font_family / ui.language）
    let initial_theme =
        ThemeMode::from_setting(db.setting_get(SETTING_UI_THEME).ok().flatten().as_deref());
    let initial_density =
        Density::from_setting(db.setting_get(SETTING_UI_DENSITY).ok().flatten().as_deref());
    let initial_ui_font = UiFontFamily::from_setting(
        db.setting_get(SETTING_UI_FONT_FAMILY)
            .ok()
            .flatten()
            .as_deref(),
    );
    let initial_lang = Language::from_setting(
        db.setting_get(SETTING_UI_LANGUAGE)
            .ok()
            .flatten()
            .as_deref(),
    );

    // マルチスレッド Tokio ランタイムを構築し、ytb-core のバックグラウンド処理を集約する
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("ytb-gpui-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "Tokio ランタイムの構築に失敗");
            return;
        }
    };
    let rt_handle = rt.handle().clone();

    let http_clients = match util::http::HttpClients::new() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "HTTP クライアントの初期化に失敗");
            return;
        }
    };

    let image_cache = ImageCache::new(
        http_clients.no_redirect.clone(),
        ImageCacheConfig {
            max_bytes: 64 * 1024 * 1024,
            max_items: 256,
            ..ImageCacheConfig::default()
        },
    );

    let event_sink_concrete = Arc::new(GpuiEventSink::new());
    event_sink_concrete.set_wake_handler(Arc::new(bring_current_process_window_to_front));
    // バックグラウンドタスク・IPC・deep_link::handle_argv・M4 起動前に購読を開始し、
    // ShellView 初期化前に発火するイベントの取りこぼしを防ぐ
    let event_rx = event_sink_concrete.subscribe();
    let event_sink: Arc<dyn ports::EventSink> = event_sink_concrete.clone();
    let notifier: Arc<dyn ports::NotifierPort> = Arc::new(WinNotifier::new(paths.isolated_perf));
    let popup_window_concrete = Arc::new(GpuiPopupWindow::new());
    let popup_window: Arc<dyn ports::PopupWindowPort> = popup_window_concrete.clone();
    let popup_registry: Arc<dyn shell::PopupWindowRegistry> = popup_window_concrete.clone();
    let subscribe_events: shell::EventSubscribeFn = {
        let sink = Arc::clone(&event_sink_concrete);
        Arc::new(move || sink.subscribe())
    };
    let monitor_provider: Arc<dyn ports::MonitorProvider> = Arc::new(GpuiMonitorProvider::new());

    let innertube = Arc::new(innertube::InnerTube::with_client(
        http_clients.standard.clone(),
    ));
    let ytdlp_resource_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let ytdlp_resolver = yt::YtDlpResolver::new(ytdlp_resource_dir);
    let ytapi_initial_key = db
        .setting_get(ytapi::SETTING_YOUTUBE_API_KEY)
        .ok()
        .flatten();
    let ytapi = Arc::new(ytapi::YtApi::with_client(
        ytapi_initial_key,
        http_clients.standard.clone(),
    ));
    let wheel_script = sync_wheel_lua(&paths.data_dir.join("mpv").join("wheel.lua"));

    let popup_close_hook: mpv::VideoEndHook = {
        let hook_popup = Arc::clone(&popup_window);
        let hook_db = db.clone();
        Arc::new(
            move |video_id, player_closed, video_changed, has_other_player| {
                chat::popup::handle_player_video_end(
                    hook_popup.as_ref(),
                    &hook_db,
                    video_id,
                    player_closed,
                    video_changed,
                    has_other_player,
                );
            },
        )
    };
    let video_start_hook: mpv::VideoStartHook = {
        let hook_db = db.clone();
        let hook_ytapi = Arc::clone(&ytapi);
        let hook_innertube = Arc::clone(&innertube);
        let hook_resolver = ytdlp_resolver.clone();
        let hook_rt = rt_handle.clone();
        let in_flight = util::InFlightSet::new();
        Arc::new(move |video_id| {
            let Some(guard) = in_flight.try_acquire(video_id) else {
                return;
            };
            let vid = video_id.to_string();
            let db = hook_db.clone();
            let ytapi = Arc::clone(&hook_ytapi);
            let innertube = Arc::clone(&hook_innertube);
            let resolver = hook_resolver.clone();
            hook_rt.spawn(async move {
                let _guard = guard;
                workflow::channel::backfill_history_channel_if_missing(
                    &vid, &db, &ytapi, &innertube, &resolver,
                )
                .await;
            });
        })
    };

    let players = Arc::new(mpv::PlayerManager::new(
        Arc::clone(&event_sink),
        Arc::clone(&monitor_provider),
        db.clone(),
        paths.socket_dir.clone(),
        ytdlp_resolver.clone(),
        wheel_script,
        Some(paths.log_dir.clone()),
        http_clients.standard.clone(),
        popup_close_hook,
        video_start_hook,
    ));

    let ng = Arc::new(filter::NgMatcher::new(db.clone(), Arc::clone(&event_sink)));
    if let Err(e) = ng.refresh() {
        tracing::warn!(error = %e, "NG フィルタの初期読み込みに失敗");
    }

    let chat_poller = Arc::new(chat::ChatPoller::new(
        Arc::clone(&event_sink),
        db.clone(),
        Arc::clone(&players),
        Arc::clone(&popup_window),
        Arc::clone(&innertube),
        Arc::clone(&ng),
    ));

    let shutdown = util::ShutdownToken::new();

    let meta_resolver = metaresolve::MetaResolver::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&ytapi),
        Arc::clone(&innertube),
        http_clients.no_redirect.clone(),
    );
    let meta_wake_hook: feed::MetaWakeHook = {
        let resolver = Arc::clone(&meta_resolver);
        Arc::new(move || resolver.wake_now())
    };
    let feed_poller = feed::FeedPoller::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&notifier),
        meta_wake_hook,
        http_clients.clone(),
    );
    let live_wait = livewait::LiveWaitPoller::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&players),
        Arc::clone(&ytapi),
        Arc::clone(&innertube),
    );

    // バックグラウンドポーラー起動（空 DB / 待機時はアイドル起床 0 回/分）
    rt_handle.spawn(feed_poller.clone().run(shutdown.clone()));
    rt_handle.spawn(Arc::clone(&meta_resolver).run(shutdown.clone()));
    rt_handle.spawn(Arc::clone(&live_wait).run(shutdown.clone()));

    let pending_urls = Arc::new(deep_link::PendingOpenUrls::new());

    if !paths.isolated_perf {
        // 単一インスタンス Named Pipe サーバ（現ユーザー SID 限定 ACL）
        if let Some(ref guard) = single_instance_guard {
            let pipe_name = guard.pipe_name().to_string();
            let pipe_pending = Arc::clone(&pending_urls);
            let pipe_events = Arc::clone(&event_sink);
            rt_handle.spawn(run_pipe_server(
                pipe_name,
                shutdown.clone(),
                Arc::new(move |received_argv| {
                    deep_link::handle_argv(&pipe_pending, pipe_events.as_ref(), &received_argv);
                }),
            ));
        }

        // Native Messaging ローカル IPC リスナ（YB_DATA_DIR 時は本番拡張 IPC と競合しないよう抑止）
        if host_policy.start_native_ipc {
            let spawner_handle = rt_handle.clone();
            let spawner: native_host::IpcSpawner = Arc::new(move |fut| {
                spawner_handle.spawn(fut);
            });
            let ipc_pending = Arc::clone(&pending_urls);
            let ipc_events = Arc::clone(&event_sink);
            let on_url: native_host::IpcUrlHandler = Arc::new(move |url| {
                deep_link::handle_open_url(&ipc_pending, ipc_events.as_ref(), &url);
            });
            native_host::start_ipc_listener(&paths.data_dir, spawner, on_url);
        } else {
            tracing::info!(
                "YB_DATA_DIR 分離モードのため単一インスタンス・Native Messaging IPC・レジストリ登録を抑止"
            );
        }

        // 起動時同期 I/O（Native Messaging 登録・deep-link 登録・履歴剪定・自動既読）を退避
        let nm_config_dir = paths.config_dir.clone();
        let bg_data_dir = paths.data_dir.clone();
        let bg_db = db.clone();
        let bg_poller = feed_poller.clone();
        rt_handle.spawn_blocking(move || {
            if host_policy.register_native_host {
                native_host::register(nm_config_dir, &bg_data_dir);
            }
            if host_policy.register_deep_link {
                if let Ok(exe) = std::env::current_exe() {
                    if let Err(e) = platform::deep_link::register_url_scheme_idempotent(&exe) {
                        tracing::warn!(error = %e, "yt-browser:// URL スキームの登録に失敗");
                    }
                }
            }
            if let Err(e) = bg_db.history_prune() {
                tracing::warn!(error = %e, "起動時の履歴剪定に失敗");
            }
            bg_poller.apply_auto_read();
        });
    } else {
        tracing::info!(
            "isolated_perf のため single-instance / IPC / Native Messaging / deep-link 登録を抑止"
        );
    }

    // cold start の argv deep link を取り込む
    deep_link::handle_argv(&pending_urls, event_sink.as_ref(), &argv);

    // M4 計測フック: isolated_perf かつ YB_PERF_M4_VIDEO_ID 指定時に自動再生を開始する
    if paths.isolated_perf {
        if let Some(vid) = std::env::var("YB_PERF_M4_VIDEO_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            let m4_players = Arc::clone(&players);
            rt_handle.spawn(async move {
                if let Err(e) = m4_players.play(&vid, 0.0, None, false).await {
                    tracing::warn!(video_id = %vid, error = %e, "M4 ベンチ再生開始に失敗");
                    util::perf::log_startup_phase("m4_error", util::perf::elapsed_ms(), None);
                }
            });
        }
    }

    util::perf::log_startup_phase("setup_done", util::perf::elapsed_ms(), None);

    // GPUI メインループ起動
    let shell_init = ShellInit {
        db: db.clone(),
        paths: paths.clone(),
        rt_handle: rt_handle.clone(),
        http_clients: http_clients.clone(),
        players: Arc::clone(&players),
        chat_poller: Arc::clone(&chat_poller),
        popup_registry,
        subscribe_events,
        ytdlp_resolver,
        ytapi,
        innertube,
        ng,
        feed_poller,
        meta_resolver,
        live_wait,
        event_sink: Arc::clone(&event_sink),
        event_rx,
        pending_urls,
        notifier,
        monitor_provider,
        image_cache,
        initial_theme,
        initial_density,
        initial_ui_font,
        initial_lang,
    };

    let init_slot = std::sync::Mutex::new(Some(shell_init));
    Application::new()
        .with_assets(nav_icons::NavIconAssets)
        .run(move |cx| {
            components::bind_keys(cx);
            let main_window_handle: Rc<Cell<Option<AnyWindowHandle>>> = Rc::new(Cell::new(None));
            let closing_children: Rc<Cell<bool>> = Rc::new(Cell::new(false));
            let main_for_close = Rc::clone(&main_window_handle);
            let closing_for_close = Rc::clone(&closing_children);
            cx.on_window_closed(move |cx| {
                // メインウィンドウ閉鎖時は開いている全チャットポップアップを確実に閉鎖し、
                // 最終 geometry を確定保存してからアプリを終了する
                if let Some(main_h) = main_for_close.get() {
                    if !cx.windows().contains(&main_h) && !closing_for_close.get() {
                        closing_for_close.set(true);
                        for h in cx.windows() {
                            if let Some(popup_h) = h.downcast::<pages::chat_popup::ChatPopupView>()
                            {
                                let _ = popup_h.update(cx, |view, window, _cx| {
                                    view.finalize_cleanup_with_bounds(window);
                                    window.remove_window();
                                });
                            } else {
                                let _ = h.update(cx, |_, window, _| {
                                    window.remove_window();
                                });
                            }
                        }
                    }
                }
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(960.0), px(640.0)), cx);
            let init = init_slot.lock().ok().and_then(|mut s| s.take());
            if let Some(init) = init {
                const MAIN_WINDOW_TITLE: &str = "yt-browser";
                if let Ok(handle) = cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        titlebar: Some(TitlebarOptions {
                            title: Some(SharedString::from(MAIN_WINDOW_TITLE)),
                            appears_transparent: false,
                            ..Default::default()
                        }),
                        window_min_size: Some(size(
                            px(MIN_WINDOW_WIDTH_PX),
                            px(MIN_WINDOW_HEIGHT_PX),
                        )),
                        ..Default::default()
                    },
                    move |window, cx| cx.new(|cx| ShellView::new(init, window, cx)),
                ) {
                    main_window_handle.set(Some(handle.into()));
                    if let Some(hwnd) =
                        platform::find_current_process_window_by_title(MAIN_WINDOW_TITLE)
                            .or_else(find_current_process_first_window)
                    {
                        register_main_window_hwnd(hwnd);
                        platform::apply_app_icon_to_hwnd(hwnd);
                    }
                }
            }
            cx.activate(true);
        });

    // ---- 終了時クリーンアップ ----
    clear_main_window_hwnd();
    shutdown.cancel();
    platform::notification::shutdown_notification_worker(Duration::from_secs(2));
    popup_window_concrete.close_all_popups();
    rt.block_on(players.close_all());
    chat_poller.stop_all();
    if host_policy.start_native_ipc {
        native_host::cleanup_ipc_endpoint(&paths.data_dir);
    }
    db.wait_lock_release_briefly(Duration::from_millis(200));
    db.try_optimize_on_exit();
    rt.shutdown_timeout(Duration::from_secs(2));
    drop(single_instance_guard);
    match platform::spawn_pending_installer_if_requested() {
        Ok(true) => {}
        Ok(false) => {
            if let Err(e) = platform::spawn_pending_restart_if_requested() {
                tracing::error!(error = %e, "再起動プロセスの起動に失敗");
                eprintln!("再起動プロセスの起動に失敗しました: {e}");
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "更新インストーラの起動に失敗");
            eprintln!("更新インストーラの起動に失敗しました: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_paths(isolated_perf: bool, custom_data_dir: bool) -> platform::paths::AppPaths {
        platform::paths::AppPaths {
            data_dir: PathBuf::from(r"C:\tmp\ytb"),
            log_dir: PathBuf::from(r"C:\tmp\ytb\logs"),
            config_dir: Some(PathBuf::from(r"C:\Users\dev\AppData\Roaming")),
            socket_dir: PathBuf::from(r"C:\tmp\ytb\run"),
            isolated_perf,
            custom_data_dir,
        }
    }

    /// LI-01: `custom_data_dir` / `isolated_perf` 時は単一インスタンスを含むホスト OS 統合を抑止する。
    #[test]
    fn host_integration_policy_suppresses_on_custom_data_dir_and_isolated_perf() {
        let normal = resolve_host_integration_policy(&sample_paths(false, false), false, false);
        assert!(normal.acquire_single_instance);
        assert!(normal.register_native_host);
        assert!(normal.register_deep_link);
        assert!(normal.start_native_ipc);

        let env_suppressed =
            resolve_host_integration_policy(&sample_paths(false, false), true, true);
        assert!(env_suppressed.acquire_single_instance);
        assert!(!env_suppressed.register_native_host);
        assert!(!env_suppressed.register_deep_link);
        assert!(env_suppressed.start_native_ipc);

        let custom = resolve_host_integration_policy(&sample_paths(false, true), false, false);
        assert!(!custom.acquire_single_instance);
        assert!(!custom.register_native_host);
        assert!(!custom.register_deep_link);
        assert!(!custom.start_native_ipc);

        let perf = resolve_host_integration_policy(&sample_paths(true, false), false, false);
        assert!(!perf.acquire_single_instance);
        assert!(!perf.register_native_host);
        assert!(!perf.register_deep_link);
        assert!(!perf.start_native_ipc);
    }
}
