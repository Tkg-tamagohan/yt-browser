//! yt-browser アプリケーション本体（設計書 §1.1）。
//! WebView スレッドは UI 描画と入力だけを持ち、重い処理は Tokio ワーカー側へ置く。

mod adapters;
mod commands;
mod error;
mod ui;
mod util;

pub use ytb_core::native_host;
use ytb_core::{
    chat, db, deep_link, feed, filter, innertube, livewait, metaresolve, mpv, ports, yt, ytapi,
};

use std::path::PathBuf;

use tauri::Manager;
use tauri_plugin_deep_link::DeepLinkExt;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// 設計書 §9.3: stderr と日次ローリングファイルの双方へ出力する。
/// Windows リリース（GUI サブシステム）ではコンソールが無いため、ファイル出力が必須になる。
/// ただしログ保存先の障害でアプリ自体を起動不能にはしない。
/// ファイル出力の初期化に失敗した場合は stderr のみにフォールバックする。
/// 返す WorkerGuard はアプリ終了まで保持すること。drop するとファイルへ残ログが届かない。
fn init_tracing(log_dir: Option<PathBuf>) -> Option<WorkerGuard> {
    // build() は当日のログファイルを append で実際に開くため、
    // ディレクトリ作成可否だけではなく実際の書き込み可否まで検証できる
    let file = log_dir.and_then(|dir| {
        // app_log_dir は作成を保証しないため先に作る（未作成だと build() が失敗し
        // ファイル出力全体が無効になって stderr フォールバックへ落ちる）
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

    // ファイル側は ANSI エスケープを無効化し、プレーンテキストで残す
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
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(file_layer)
        .init();
    guard
}

/// `YB_PERF_LOG=1` かつ `YB_PERF_DATA_DIR` 指定時の隔離ベンチマーク用データディレクトリを返す。
fn perf_isolated_data_dir() -> Option<PathBuf> {
    if !util::perf::enabled() {
        return None;
    }
    std::env::var_os("YB_PERF_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    util::perf::mark_process_start();
    let isolated_perf = perf_isolated_data_dir().is_some();
    let mut builder = tauri::Builder::default();
    if !isolated_perf {
        // single-instance は他プラグインより先に登録する。
        // deep link 経由の 2 つ目の起動はここで抑制し、argv の URL を
        // 既存プロセスへ転送する（FR-17、仕様決定 AC）
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(pending) = app.try_state::<std::sync::Arc<deep_link::PendingOpenUrls>>() {
                let sink = adapters::TauriEventSink::new(app.clone());
                deep_link::handle_argv(&pending, &sink, &argv);
            } else {
                tracing::warn!("PendingOpenUrls 未管理のため single-instance argv を無視");
            }
        }));
    }
    let app = builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // クリップボードへの書き込み（FR-34、仕様決定 BC）。
        // capabilities では write-text のみ許可し読み取りは付けない
        .plugin(tauri_plugin_clipboard_manager::init())
        // 新着のデスクトップ通知（FR-58、仕様決定 CI）。
        // 通知はネイティブ側（フィードポーラー）から出すため
        // WebView 向けの notification 権限は付けない
        .plugin(tauri_plugin_notification::init())
        // エクスポート/インポートのファイル選択（FR-62、仕様決定 CM）。
        // capabilities では open/save/message（確認ダイアログ）のみ許可する
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let setup_start_ms = util::perf::elapsed_ms();
            let isolated_dir = perf_isolated_data_dir();
            let isolated_perf = isolated_dir.is_some();
            let dir = match isolated_dir {
                Some(p) => p,
                None => app.path().app_data_dir()?,
            };
            std::fs::create_dir_all(&dir)?;
            let log_dir = if isolated_perf {
                Some(dir.join("logs"))
            } else {
                app.path().app_log_dir().ok()
            };
            let log_guard = init_tracing(log_dir.clone());
            util::perf::log_startup_phase("setup_start", setup_start_ms, None);
            app.manage(log_guard);
            let db = db::Db::connect(&dir.join("yt-browser.db"))
                .map_err(|e| -> Box<dyn std::error::Error> { Box::new(e) })?;
            util::perf::log_startup_phase("db_ready", util::perf::elapsed_ms(), None);
            tracing::info!(path = %dir.display(), "DB 接続を確立");
            app.manage(db.clone());

            // Chrome 拡張の Native Messaging ホスト定義を冪等に自己登録する（仕様決定 AH・DM）。
            // 実処理は setup() 末尾の spawn_blocking へ退避する（Phase 2A / Issue #239）。
            let suppress_nm = (cfg!(debug_assertions) || util::perf::enabled())
                && std::env::var_os("YB_DEV_NO_NM").is_some_and(|v| v == "1");
            if suppress_nm {
                tracing::info!("YB_DEV_NO_NM=1 のため Native Messaging 登録を省略する");
            }
            let nm_config_dir = if suppress_nm {
                None
            } else {
                Some(app.path().config_dir().ok())
            };

            // mpv の IPC ソケット置き場。隔離ベンチ時は dir/run へ固定し本番 runtime_dir と分離する
            let socket_dir = if isolated_perf {
                dir.join("run")
            } else {
                app.path().runtime_dir().unwrap_or_else(|_| dir.join("run"))
            };
            std::fs::create_dir_all(&socket_dir)?;

            // ホイール分岐スクリプトを app_data へ書き出す（設計書 §4.2、--script で読ませる）。
            // 既存ファイル内容が埋め込みソースと完全一致すれば書き込みをスキップし、
            // 読み取り失敗や差分あり時は上書きする（失敗しても警告ログのみで続行）。
            let wheel_script = sync_wheel_lua(&dir.join("mpv").join("wheel.lua"));

            // 共有 HTTP クライアント層（Phase 1A / Issue #237）。
            // TLS 初期化不能のまま不定動作させないため、失敗時は起動エラーで明示失敗させる。
            let http_clients = util::http::HttpClients::new()?;

            // InnerTube クライアント（設計書 §6.1）。関連動画・チャット・履歴チャンネル補完が共用する。
            let innertube = std::sync::Arc::new(innertube::InnerTube::with_client(
                http_clients.standard.clone(),
            ));
            app.manage(innertube.clone());

            let ytdlp_resolver = yt::YtDlpResolver::new(app.path().resource_dir().ok());
            app.manage(ytdlp_resolver.clone());

            let ytapi_initial_key = match db.setting_get(ytapi::SETTING_YOUTUBE_API_KEY) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "youtube.api_key の初期読み込みに失敗");
                    None
                }
            };
            let ytapi = std::sync::Arc::new(ytapi::YtApi::with_client(
                ytapi_initial_key,
                http_clients.standard.clone(),
            ));
            app.manage(ytapi.clone());
            let event_sink: std::sync::Arc<dyn ports::EventSink> =
                std::sync::Arc::new(adapters::TauriEventSink::new(app.handle().clone()));
            let notifier: std::sync::Arc<dyn ports::NotifierPort> =
                std::sync::Arc::new(adapters::TauriNotifier::new(app.handle().clone()));
            let popup_window: std::sync::Arc<dyn ports::PopupWindowPort> =
                std::sync::Arc::new(adapters::TauriPopupWindow::new(app.handle().clone()));
            let monitor_provider: std::sync::Arc<dyn ports::MonitorProvider> =
                std::sync::Arc::new(adapters::TauriMonitorProvider::new(app.handle().clone()));

            // mpv から chat への直接依存を避けるため、動画離脱時のポップアップ自動クローズは
            // ここでコールバックとして PlayerManager へ注入する（FR-93、仕様決定 DV）
            let popup_close_hook: mpv::VideoEndHook = {
                let app_handle = app.handle().clone();
                let hook_popup = std::sync::Arc::clone(&popup_window);
                let hook_db = db.clone();
                std::sync::Arc::new(
                    move |video_id, player_closed, video_changed, has_other_player| {
                        chat::popup::handle_player_video_end(
                            hook_popup.as_ref(),
                            &hook_db,
                            video_id,
                            player_closed,
                            video_changed,
                            has_other_player,
                        );
                        // 最後のアクティブプレイヤー終了時にメイン窓が最小化・非表示のままなら
                        // 60 秒タイマーをイベント駆動で再評価する（Phase 3C / Issue #243）
                        if player_closed && !has_other_player {
                            if let Some(ctrl) = app_handle
                                .try_state::<util::webview_suspend::WebviewSuspendController>()
                            {
                                ctrl.recheck_main_window(&app_handle);
                            }
                        }
                    },
                )
            };
            // mpv から innertube 等への直接依存を避けるため、未解決動画の履歴チャンネル補完は
            // コールバックフックとして PlayerManager へ注入する（仕様決定 DY）。
            // 同一 video_id の並列重複リクエストを InFlightSet で抑止し、
            // DB の watch_history.channel_id が空のときだけ外部解決する。
            let video_start_hook: mpv::VideoStartHook = {
                let hook_db = db.clone();
                let hook_ytapi = ytapi.clone();
                let hook_innertube = innertube.clone();
                let hook_resolver = ytdlp_resolver.clone();
                let in_flight = InFlightSet::new();
                std::sync::Arc::new(move |video_id| {
                    let Some(guard) = in_flight.try_acquire(video_id) else {
                        return;
                    };
                    let vid = video_id.to_string();
                    let db = hook_db.clone();
                    let ytapi = std::sync::Arc::clone(&hook_ytapi);
                    let innertube = std::sync::Arc::clone(&hook_innertube);
                    let resolver = hook_resolver.clone();
                    tauri::async_runtime::spawn(async move {
                        let _guard = guard;
                        if db.is_history_suppressed(&vid) {
                            return;
                        }
                        let has_channel = match db.history_get(&vid) {
                            Ok(Some(h)) => h
                                .channel_id
                                .as_deref()
                                .map(str::trim)
                                .is_some_and(|s| !s.is_empty()),
                            Ok(None) => false,
                            Err(e) => {
                                tracing::warn!(video_id = %vid, error = %e, "履歴チャンネル確認に失敗");
                                return;
                            }
                        };
                        if has_channel {
                            return;
                        }
                        let resolved = commands::feed::resolve_video_channel(
                            &vid, &db, &ytapi, &innertube, &resolver,
                        )
                        .await;
                        if resolved.channel_id.is_some() || resolved.channel_title.is_some() {
                            if let Err(e) = db.history_set_channel(
                                &vid,
                                resolved.channel_id.as_deref(),
                                resolved.channel_title.as_deref(),
                                resolved.title.as_deref(),
                            ) {
                                tracing::warn!(video_id = %vid, error = %e, "履歴チャンネルの書き戻しに失敗");
                            }
                        }
                    });
                })
            };
            let players = std::sync::Arc::new(mpv::PlayerManager::new(
                std::sync::Arc::clone(&event_sink),
                monitor_provider,
                db.clone(),
                socket_dir,
                ytdlp_resolver,
                wheel_script,
                log_dir,
                http_clients.standard.clone(),
                popup_close_hook,
                video_start_hook,
            ));
            app.manage(std::sync::Arc::clone(&players));

            // NG 評価器の共有所有（chat 表示だけでなくフィード・検索・
            // 関連動画の動画系 NG 判定も通るため chat ではなく filter 配下に置く）。
            let ng = std::sync::Arc::new(filter::NgMatcher::new(
                db.clone(),
                std::sync::Arc::clone(&event_sink),
            ));
            if let Err(e) = ng.refresh() {
                tracing::warn!(error = %e, "NG フィルタの初期読み込みに失敗");
            }
            app.manage(ng.clone());

            // ライブチャットのポーラー（設計書 §6.2）。
            let chat = std::sync::Arc::new(chat::ChatPoller::new(
                std::sync::Arc::clone(&event_sink),
                db.clone(),
                std::sync::Arc::clone(&players),
                popup_window,
                innertube.clone(),
                ng,
            ));
            app.manage(chat);

            // バックグラウンドポーラーの終了用キャンセルトークン（Phase 2A / Issue #239）
            let shutdown = util::ShutdownToken::new();
            app.manage(shutdown.clone());

            // Windows WebView2 TrySuspend と dirty flag 再同期の配線（Phase 3C / Issue #243・決定 D）。
            // 3 層一方向依存を維持するため、除外条件（再生中プレイヤーまたはチャットポップアップ窓）の
            // 判定フックは上位層（lib.rs）から下位共有層（util::webview_suspend）へ注入する。
            let suspend_state = util::webview_suspend::WebviewSuspendState::new();
            app.manage(suspend_state.clone());
            {
                let exclude_check: util::webview_suspend::ExcludeCheck = {
                    let app_handle = app.handle().clone();
                    let players_for_check = std::sync::Arc::clone(&players);
                    std::sync::Arc::new(move || {
                        if players_for_check.has_active_players() {
                            return true;
                        }
                        app_handle
                            .webview_windows()
                            .keys()
                            .any(|label| label.starts_with(chat::POPUP_LABEL_PREFIX))
                    })
                };
                let suspend_controller = util::webview_suspend::WebviewSuspendController::new(
                    suspend_state,
                    exclude_check,
                    shutdown.clone(),
                );
                app.manage(suspend_controller.clone());
                if let Some(main_win) = app.get_webview_window("main") {
                    let win_for_event = main_win.clone();
                    let ctrl_for_event = suspend_controller.clone();
                    main_win.on_window_event(move |event| match event {
                        tauri::WindowEvent::Resized(_)
                        | tauri::WindowEvent::Focused(_)
                        | tauri::WindowEvent::Moved(_) => {
                            ctrl_for_event.sync_window_visibility(&win_for_event);
                        }
                        tauri::WindowEvent::Destroyed => {
                            ctrl_for_event.on_destroyed();
                        }
                        _ => {}
                    });
                    // 起動時最小化等に備えて初期可視状態も 1 回同期する
                    suspend_controller.sync_window_visibility(&main_win);
                }
            }

            // メタの遅延解決ワーカー（Phase 62、FR-53・FR-56・FR-57・FR-98、
            // 仕様決定 CD・CG・CH・ED）。投稿日時・kind の欠けた videos 行を
            // YouTube Data API v3（優先）または InnerTube `player` 応答で後から埋める。
            // フィードの新規投入時に即時起こされる。
            let meta_resolver = metaresolve::MetaResolver::new(
                db.clone(),
                std::sync::Arc::clone(&event_sink),
                ytapi.clone(),
                innertube.clone(),
                http_clients.no_redirect.clone(),
            );
            app.manage(meta_resolver.clone());

            // 購読フィードのポーラー（設計書 §1.2）。イベント駆動で期限の来た
            // チャンネルの RSS を条件付き取得する。
            let meta_wake_hook: feed::MetaWakeHook = {
                let resolver = std::sync::Arc::clone(&meta_resolver);
                std::sync::Arc::new(move || resolver.wake_now())
            };
            let poller = feed::FeedPoller::new(
                db.clone(),
                std::sync::Arc::clone(&event_sink),
                notifier,
                meta_wake_hook,
                http_clients,
            );
            app.manage(poller.clone());
            let perf_m2_refresh = isolated_perf
                && std::env::var_os("YB_PERF_M2_REFRESH").is_some_and(|v| v == "1");
            if perf_m2_refresh {
                let m2_poller = poller.clone();
                let m2_innertube = innertube.clone();
                tauri::async_runtime::spawn(async move {
                    m2_poller.poll_due().await;
                    match m2_innertube.related("jNQXAC9IVRw").await {
                        Ok(_) => {
                            util::perf::log_startup_phase(
                                "m2_done",
                                util::perf::elapsed_ms(),
                                None,
                            );
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "M2 ベンチの InnerTube 取得に失敗");
                            util::perf::log_startup_phase(
                                "m2_error",
                                util::perf::elapsed_ms(),
                                None,
                            );
                        }
                    }
                });
            } else {
                tauri::async_runtime::spawn(poller.clone().run(shutdown.clone()));
                tauri::async_runtime::spawn(meta_resolver.run(shutdown.clone()));
            }

            // ライブ配信待機のポーラー（FR-44・FR-98、仕様決定 BT・ED）。
            // DB の待機リストを復元し、予定時刻に応じた間隔で YouTube Data API v3
            // （優先）または InnerTube `player` の放送状態を巡回する。再起動後もそのまま再開される
            let live_wait = livewait::LiveWaitPoller::new(
                db.clone(),
                std::sync::Arc::clone(&event_sink),
                std::sync::Arc::clone(&players),
                ytapi,
                innertube,
            );
            app.manage(live_wait.clone());
            if !perf_m2_refresh {
                tauri::async_runtime::spawn(live_wait.run(shutdown));
            }

            // 起動時の同期 I/O（Native Messaging 登録・履歴剪定・自動既読）を
            // バックグラウンドへ退避する（Phase 2A / Issue #239）。いずれも失敗は非致命。
            {
                let bg_db = db;
                let bg_poller = poller;
                let bg_dir = dir.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    if let Some(config_dir) = nm_config_dir {
                        native_host::register(config_dir, &bg_dir);
                    }
                    if let Err(e) = bg_db.history_prune() {
                        tracing::warn!(error = %e, "起動時の履歴剪定に失敗");
                    }
                    bg_poller.apply_auto_read();
                });
            }

            // deep link の保留バッファと cold start 分の取り込み。
            // 起動中への転送は single-instance のコールバック側が担う。
            // PendingOpenUrls 登録後に Native Messaging 向けローカル IPC を待ち受ける。
            // 隔離ベンチマーク時は本番の Named Pipe / Unix ソケットと競合しないよう起動しない。
            let pending_urls = std::sync::Arc::new(deep_link::PendingOpenUrls::new());
            app.manage(std::sync::Arc::clone(&pending_urls));
            if !isolated_perf {
                let spawner: native_host::IpcSpawner = std::sync::Arc::new(|fut| {
                    tauri::async_runtime::spawn(fut);
                });
                let ipc_pending = std::sync::Arc::clone(&pending_urls);
                let ipc_events = std::sync::Arc::clone(&event_sink);
                let on_url: native_host::IpcUrlHandler = std::sync::Arc::new(move |url| {
                    deep_link::handle_open_url(&ipc_pending, ipc_events.as_ref(), &url);
                });
                native_host::start_ipc_listener(&dir, spawner, on_url);
            }
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    deep_link::handle_open_url(&pending_urls, event_sink.as_ref(), url.as_str());
                }
            }
            if isolated_perf {
                if let Some(vid) = std::env::var("YB_PERF_M4_VIDEO_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    let m4_players = std::sync::Arc::clone(&players);
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = m4_players.play(&vid, 0.0, None, false).await {
                            tracing::warn!(video_id = %vid, error = %e, "M4 ベンチ再生開始に失敗");
                            util::perf::log_startup_phase("m4_error", util::perf::elapsed_ms(), None);
                        }
                    });
                }
            }
            util::perf::log_startup_phase("setup_done", util::perf::elapsed_ms(), None);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::db_status,
            commands::settings_get,
            commands::settings_set,
            commands::ytapi_status,
            commands::ytapi_test_connection,
            commands::monitor_list,
            commands::windowing_system,
            commands::play_video,
            commands::player_list,
            commands::player_control,
            commands::player_close,
            commands::audio_device_list,
            commands::player_set_queue,
            commands::player_switch,
            commands::player_screenshot,
            commands::history_get,
            commands::history_list,
            commands::history_remove,
            commands::history_restore,
            commands::history_stats,
            commands::favorite_add,
            commands::favorite_remove,
            commands::favorite_restore,
            commands::favorite_list,
            commands::playlist_list,
            commands::playlist_create,
            commands::playlist_rename,
            commands::playlist_delete,
            commands::playlist_items,
            commands::playlist_add,
            commands::playlist_remove,
            commands::playlist_item_restore,
            commands::playlist_import,
            commands::playlist_sync,
            commands::playlist_reorder,
            commands::playlist_reorder_lists,
            commands::playlist_sort,
            commands::playlist_reverse,
            commands::watch_later_add,
            commands::watch_later_remove,
            commands::watch_later_list,
            commands::library_search,
            commands::take_open_urls,
            commands::queue_save,
            commands::queue_load,
            commands::queue_save_as_playlist,
            commands::queue_playlist_save,
            commands::queue_playlist_clear,
            commands::queue_playlist_load,
            commands::video_meta_lookup,
            commands::video_meta_resolve,
            commands::ytdlp_status,
            commands::ytdlp_update,
            commands::deps_status,
            commands::setup_deps_pending,
            commands::subscribe_channel,
            commands::playing_channel,
            commands::unsubscribe_channel,
            commands::list_channels,
            commands::set_channel_category,
            commands::list_categories,
            commands::create_category,
            commands::category_reorder,
            commands::list_feed,
            commands::mark_read,
            commands::feed_refresh,
            commands::feed_backfill,
            commands::search,
            commands::get_related,
            commands::get_description,
            commands::block_channel,
            commands::unblock_channel,
            commands::blocked_channels,
            commands::chat_start,
            commands::chat_stop,
            commands::chat_popup_open,
            commands::chat_popup_return,
            commands::filter_add,
            commands::filter_remove,
            commands::filter_list,
            commands::live_wait_add,
            commands::live_wait_remove,
            commands::live_wait_list,
            commands::bookmark_add,
            commands::bookmark_list,
            commands::bookmark_remove,
            commands::bookmark_set_label,
            commands::data_export,
            commands::data_import,
            commands::db_size,
            commands::db_vacuum,
            commands::db_cleanup_orphans,
            commands::diag_export,
            commands::diag_open_log_dir,
            commands::perf_mark,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // アプリ終了時に全 mpv インスタンスを停止する
    app.run(move |handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            if let Some(shutdown) = handle.try_state::<util::ShutdownToken>() {
                shutdown.cancel();
            }
            if let Some(manager) = handle.try_state::<std::sync::Arc<mpv::PlayerManager>>() {
                tauri::async_runtime::block_on(manager.close_all());
            }
            if let Some(poller) = handle.try_state::<std::sync::Arc<chat::ChatPoller>>() {
                poller.stop_all();
            }
            // 正常終了ではローカル IPC のソケット残骸を残さない。
            // 隔離ベンチマーク時は IPC リスナを起動していないため本番ソケットへ触らない。
            if !isolated_perf {
                if let Ok(dir) = handle.path().app_data_dir() {
                    native_host::cleanup_ipc_endpoint(&dir);
                }
            }
            if let Some(db) = handle.try_state::<db::Db>() {
                // 起動退避タスク等が SQLite 書き込み中の場合は短時間だけロック解放を待つ
                db.wait_lock_release_briefly(std::time::Duration::from_millis(200));
                db.try_optimize_on_exit();
            }
        }
    });
}

/// `wheel.lua` を埋め込み内容と同期する（Phase 2A / Issue #239）。
/// 既存ファイル内容が `mpv::WHEEL_LUA.as_bytes()` と完全一致すれば書き込みをスキップし、
/// 読み取り失敗や差分あり時のみ上書きを試みる（失敗は警告ログのみで続行）。
fn sync_wheel_lua(path: &std::path::Path) -> Option<std::path::PathBuf> {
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

/// 同一 `video_id` の並列重複解決を抑止する RAII ガード付き集合（仕様決定 DY）。
#[derive(Clone)]
struct InFlightSet {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

struct InFlightGuard {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    video_id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        util::lock(&self.inner).remove(&self.video_id);
    }
}

impl InFlightSet {
    fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }

    fn try_acquire(&self, video_id: &str) -> Option<InFlightGuard> {
        let vid = video_id.to_string();
        if !util::lock(&self.inner).insert(vid.clone()) {
            return None;
        }
        Some(InFlightGuard {
            inner: std::sync::Arc::clone(&self.inner),
            video_id: vid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_set_deduplicates_and_releases_on_drop() {
        let set = InFlightSet::new();
        let g1 = set.try_acquire("vid00000001");
        assert!(g1.is_some());
        assert!(set.try_acquire("vid00000001").is_none());
        let g2 = set.try_acquire("vid00000002");
        assert!(g2.is_some());
        drop(g1);
        assert!(set.try_acquire("vid00000001").is_some());
        drop(g2);
    }

    /// P2A-01: `sync_wheel_lua` は既存ファイル内容が `WHEEL_LUA` と一致すれば書き込みをスキップし、
    /// 未作成または差分ありのときだけ書き込む。
    #[test]
    fn p2a_01_sync_wheel_lua_skips_write_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mpv").join("wheel.lua");

        // 初回: 未作成なので書き出される
        assert_eq!(sync_wheel_lua(&path), Some(path.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), mpv::WHEEL_LUA.as_bytes());

        // 一致時: 読み取り専用にしても書き込みを試みず成功（スキップ）する
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
        assert_eq!(sync_wheel_lua(&path), Some(path.clone()));

        // 差分あり時: 書き込み可能に戻して別内容を書くと上書き同期される
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_readonly(false);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        std::fs::write(&path, b"-- stale content").unwrap();
        assert_eq!(sync_wheel_lua(&path), Some(path.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), mpv::WHEEL_LUA.as_bytes());
    }
}
