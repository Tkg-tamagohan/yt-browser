//! `gpui/test-support` を使った `ShellView` レベルの結合テスト（#702）。
//!
//! - `SV-TW-01`: `twitch_importing_follows` 相互排他ガードと完了時解除（#687 項目 6）
//! - `SV-TW-02`: OAuth ログイン完了直後の `feed_poller.wake_twitch_now()` / `live_wait.wake_now()` 起床（#687 項目 6）
//! - `SV-GUARD-01`: `ShellView` ガード 5 箇所（`upsert_player_state` / `fetch_description_for_card` /
//!   `toggle_related_panel` / `toggle_chat_panel` / `open_chat_popup`）の Twitch VOD / クリップ /
//!   不正 ID に対する抑止と `chat.unsupportedService` 通知（#680 項目 4a）

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Notify};
use ytb_core::chat::ChatPoller;
use ytb_core::db::Db;
use ytb_core::deep_link::PendingOpenUrls;
use ytb_core::feed::{FeedPoller, MetaWakeHook};
use ytb_core::filter::NgMatcher;
use ytb_core::innertube::InnerTube;
use ytb_core::livewait::LiveWaitPoller;
use ytb_core::metaresolve::MetaResolver;
use ytb_core::model::{PlayStatus, PlayerState, TwitchConnectionState};
use ytb_core::mpv::PlayerManager;
use ytb_core::ports::{
    AppEvent, EventSink, MonitorProvider, NoopEventSink, NoopMonitorProvider, NoopNotifier,
    NoopPopupWindow, NotifierPort, PopupWindowPort,
};
use ytb_core::twitch::auth::{
    TwitchAuthClient, SETTING_TWITCH_ACCESS_TOKEN, SETTING_TWITCH_CLIENT_ID,
    SETTING_TWITCH_REFRESH_TOKEN, SETTING_TWITCH_TOKEN_EXPIRES_AT, SETTING_TWITCH_USER_ID,
    SETTING_TWITCH_USER_LOGIN,
};
use ytb_core::twitch::helix::TwitchHelixClient;
use ytb_core::twitch_session::TwitchHelixSession;
use ytb_core::util::http::HttpClients;
use ytb_core::yt::YtDlpResolver;
use ytb_core::ytapi::YtApi;

use crate::i18n::{t, Language};
use crate::image_cache::{ImageCache, ImageCacheConfig};
use crate::pages::settings::TwitchLoginPhase;
use crate::platform::paths::AppPaths;
use crate::theme::{Density, ThemeMode, UiFontFamily};

use super::{EventSubscribeFn, PopupWindowRegistry, ShellInit, ShellView};

struct NoopPopupRegistry;

impl PopupWindowRegistry for NoopPopupRegistry {
    fn register_popup(&self, _video_id: &str, _close_fn: Box<dyn Fn() + Send + Sync>) {}
    fn unregister_popup(&self, _video_id: &str) {}
}

struct TestShellHarness {
    view: Entity<ShellView>,
    live_wait: Arc<LiveWaitPoller>,
    feed_poller: Arc<FeedPoller>,
    players: Arc<PlayerManager>,
    db: Db,
    rt: tokio::runtime::Runtime,
    // 一時ディレクトリは全ハンドル・ランタイム停止後に削除されるよう末尾へ配置する。
    _tmp: tempfile::TempDir,
}

impl TestShellHarness {
    fn build(
        cx: &mut TestAppContext,
        oauth_base_url: Option<String>,
        helix_base_url: Option<String>,
    ) -> (Self, &mut VisualTestContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let rt_handle = rt.handle().clone();
        let db = Db::connect_in_memory().expect("db");
        let http = HttpClients::new().expect("http clients");
        let paths = AppPaths {
            data_dir: tmp.path().to_path_buf(),
            log_dir: tmp.path().join("logs"),
            config_dir: None,
            socket_dir: tmp.path().join("sock"),
            thumb_cache_dir: tmp.path().join("thumbs"),
            managed_bin_dir: tmp.path().join("bin"),
            isolated_perf: false,
            custom_data_dir: true,
        };
        let (ev_tx, ev_rx) = broadcast::channel::<Arc<AppEvent>>(64);
        let subscribe_events: EventSubscribeFn = {
            let tx = ev_tx.clone();
            Arc::new(move || tx.subscribe())
        };
        let event_sink: Arc<dyn EventSink> = Arc::new(NoopEventSink);
        let notifier: Arc<dyn NotifierPort> = Arc::new(NoopNotifier);
        let popup_window: Arc<dyn PopupWindowPort> = Arc::new(NoopPopupWindow);
        let popup_registry: Arc<dyn PopupWindowRegistry> = Arc::new(NoopPopupRegistry);
        let monitor_provider: Arc<dyn MonitorProvider> = Arc::new(NoopMonitorProvider);
        let innertube = Arc::new(InnerTube::with_client(http.standard.clone()));
        let ytapi = Arc::new(YtApi::with_client(None, http.standard.clone()));
        let ytdlp_resolver = YtDlpResolver::new(None);
        let players = {
            let _enter = rt_handle.enter();
            Arc::new(PlayerManager::new(
                Arc::clone(&event_sink),
                Arc::clone(&monitor_provider),
                db.clone(),
                paths.socket_dir.clone(),
                ytdlp_resolver.clone(),
                None,
                None,
                http.standard.clone(),
                Arc::new(|_, _, _, _| {}),
                Arc::new(|_| {}),
            ))
        };
        let ng = Arc::new(NgMatcher::new(db.clone(), Arc::clone(&event_sink)));
        let chat_poller = Arc::new(ChatPoller::new(
            Arc::clone(&event_sink),
            db.clone(),
            Arc::clone(&players),
            popup_window,
            Arc::clone(&innertube),
            Arc::clone(&ng),
        ));
        let meta_resolver = MetaResolver::new(
            db.clone(),
            Arc::clone(&event_sink),
            Arc::clone(&ytapi),
            Arc::clone(&innertube),
            http.no_redirect.clone(),
        );
        let meta_wake_hook: MetaWakeHook = {
            let r = Arc::clone(&meta_resolver);
            Arc::new(move || r.wake_now())
        };
        let twitch_auth = match oauth_base_url {
            Some(base) => TwitchAuthClient::with_test_endpoints(
                http.no_redirect.clone(),
                &base,
                Duration::from_secs(5),
                Duration::from_millis(1),
            ),
            None => TwitchAuthClient::new(http.no_redirect.clone()),
        };
        let twitch_helix = match helix_base_url {
            Some(base) => TwitchHelixClient::with_test_base_url(
                http.no_redirect.clone(),
                base,
                Duration::from_secs(5),
            ),
            None => TwitchHelixClient::new(http.no_redirect.clone()),
        };
        let twitch_session = TwitchHelixSession::new(
            db.clone(),
            twitch_auth.clone(),
            twitch_helix,
            Arc::clone(&event_sink),
        );
        let feed_poller = FeedPoller::new(
            db.clone(),
            Arc::clone(&event_sink),
            Arc::clone(&notifier),
            meta_wake_hook,
            http.clone(),
        );
        feed_poller.set_twitch_session(Arc::clone(&twitch_session));
        let live_wait = LiveWaitPoller::new(
            db.clone(),
            Arc::clone(&event_sink),
            Arc::clone(&players),
            Arc::clone(&ytapi),
            Arc::clone(&innertube),
        );
        live_wait.set_twitch_session(Arc::clone(&twitch_session));
        let image_cache = ImageCache::new(http.standard.clone(), ImageCacheConfig::default());

        let init = ShellInit {
            db: db.clone(),
            paths,
            rt_handle,
            http_clients: http,
            players: Arc::clone(&players),
            chat_poller,
            popup_registry,
            subscribe_events,
            ytdlp_resolver,
            ytapi,
            twitch_auth,
            twitch_session,
            innertube,
            ng,
            feed_poller: Arc::clone(&feed_poller),
            meta_resolver,
            live_wait: Arc::clone(&live_wait),
            event_sink,
            event_rx: ev_rx,
            pending_urls: Arc::new(PendingOpenUrls::new()),
            notifier,
            monitor_provider,
            image_cache,
            initial_theme: ThemeMode::Dark,
            initial_density: Density::Comfortable,
            initial_ui_font: UiFontFamily::System,
            initial_lang: Language::Ja,
            ui_frame_perf: None,
        };
        let mut slot = Some(init);
        let (view, vcx) =
            cx.add_window_view(|window, cx| ShellView::new(slot.take().unwrap(), window, cx));
        let harness = Self {
            view,
            live_wait,
            feed_poller,
            players,
            db,
            rt,
            _tmp: tmp,
        };
        (harness, vcx)
    }

    fn shutdown(self, vcx: &mut VisualTestContext) {
        self.rt.block_on(self.players.close_all());
        vcx.run_until_parked();
    }
}

fn wait_until(
    cx: &mut VisualTestContext,
    timeout: Duration,
    mut predicate: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        cx.run_until_parked();
        if predicate(cx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ShellView state transition"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

async fn write_json_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

/// SV-TW-01: `twitch_importing_follows` 中に保存・リセット・カテゴリ並替・VACUUM・二重取込が抑止され、
/// 取込完了後にフラグが解除されて通常操作へ復帰することを確認する（#687 項目 6 / #702）。
#[gpui::test]
fn sv_tw_01_twitch_importing_follows_mutual_exclusion_and_release(cx: &mut TestAppContext) {
    let rt_srv = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let req_started = Arc::new(Notify::new());
    let release_resp = Arc::new(Notify::new());
    let addr = rt_srv.block_on({
        let req_started = Arc::clone(&req_started);
        let release_resp = Arc::clone(&release_resp);
        async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    req_started.notify_one();
                    release_resp.notified().await;
                    let body = r#"{"data":[{"broadcaster_id":"37402112","broadcaster_login":"shroud","broadcaster_name":"Shroud"}],"pagination":{}}"#;
                    write_json_response(&mut stream, "200 OK", body).await;
                }
            });
            addr
        }
    });

    let helix_base = format!("http://{addr}/helix");
    let (h, vcx) = TestShellHarness::build(cx, None, Some(helix_base));

    // 実行時にテスト用トークン値を組み立てて暗号化保存する（静的リテラル禁止）
    let fake_access = ["mock", "_tw_", "access_", "0123456789"].concat();
    let fake_refresh = ["mock", "_tw_", "refresh_", "9876543210"].concat();
    let future_exp = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600)
        .to_string();
    h.db.setting_set(SETTING_TWITCH_CLIENT_ID, "test-client-id")
        .unwrap();
    h.db.setting_set(SETTING_TWITCH_ACCESS_TOKEN, &fake_access)
        .unwrap();
    h.db.setting_set(SETTING_TWITCH_REFRESH_TOKEN, &fake_refresh)
        .unwrap();
    h.db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp)
        .unwrap();
    h.db.setting_set(SETTING_TWITCH_USER_ID, "99999").unwrap();
    h.db.setting_set(SETTING_TWITCH_USER_LOGIN, "viewer")
        .unwrap();
    let cat1 = h.db.category_create("Cat1").unwrap();
    let cat2 = h.db.category_create("Cat2").unwrap();

    h.view.update(vcx, |view, cx| {
        view.settings.initialized = true;
        view.settings.loading = false;
        view.settings.saving = false;
        view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
        view.settings.twitch_auth_status = Some(ytb_core::model::TwitchAuthStatus {
            state: TwitchConnectionState::Connected,
            user_id: Some("99999".to_string()),
            user_login: Some("viewer".to_string()),
            expires_at: Some(future_exp.parse().unwrap()),
            client_id_configured: true,
            unreadable_keys: Vec::new(),
        });
        view.settings.mgmt.categories = vec![cat1.clone(), cat2.clone()];
        view.settings.form.twitch_client_id = "test-client-id".to_string();
        view.settings.saved_snapshot.twitch_client_id = "test-client-id".to_string();
        view.settings.form.wheel_delta = "7".to_string();
        view.settings.saved_snapshot.wheel_delta = "5".to_string();
        view.settings_twitch_import_follows(cx);
        assert!(
            view.settings.twitch_importing_follows,
            "取込開始直後にフラグが true になること"
        );
    });

    // gpui テストエグゼキュータは単一スレッドのため、spawn 済みタスクを 1 度進めて HTTP 到達を確定させる
    vcx.run_until_parked();
    // Helix モックが応答を保持している間に各種相互排他ガードを検証する
    rt_srv
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), req_started.notified()).await
        })
        .expect("Helix /channels/followed へ到達すること");

    h.view.update(vcx, |view, cx| {
        // settings_save 抑止
        view.settings_save(None, cx);
        assert!(!view.settings.saving);
        assert_eq!(view.settings.saved_snapshot.wheel_delta, "5");
        // settings_reset_changes 抑止（未保存値を保持）
        view.settings_reset_changes(cx);
        assert_eq!(view.settings.form.wheel_delta, "7");
        // settings_move_category 抑止
        view.settings_move_category(0, 1, cx);
        assert_eq!(view.settings.mgmt.categories[0].id, cat1.id);
        // settings_ops_vacuum 抑止
        view.settings_ops_vacuum(cx);
        assert!(!view.settings.mgmt.ops_busy.is_active());
        // 二重取込抑止
        view.settings_twitch_import_follows(cx);
        assert!(view.settings.twitch_importing_follows);
        // サインアウト・再ログイン開始抑止
        view.settings_twitch_sign_out(cx);
        assert!(!view.settings.twitch_signing_out);
        view.settings_twitch_start_login(cx);
        assert!(matches!(
            view.settings.twitch_login_phase,
            TwitchLoginPhase::Idle
        ));
    });

    // 応答を解放して取込完了とフラグ解除を待つ
    release_resp.notify_one();
    wait_until(vcx, Duration::from_secs(5), |cx| {
        h.view
            .read_with(cx, |view, _| !view.settings.twitch_importing_follows)
    });

    // DB にフォローチャンネルが取り込まれ、通常操作（リセット）が再び通ること
    let channels = h.db.channel_list().unwrap();
    assert!(
        channels.iter().any(|c| c.channel_id == "tw:u:37402112"),
        "フォロー取込結果が DB へ保存されること: {channels:?}"
    );
    h.view.update(vcx, |view, cx| {
        view.settings_reset_changes(cx);
        assert_eq!(view.settings.form.wheel_delta, "5");
    });

    h.shutdown(vcx);
}

/// SV-TW-02: Twitch OAuth ログイン完了直後に `feed_poller.wake_twitch_now()` と
/// `live_wait.wake_now()` の双方が呼ばれることを確認する（#687 項目 6 / #702）。
#[gpui::test]
fn sv_tw_02_twitch_login_completion_wakes_feed_and_live_wait(cx: &mut TestAppContext) {
    let rt_srv = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let addr = rt_srv.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_str = format!("http://{addr}");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let base_inner = base_str.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.contains("/oauth2/device") {
                        let body = format!(
                            r#"{{"device_code":"dev_12345","user_code":"ABCD-EFGH","verification_uri":"{base_inner}/activate","expires_in":600,"interval":1}}"#
                        );
                        write_json_response(&mut stream, "200 OK", &body).await;
                    } else if first_line.contains("/oauth2/token") {
                        let access = ["mock", "_oauth_", "tok_", "abcdef123456"].concat();
                        let refresh = ["mock", "_oauth_", "ref_", "654321fedcba"].concat();
                        let body = format!(
                            r#"{{"access_token":"{access}","refresh_token":"{refresh}","expires_in":14400,"scope":["user:read:follows"],"token_type":"bearer"}}"#
                        );
                        write_json_response(&mut stream, "200 OK", &body).await;
                    } else if first_line.contains("/oauth2/validate") {
                        let body = r#"{"client_id":"test-client-id","login":"mockuser","scopes":["user:read:follows"],"user_id":"424242","expires_in":14400}"#;
                        write_json_response(&mut stream, "200 OK", body).await;
                    } else {
                        write_json_response(&mut stream, "404 Not Found", r#"{"error":"not_found"}"#)
                            .await;
                    }
                });
            }
        });
        addr
    });

    let oauth_base = format!("http://{addr}");
    let (h, vcx) = TestShellHarness::build(cx, Some(oauth_base), None);
    h.db.setting_set(SETTING_TWITCH_CLIENT_ID, "test-client-id")
        .unwrap();

    let feed_before = h.feed_poller.test_wake_twitch_count();
    let live_before = h.live_wait.test_wake_now_count();

    h.view.update(vcx, |view, cx| {
        view.settings.initialized = true;
        view.settings.loading = false;
        view.settings.saving = false;
        view.settings.twitch_login_phase = TwitchLoginPhase::Idle;
        view.settings.form.twitch_client_id = "test-client-id".to_string();
        view.settings.saved_snapshot.twitch_client_id = "test-client-id".to_string();
        view.settings_twitch_start_login(cx);
    });

    wait_until(vcx, Duration::from_secs(5), |cx| {
        h.view.read_with(cx, |view, _| {
            view.settings
                .twitch_auth_status
                .as_ref()
                .is_some_and(|s| s.state == TwitchConnectionState::Connected)
        })
    });

    assert!(
        h.feed_poller.test_wake_twitch_count() > feed_before,
        "ログイン完了直後に feed_poller.wake_twitch_now() が呼ばれること"
    );
    assert!(
        h.live_wait.test_wake_now_count() > live_before,
        "ログイン完了直後に live_wait.wake_now() が呼ばれること"
    );
    let (login, phase_idle, cancel_cleared) = h.view.read_with(vcx, |view, _| {
        (
            view.settings
                .twitch_auth_status
                .as_ref()
                .and_then(|s| s.user_login.clone()),
            matches!(view.settings.twitch_login_phase, TwitchLoginPhase::Idle),
            view.settings.twitch_login_cancel.is_none(),
        )
    });
    assert_eq!(login.as_deref(), Some("mockuser"));
    assert!(phase_idle, "ログイン完了後はフェーズが Idle へ戻ること");
    assert!(
        cancel_cleared,
        "ログイン完了後はキャンセルチャネルが解放されること"
    );

    h.shutdown(vcx);
}

/// SV-GUARD-01: `ShellView` のガード 5 箇所（`upsert_player_state` / `fetch_description_for_card` /
/// `toggle_related_panel` / `toggle_chat_panel` / `open_chat_popup`）が Twitch VOD / クリップ /
/// 不正 ID で外部解決・チャット起動を抑止し、`chat.unsupportedService` 等へ到達することを確認する（#680 項目 4a / #702）。
#[gpui::test]
fn sv_guard_01_media_panel_guards_for_twitch_vod_clip_and_invalid_id(cx: &mut TestAppContext) {
    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let unsupported_msg = t(Language::Ja, "chat.unsupportedService").to_string();

    for (idx, vid) in ["tw:vod:123456789", "tw:clip:FunSlug-1", "bad!!id"]
        .into_iter()
        .enumerate()
    {
        let inst = 100 + idx as u32;
        h.rt.block_on(h.players.insert_dummy_test_player(inst, vid));

        h.view.update(vcx, |view, cx| {
            // 1. upsert_player_state: channel_lookup / desc_resolve を開始しない
            let state = PlayerState {
                instance_id: inst,
                video_id: vid.to_string(),
                pause: false,
                position: 0.0,
                duration: 60.0,
                fps: 30.0,
                state: PlayStatus::Playing,
                volume: 100.0,
                mute: false,
                speed: 1.0,
                media_title: String::new(),
                format: String::new(),
                audio_device: "auto".to_string(),
                sub_tracks: Vec::new().into(),
                sid: "no".to_string(),
                is_live: false,
                backend: ytb_core::model::PlayerBackend::YtbPlayer,
            };
            let _ = view.upsert_player_state(state, cx);
            let entry = view.cards.get(&inst).expect("card created");
            if vid == "bad!!id" {
                assert_eq!(
                    entry.channel_req, 0,
                    "{vid}: 不正 ID では channel_lookup を起こさない"
                );
            } else {
                // Twitch はローカル DB 参照のみの playing_channel 起動を許容し（channel_lookup = true）、
                // 外部 YouTube 解決（desc_resolve / related_resolve / live_chat）を抑止する仕様。
                assert_eq!(
                    entry.channel_req, 1,
                    "{vid}: ローカル channel_lookup のみ起動する"
                );
            }
            assert!(!entry.desc_loading, "{vid}: desc_resolve を開始しない");
            assert_eq!(entry.desc_req, 0, "{vid}: desc_req を進めない");

            // 2. fetch_description_for_card: desc_req を進めて desc_loading=false のまま即復帰
            view.fetch_description_for_card(inst, vid.to_string(), cx);
            let entry = view.cards.get(&inst).unwrap();
            assert_eq!(
                entry.desc_req, 1,
                "{vid}: fetch_description が世代を進めて即復帰すること"
            );
            assert!(!entry.desc_loading, "{vid}: fetch_description は抑止される");
            assert!(entry.desc_text.is_none());
            assert_eq!(entry.desc_video_id, vid);

            // 1b. upsert_player_state（既存カード切替）: YouTube から切り替えた際に説明・関連状態を破棄して外部解決を抑止する
            let prev_desc_req = entry.desc_req;
            let prev_rel_gen = entry.related.generation;
            let prev_ch_req = entry.channel_req;
            {
                let entry_mut = view.cards.get_mut(&inst).unwrap();
                entry_mut.state.video_id = "dQw4w9WgXcQ".to_string();
                entry_mut.channel_video_id = "dQw4w9WgXcQ".to_string();
                entry_mut.desc_open = true;
                entry_mut.desc_loading = true;
                entry_mut.desc_text = Some("previous yt desc".to_string());
                entry_mut.desc_video_id = "dQw4w9WgXcQ".to_string();
                entry_mut.related.open = true;
                entry_mut.related.loading = true;
                entry_mut.related.items.push(ytb_core::model::SearchResult {
                    video_id: "dQw4w9WgXcQ".to_string(),
                    title: "Prev".to_string(),
                    channel_id: None,
                    uploader_id: None,
                    channel_title: None,
                    duration_sec: None,
                    view_count: None,
                    thumbnail_url: None,
                });
            }
            let switch_state = PlayerState {
                instance_id: inst,
                video_id: vid.to_string(),
                pause: false,
                position: 0.0,
                duration: 60.0,
                fps: 30.0,
                state: PlayStatus::Playing,
                volume: 100.0,
                mute: false,
                speed: 1.0,
                media_title: String::new(),
                format: String::new(),
                audio_device: "auto".to_string(),
                sub_tracks: Vec::new().into(),
                sid: "no".to_string(),
                is_live: false,
                backend: ytb_core::model::PlayerBackend::YtbPlayer,
            };
            let _ = view.upsert_player_state(switch_state, cx);
            let entry = view.cards.get(&inst).unwrap();
            if vid == "bad!!id" {
                assert_eq!(entry.channel_req, prev_ch_req);
            } else {
                assert_eq!(entry.channel_req, prev_ch_req + 1);
            }
            assert_eq!(entry.desc_req, prev_desc_req + 1);
            assert!(!entry.desc_loading);
            assert!(entry.desc_text.is_none());
            assert_eq!(entry.desc_video_id, vid);
            assert_eq!(entry.related.generation, prev_rel_gen + 1);
            assert!(!entry.related.loading);
            assert!(entry.related.items.is_empty());

            // 3. toggle_related_panel: 関連動画取得を起こさず空で完了
            view.toggle_related_panel(inst, cx); // open=true -> false
            view.toggle_related_panel(inst, cx); // open=false -> true（非対応ガード経路）
            let entry = view.cards.get(&inst).unwrap();
            assert!(entry.related.open);
            assert!(!entry.related.loading, "{vid}: related 取得は抑止される");
            assert!(entry.related.items.is_empty());

            // 4. toggle_chat_panel: チャットパネルを開かず非対応通知を新規追加する
            let prev_chat_toast_id = view.toast_overlay.read(cx).items().last().map(|it| it.id);
            view.toggle_chat_panel(inst, vid.to_string(), cx);
            assert!(
                !view.chat_panels.contains_key(&inst),
                "{vid}: 埋め込みチャットは開かない"
            );
            let last_chat_toast = view
                .toast_overlay
                .read(cx)
                .items()
                .last()
                .expect("toggle_chat_panel でトーストが出ること");
            assert_ne!(
                Some(last_chat_toast.id),
                prev_chat_toast_id,
                "{vid}: toggle_chat_panel で新規トーストが積まれること"
            );
            assert!(
                last_chat_toast.message.as_ref().contains(&unsupported_msg),
                "{vid}: 最新トーストが chat.unsupportedService を含むこと"
            );

            // 5. open_chat_popup: チャットポップアップ起動を抑止し新規通知を出す
            let prev_popup_toast_id = view.toast_overlay.read(cx).items().last().map(|it| it.id);
            view.open_chat_popup(inst, vid.to_string(), cx);
            assert!(
                !view.chat_popup_opening.contains(vid),
                "{vid}: chat_popup_opening へ入らない"
            );
            let last_popup_toast = view
                .toast_overlay
                .read(cx)
                .items()
                .last()
                .expect("open_chat_popup でトーストが出ること");
            assert_ne!(
                Some(last_popup_toast.id),
                prev_popup_toast_id,
                "{vid}: open_chat_popup で新規トーストが積まれること"
            );
            if vid != "bad!!id" {
                assert!(
                    last_popup_toast.message.as_ref().contains(&unsupported_msg),
                    "{vid}: open_chat_popup の最新トーストが chat.unsupportedService を含むこと"
                );
            } else {
                assert!(
                    !last_popup_toast.message.as_ref().contains(&unsupported_msg),
                    "不正 ID の open_chat_popup は parse_video_id エラートーストを出すこと"
                );
            }
        });
    }

    h.shutdown(vcx);
}

/// P1-EV-02: `ShellView::handle_core_event` が `PlayerWindowAction::Screenshot` を
/// 存在しない `instance_id` では無視し、稼働中カードでは `take_screenshot` へ委譲すること。
#[gpui::test]
fn p1_ev_02_handle_core_event_player_window_action_screenshot(cx: &mut TestAppContext) {
    use ytb_core::ports::{AppEvent, PlayerWindowAction};

    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let inst = 200u32;
    let vid = "tw:vod:123456789";
    h.rt.block_on(h.players.insert_dummy_test_player(inst, vid));

    // 1) 未登録インスタンス ID では無視し、トーストを出さず保存先ディレクトリも作らない
    let screenshots_dir = h
        .view
        .read_with(vcx, |view, _| view.paths.data_dir.join("screenshots"));
    h.view.update(vcx, |view, cx| {
        let initial_toasts = view.toast_overlay.read(cx).items().len();
        let notify = view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: 9999,
                action: PlayerWindowAction::Screenshot,
            },
            cx,
        );
        assert!(!notify);
        assert_eq!(view.toast_overlay.read(cx).items().len(), initial_toasts);
    });
    vcx.run_until_parked();
    h.view.update(vcx, |view, cx| {
        assert_eq!(view.toast_overlay.read(cx).items().len(), 0);
    });
    assert!(!screenshots_dir.exists());

    // 2) カード登録済みのインスタンス ID では take_screenshot が起動される。
    //    管理表から外した直後なので new_for_replay_test の無応答 IPC 10s 待ちを避け、
    //    即座に NoSuchInstance の Danger トーストと保存先作成で委譲到達を確認する。
    //    CI の windows ジョブは ytb-player.exe をビルドしないため、audio_devices_loaded = true で
    //    upsert_player_state 起因の音声デバイス列挙警告トースト競合を抑止する。
    h.players.remove_test_player(inst);
    h.view.update(vcx, |view, cx| {
        view.audio_devices_loaded = true;
        let state = PlayerState {
            instance_id: inst,
            video_id: vid.to_string(),
            pause: false,
            position: 0.0,
            duration: 60.0,
            fps: 30.0,
            state: PlayStatus::Playing,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: String::new(),
            format: String::new(),
            audio_device: "auto".to_string(),
            sub_tracks: Vec::new().into(),
            sid: "no".to_string(),
            is_live: false,
            backend: ytb_core::model::PlayerBackend::YtbPlayer,
        };
        let _ = view.upsert_player_state(state, cx);
        let notify = view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: inst,
                action: PlayerWindowAction::Screenshot,
            },
            cx,
        );
        assert!(!notify);
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let ready = h.view.update(vcx, |view, cx| {
            let items = view.toast_overlay.read(cx).items();
            screenshots_dir.exists()
                && items
                    .iter()
                    .any(|item| item.kind == crate::components::toast::ToastKind::Danger)
        });
        if ready {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "active instance PlayerWindowAction::Screenshot should dispatch take_screenshot and emit a Danger toast"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    vcx.run_until_parked();
    assert!(screenshots_dir.exists());
    h.view.update(vcx, |view, cx| {
        let items = view.toast_overlay.read(cx).items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, crate::components::toast::ToastKind::Danger);
    });

    h.shutdown(vcx);
}

/// SV-OVM-01: `YtbPlayer` カード追加時の自動 `refresh_audio_devices` 抑止、
/// `apply_language` / `resync` 相当経路での `overlay_meta_sync` 同期（`Mpv` 非対象）、
/// および `PlayerClosed` でのキャッシュ解放を `ShellView` 統合経路で検証する。
#[gpui::test]
fn sv_ovm_01_ytb_player_skips_auto_audio_refresh_and_syncs_overlay_meta(cx: &mut TestAppContext) {
    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let make_state = |instance_id: u32, backend: ytb_core::model::PlayerBackend| PlayerState {
        instance_id,
        video_id: "tw:vod:123456789".to_string(),
        pause: false,
        position: 0.0,
        duration: 60.0,
        fps: 30.0,
        state: PlayStatus::Playing,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "Test".to_string(),
        format: String::new(),
        audio_device: "auto".to_string(),
        sub_tracks: Vec::new().into(),
        sid: "no".to_string(),
        is_live: false,
        backend,
    };

    let ytb_id = 101;
    let mpv_id = 102;
    h.view.update(vcx, |view, cx| {
        let _ = view.upsert_player_state(
            make_state(ytb_id, ytb_core::model::PlayerBackend::YtbPlayer),
            cx,
        );
        // 1) YtbPlayer のみの追加では自動音声デバイス列挙が起動しない
        assert_eq!(view.audio_devices_req, 0);
        assert!(!view.audio_devices_loading);

        // 2) 初回同期で YtbPlayer の完全スナップショット（ja / 4 プリセット / none / true）がキャッシュ済みになっている
        let expected_q_ja = super::player::build_overlay_quality_options(Language::Ja, "", None);
        let expected_q_en = super::player::build_overlay_quality_options(Language::En, "", None);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_q_ja,
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());

        // 3) apply_language(En) で YtbPlayer のみが en へ更新される（Mpv は非対象）
        let theme = view.theme;
        view.cards.insert(
            mpv_id,
            super::PlayerCardEntry {
                state: make_state(mpv_id, ytb_core::model::PlayerBackend::Mpv),
                seek_bar: Some(cx.new(|cx| {
                    crate::components::seek_bar::SeekBar::new(cx, theme, Language::Ja, false)
                })),
                channel: None,
                channel_video_id: String::new(),
                channel_req: 0,
                subscribing: false,
                desc_open: false,
                desc_loading: false,
                desc_text: None,
                desc_parsed: None,
                desc_error: None,
                desc_req: 0,
                desc_video_id: String::new(),
                related: crate::components::related_panel::RelatedPanelState::new_with_scrollbar(
                    cx,
                ),
            },
        );
        view.apply_language(Language::En, cx);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: expected_q_en.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());
        assert!(!view.overlay_meta_sync.remove(mpv_id));

        // 4) lag 復帰相当: clear 後に状態無変化の upsert_player_state が早期復帰しても
        //    sync_overlay_meta_for_active_cards で全生存 YtbPlayer が再同期される
        view.overlay_meta_sync.clear();
        let _ = view.upsert_player_state(
            make_state(ytb_id, ytb_core::model::PlayerBackend::YtbPlayer),
            cx,
        );
        view.sync_overlay_meta_for_active_cards(None, cx);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: expected_q_en,
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());

        // 5) PlayerClosed でキャッシュエントリが解放される
        let _ = view.handle_core_event(
            &AppEvent::PlayerClosed {
                instance_id: ytb_id,
            },
            cx,
        );
        assert!(!view.overlay_meta_sync.remove(ytb_id));
    });

    vcx.run_until_parked();
    h.shutdown(vcx);
}

/// SV-P3-01: Phase 3 差分同期接点（`SettingsChanged` の早期 `return true;` 2 分岐・
/// `refresh_custom_quality_format`・`cycle_player_loop`）と
/// `PlayerWindowAction` 4 種（未登録無視・`CycleLoop`・`CopyLink`・`AddBookmark` 可否）を検証する。
#[gpui::test]
fn sv_p3_01_overlay_meta_sync_triggers_and_player_window_actions(cx: &mut TestAppContext) {
    use ytb_core::ports::{AppEvent, PlayerWindowAction};

    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let ytb_id = 401u32;
    let live_id = 402u32;
    let make_state = |instance_id: u32, video_id: &str, is_live: bool| PlayerState {
        instance_id,
        video_id: video_id.to_string(),
        pause: false,
        position: 42.0,
        duration: if is_live { 0.0 } else { 120.0 },
        fps: 30.0,
        state: PlayStatus::Playing,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "Phase 3 Test".to_string(),
        format: String::new(),
        audio_device: "auto".to_string(),
        sub_tracks: Vec::new().into(),
        sid: "no".to_string(),
        is_live,
        backend: ytb_core::model::PlayerBackend::YtbPlayer,
    };

    h.view.update(vcx, |view, cx| {
        view.audio_devices_loaded = true;
        let _ = view.upsert_player_state(make_state(ytb_id, "jNQXAC9IVRw", false), cx);
        let _ = view.upsert_player_state(make_state(live_id, "tw:live:shroud", true), cx);

        // 1) SettingsChanged(SETTING_QUALITY_CUSTOM_FORMAT): 早期 return true 前に同期される
        let custom1 = "bv*[height<=720]+ba";
        let notify = view.handle_core_event(
            &AppEvent::SettingsChanged(ytb_core::model::SettingChanged {
                key: ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT.to_string(),
                value: custom1.to_string(),
            }),
            cx,
        );
        assert!(notify);
        let expected_c1 =
            super::player::build_overlay_quality_options(Language::Ja, "", Some(custom1));
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c1.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());
        // Twitch ライブは can_bookmark == false、can_chat_popout == true
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                live_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c1,
                    loop_mode: "none".to_string(),
                    can_bookmark: false,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 2) SettingsChanged(SETTING_QUALITY_FORMAT, カスタム値): 早期 return true 前に同期される
        let custom2 = "bv*[height<=480]+ba";
        let notify = view.handle_core_event(
            &AppEvent::SettingsChanged(ytb_core::model::SettingChanged {
                key: ytb_core::yt::SETTING_QUALITY_FORMAT.to_string(),
                value: custom2.to_string(),
            }),
            cx,
        );
        assert!(notify);
        let expected_c2 =
            super::player::build_overlay_quality_options(Language::Ja, "", Some(custom2));
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c2.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 3) PlayerWindowAction::CycleLoop: 未登録は無視、稼働中は loop_mode 巡回 + 同期
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: 9999,
                action: PlayerWindowAction::CycleLoop,
            },
            cx,
        ));
        assert_eq!(
            view.queue_store.loop_mode(9999),
            crate::logic::queue::LoopMode::None
        );
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::CycleLoop,
            },
            cx,
        ));
        assert_eq!(
            view.queue_store.loop_mode(ytb_id),
            crate::logic::queue::LoopMode::All
        );
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c2.clone(),
                    loop_mode: "all".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 4) PlayerWindowAction::CopyLink: 未登録はトーストなし、稼働中は成功トースト送出
        let initial_toasts = view.toast_overlay.read(cx).items().len();
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: 9999,
                action: PlayerWindowAction::CopyLink,
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), initial_toasts);
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::CopyLink,
            },
            cx,
        ));
        assert_eq!(
            view.toast_overlay.read(cx).items().len(),
            initial_toasts + 1
        );
    });

    // enqueue_arm が未登録インスタンスの NoSuchInstance で on_arm_error へ落ちると
    // loop_mode が None へ巻き戻り、overlay_meta_sync も "none" へ追従する。
    let arm_err_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let rolled_back = h.view.update(vcx, |view, _| {
            view.queue_store.loop_mode(ytb_id) == crate::logic::queue::LoopMode::None
        });
        if rolled_back {
            break;
        }
        assert!(
            std::time::Instant::now() < arm_err_deadline,
            "on_arm_error should roll back loop_mode to None for unregistered instance"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.view.update(vcx, |view, _| {
        let expected_c2 = super::player::build_overlay_quality_options(
            Language::Ja,
            "",
            Some("bv*[height<=480]+ba"),
        );
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c2,
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());
    });

    // 5) refresh_custom_quality_format 完了時に overlay_meta_sync が更新される
    let custom3 = "bv*[height<=360]+ba";
    h.db.setting_set(ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT, custom3)
        .expect("set custom quality");
    h.view.update(vcx, |view, cx| {
        view.refresh_custom_quality_format(cx);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let synced = h.view.update(vcx, |view, _| {
            view.custom_quality_format.as_deref() == Some(custom3)
        });
        if synced {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "refresh_custom_quality_format should complete"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.view.update(vcx, |view, _| {
        let expected_c3 =
            super::player::build_overlay_quality_options(Language::Ja, "", Some(custom3));
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_c3,
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());
    });

    // 6) PlayerWindowAction::AddBookmark: Twitch ライブは防御で無視、YouTube は DB 保存
    h.view.update(vcx, |view, cx| {
        let toasts_before = view.toast_overlay.read(cx).items().len();
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: live_id,
                action: PlayerWindowAction::AddBookmark,
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), toasts_before);
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::AddBookmark,
            },
            cx,
        ));
    });
    let bm_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let count =
            h.db.bookmark_list()
                .expect("bookmark list")
                .iter()
                .filter(|b| b.video_id == "jNQXAC9IVRw")
                .count();
        if count == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < bm_deadline,
            "YouTube PlayerWindowAction::AddBookmark should persist bookmark"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(h
        .db
        .bookmark_list()
        .expect("twitch bookmark list")
        .iter()
        .all(|b| b.video_id != "tw:live:shroud"));

    // 7) PlayerWindowAction::SetQuality: 未登録・不正 format は無視、登録済み正常値は PlayerAction::Quality 経路へ入る
    h.view.update(vcx, |view, cx| {
        let toasts_before = view.toast_overlay.read(cx).items().len();
        let too_long = "a".repeat(ytb_core::model::MAX_SETTING_VALUE_LEN + 1);
        for bad_fmt in ["", "   ", "bv*\n+ba", too_long.as_str()] {
            assert!(!view.handle_core_event(
                &AppEvent::PlayerWindowAction {
                    instance_id: ytb_id,
                    action: PlayerWindowAction::SetQuality {
                        format: bad_fmt.to_string(),
                    },
                },
                cx,
            ));
        }
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: 9999,
                action: PlayerWindowAction::SetQuality {
                    format: "bv*+ba/b".to_string(),
                },
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), toasts_before);
    });
    vcx.run_until_parked();
    h.view.update(vcx, |view, cx| {
        let danger_count = view
            .toast_overlay
            .read(cx)
            .items()
            .iter()
            .filter(|item| item.kind == crate::components::toast::ToastKind::Danger)
            .count();
        assert_eq!(
            danger_count, 0,
            "unregistered or invalid SetQuality must not dispatch PlayerAction::Quality"
        );
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::SetQuality {
                    format: "bv*+ba/b".to_string(),
                },
            },
            cx,
        ));
    });
    let q_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let toasted = h.view.update(vcx, |view, cx| {
            view.toast_overlay
                .read(cx)
                .items()
                .iter()
                .any(|item| item.kind == crate::components::toast::ToastKind::Danger)
        });
        if toasted {
            break;
        }
        assert!(
            std::time::Instant::now() < q_deadline,
            "active instance PlayerWindowAction::SetQuality should dispatch players.control(Quality)"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // 8) 連続更新はインスタンス別に直列化・マージされ、完了後は pending/in_flight が空になる
    h.view.update(vcx, |view, cx| {
        view.overlay_meta_pending.clear();
        view.overlay_meta_in_flight.insert(ytb_id);
        let _ = view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::CycleLoop,
            },
            cx,
        );
        let _ = view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_id,
                action: PlayerWindowAction::CycleLoop,
            },
            cx,
        );
        view.apply_language(Language::En, cx);
        let merged = view
            .overlay_meta_pending
            .get(&ytb_id)
            .expect("merged pending overlay meta");
        assert_eq!(merged.loop_mode.as_deref(), Some("one"));
        assert_eq!(merged.lang.as_deref(), Some("en"));
        assert!(merged.quality_options.is_some());
        view.overlay_meta_in_flight.remove(&ytb_id);
        view.sync_overlay_meta_for_active_cards(None, cx);
        let _ = view.handle_core_event(
            &AppEvent::SettingsChanged(ytb_core::model::SettingChanged {
                key: ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT.to_string(),
                value: "bv*\n+ba".to_string(),
            }),
            cx,
        );
        let bad_free =
            super::player::build_overlay_quality_options(Language::En, "", Some("bv*\n+ba"));
        assert_eq!(bad_free.len(), crate::logic::format::QUALITY_PRESETS.len());
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_id,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: bad_free,
                    loop_mode: "one".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());
    });
    let drain_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        vcx.run_until_parked();
        let drained = h.view.update(vcx, |view, _| {
            !view.overlay_meta_in_flight.contains(&ytb_id)
                && !view.overlay_meta_pending.contains_key(&ytb_id)
        });
        if drained {
            break;
        }
        assert!(
            std::time::Instant::now() < drain_deadline,
            "overlay_meta queue should drain completely"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    h.shutdown(vcx);
}

/// SV-ADEV-01: `Mpv` カード不在時に `player.backend = "ytb-player"` の設定保存や
/// インポート後再同期を実行しても、音声出力デバイスの非同期列挙を起動せず
/// キャッシュ破棄と進行中リクエスト無効化のみ行うことを検証する。
#[gpui::test]
fn sv_adev_01_backend_save_and_import_without_mpv_skip_audio_refresh(cx: &mut TestAppContext) {
    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let ytb_id = 301u32;
    let ytb_state = PlayerState {
        instance_id: ytb_id,
        video_id: "tw:vod:123456789".to_string(),
        pause: false,
        position: 0.0,
        duration: 60.0,
        fps: 30.0,
        state: PlayStatus::Playing,
        volume: 100.0,
        mute: false,
        speed: 1.0,
        media_title: "Test".to_string(),
        format: String::new(),
        audio_device: "auto".to_string(),
        sub_tracks: Vec::new().into(),
        sid: "no".to_string(),
        is_live: false,
        backend: ytb_core::model::PlayerBackend::YtbPlayer,
    };

    let seed_stale_audio_cache = |view: &mut ShellView| {
        view.audio_devices = vec![ytb_core::model::AudioDevice {
            name: "stale-dev".to_string(),
            description: "Stale Device".to_string(),
        }];
        view.audio_devices_loaded = true;
        view.audio_devices_loading = true;
        view.audio_devices_req
    };

    // 1) 稼働中 Mpv カードがない状態で player.backend = "ytb-player" を保存
    let req_before_save = h.view.update(vcx, |view, cx| {
        let _ = view.upsert_player_state(ytb_state.clone(), cx);
        assert!(view
            .cards
            .values()
            .all(|e| e.state.backend == ytb_core::model::PlayerBackend::YtbPlayer));
        view.settings.initialized = true;
        view.settings.loading = false;
        view.settings.saving = false;
        view.settings.saved_snapshot.player_backend = "mpv".to_string();
        view.settings.form.player_backend = "ytb-player".to_string();
        let req_before = seed_stale_audio_cache(view);
        view.settings_save(None, cx);
        assert!(
            view.settings.saving,
            "player.backend の保存タスクが開始されること"
        );
        req_before
    });
    wait_until(vcx, Duration::from_secs(5), |cx| {
        h.view.read_with(cx, |view, _| !view.settings.saving)
    });
    vcx.run_until_parked();
    h.view.update(vcx, |view, cx| {
        assert_eq!(view.settings.saved_snapshot.player_backend, "ytb-player");
        assert_eq!(
            view.db
                .setting_get(ytb_core::mpv::SETTING_PLAYER_BACKEND)
                .expect("player.backend read")
                .as_deref(),
            Some("ytb-player")
        );
        assert!(view.audio_devices.is_empty());
        assert!(!view.audio_devices_loaded);
        assert!(!view.audio_devices_loading);
        assert_eq!(view.audio_devices_req, req_before_save.wrapping_add(1));
        assert!(view
            .toast_overlay
            .read(cx)
            .items()
            .iter()
            .all(|item| item.kind != crate::components::toast::ToastKind::Warn));
    });

    // 2) 過去に Mpv 取得済み (audio_devices_loaded = true) でも Mpv カード不在ならインポート後再取得しない
    let req_before_import = h.view.update(vcx, |view, cx| {
        let req_before = seed_stale_audio_cache(view);
        view.settings_handle_imported(cx);
        assert!(view.audio_devices.is_empty());
        assert!(!view.audio_devices_loaded);
        assert!(!view.audio_devices_loading);
        assert_eq!(view.audio_devices_req, req_before.wrapping_add(1));
        req_before
    });
    vcx.run_until_parked();
    h.view.update(vcx, |view, cx| {
        assert!(view.audio_devices.is_empty());
        assert!(!view.audio_devices_loaded);
        assert!(!view.audio_devices_loading);
        assert_eq!(view.audio_devices_req, req_before_import.wrapping_add(1));
        assert!(view
            .toast_overlay
            .read(cx)
            .items()
            .iter()
            .all(|item| item.kind != crate::components::toast::ToastKind::Warn));
    });

    h.shutdown(vcx);
}

/// P4-GPUI-INT-01: `AppEvent::SponsorSegments`（先着・後着・別動画無視）、設定切替、言語切替、
/// 動画切替クリア、`can_chat_popout` 動画種別判定、`PlayerWindowAction::ChatPopout` 配送、
/// および `YtbPlayer` の `seek_bar.is_none()` / `Mpv` の `seek_bar.is_some()` を結合検証する。
#[gpui::test]
fn p4_gpui_int_01_sponsor_sync_chat_popout_and_optional_seek_bar(cx: &mut TestAppContext) {
    let (h, vcx) = TestShellHarness::build(cx, None, None);
    let make_state =
        |instance_id: u32, video_id: &str, backend: ytb_core::model::PlayerBackend| PlayerState {
            instance_id,
            video_id: video_id.to_string(),
            pause: false,
            position: 10.0,
            duration: 120.0,
            fps: 30.0,
            state: PlayStatus::Playing,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: "P4 Test".to_string(),
            format: String::new(),
            audio_device: "auto".to_string(),
            sub_tracks: Vec::new().into(),
            sid: "no".to_string(),
            is_live: false,
            backend,
        };
    let sample_ev = |instance_id: u32, video_id: &str| {
        AppEvent::SponsorSegments(ytb_core::model::SegmentsPayload {
            instance_id,
            video_id: video_id.to_string(),
            segments: vec![ytb_core::model::SegmentInfo {
                category: "sponsor".to_string(),
                start: 10.0,
                end: 25.0,
                action: "skip",
            }],
        })
    };
    let ytb_early = 301;
    let ytb_late = 302;
    let mpv_id = 303;

    h.view.update(vcx, |view, cx| {
        view.audio_devices_loaded = true;
        // 1) SponsorSegments 先着 → YtbPlayer カード生成時に同期され seek_bar は None
        let _ = view.handle_core_event(&sample_ev(ytb_early, "jNQXAC9IVRw"), cx);
        let _ = view.upsert_player_state(
            make_state(
                ytb_early,
                "jNQXAC9IVRw",
                ytb_core::model::PlayerBackend::YtbPlayer,
            ),
            cx,
        );
        assert!(view.cards.get(&ytb_early).unwrap().seek_bar.is_none());
        let expected_q_ja = super::player::build_overlay_quality_options(Language::Ja, "", None);
        let expected_seg_ja = vec![ytb_core::mpv::OverlaySponsorSegment {
            start: 10.0,
            end: 25.0,
            color_rgb: 0x00D400,
            label: "広告・提供読み (スキップ)".to_string(),
        }];
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_early,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_q_ja.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: expected_seg_ja.clone(),
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 2) SponsorSegments 後着（一致）→ 同期され、別動画は無視される
        let _ = view.upsert_player_state(
            make_state(
                ytb_late,
                "tw:vod:555",
                ytb_core::model::PlayerBackend::YtbPlayer,
            ),
            cx,
        );
        assert!(view.cards.get(&ytb_late).unwrap().seek_bar.is_none());
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_late,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_q_ja.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());
        let _ = view.handle_core_event(&sample_ev(ytb_late, "OTHER_VID"), cx);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_late,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_q_ja.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());
        let _ = view.handle_core_event(&sample_ev(ytb_late, "tw:vod:555"), cx);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_late,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "ja".to_string(),
                    quality_options: expected_q_ja.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: expected_seg_ja,
                    can_chat_popout: false,
                },
            )
            .is_none());

        // 3) apply_language(En) で区間ラベルも英語へ再同期される
        view.apply_language(Language::En, cx);
        let expected_q_en = super::player::build_overlay_quality_options(Language::En, "", None);
        let expected_seg_en = vec![ytb_core::mpv::OverlaySponsorSegment {
            start: 10.0,
            end: 25.0,
            color_rgb: 0x00D400,
            label: "Ads & sponsored segments (Skip)".to_string(),
        }];
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_early,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: expected_q_en.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: expected_seg_en,
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 4) apply_sponsor_show_segments(false) で空配列へ同期される
        view.apply_sponsor_show_segments(false, cx);
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_early,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: expected_q_en.clone(),
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: true,
                },
            )
            .is_none());

        // 5) 動画切替（show_segments=true に戻しても前動画の区間帯はクリアされ、can_chat_popout も更新）
        view.apply_sponsor_show_segments(true, cx);
        let _ = view.upsert_player_state(
            make_state(
                ytb_early,
                "tw:vod:777",
                ytb_core::model::PlayerBackend::YtbPlayer,
            ),
            cx,
        );
        assert!(view
            .overlay_meta_sync
            .prepare_update(
                ytb_early,
                crate::logic::overlay_meta::OverlayMetaSnapshot {
                    lang: "en".to_string(),
                    quality_options: expected_q_en,
                    loop_mode: "none".to_string(),
                    can_bookmark: true,
                    sponsor_segments: Vec::new(),
                    can_chat_popout: false,
                },
            )
            .is_none());

        // 6) Mpv カードのみ seek_bar が Some になる
        let _ = view.upsert_player_state(
            make_state(mpv_id, "jNQXAC9IVRw", ytb_core::model::PlayerBackend::Mpv),
            cx,
        );
        assert!(view.cards.get(&mpv_id).unwrap().seek_bar.is_some());

        // 7) PlayerWindowAction::ChatPopout: チャット非対応動画はエラートーストで拒否される
        let toasts_before = view.toast_overlay.read(cx).items().len();
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_early,
                action: ytb_core::ports::PlayerWindowAction::ChatPopout,
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), toasts_before + 1);
    });

    // 8) PlayerWindowAction::ChatPopout: チャット対応動画（YouTube）は open_chat_popup 成功経路へ進む
    let ytb_chat_id = 304;
    h.rt.block_on(
        h.players
            .insert_dummy_test_player(ytb_chat_id, "jNQXAC9IVRw"),
    );
    h.view.update(vcx, |view, cx| {
        let _ = view.upsert_player_state(
            make_state(
                ytb_chat_id,
                "jNQXAC9IVRw",
                ytb_core::model::PlayerBackend::YtbPlayer,
            ),
            cx,
        );
        let toasts_before = view.toast_overlay.read(cx).items().len();
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_chat_id,
                action: ytb_core::ports::PlayerWindowAction::ChatPopout,
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), toasts_before);
        assert!(view.chat_popup_opening.contains("jNQXAC9IVRw"));
    });

    vcx.run_until_parked();
    wait_until(vcx, Duration::from_secs(5), |vcx| {
        h.view.read_with(vcx, |view, _| {
            !view.chat_popup_opening.contains("jNQXAC9IVRw")
        })
    });
    h.view.update(vcx, |view, cx| {
        assert!(
            view.has_open_chat_popup("jNQXAC9IVRw"),
            "PlayerWindowAction::ChatPopout でチャットポップアップが開かれること"
        );
        // 既存ポップアップ開状態での再送もトーストエラーを出さず正常処理される
        let toasts_before = view.toast_overlay.read(cx).items().len();
        assert!(!view.handle_core_event(
            &AppEvent::PlayerWindowAction {
                instance_id: ytb_chat_id,
                action: ytb_core::ports::PlayerWindowAction::ChatPopout,
            },
            cx,
        ));
        assert_eq!(view.toast_overlay.read(cx).items().len(), toasts_before);
        assert!(view.has_open_chat_popup("jNQXAC9IVRw"));
    });
    h.shutdown(vcx);
}
