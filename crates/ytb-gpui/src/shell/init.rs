//! `ShellView` の初期化（`ShellView::new`）およびイベントバス遅延時の全状態再同期。
//!
//! 兄弟モジュールへの直接参照を避け、親 `shell/mod.rs` の共通型および `impl ShellView` メソッド経由で連携する。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{AppContext, Context, Focusable, ScrollHandle, UniformListScrollHandle, Window};
use tokio::sync::broadcast;
use ytb_core::deps::{setup_deps_shown_enabled, SETTING_SETUP_DEPS_SHOWN};
use ytb_core::sponsor::SETTING_SHOW_SEGMENTS;
use ytb_core::util::setting_off_disabled;
use ytb_core::yt;

use crate::components::scrollbar::{AutoScrollController, ScrollablePane, VerticalScrollbarView};
use crate::components::text_input::{TextInput, TextInputEvent};
use crate::components::toast::{ToastActionCb, ToastOverlayView};
use crate::components::video_context_menu::ContextMenuSource;
use crate::components::video_row::ThumbnailTracker;
use crate::i18n::t;
use crate::image_cache::make_thumbnail_decoder;
use crate::logic::ab::AbStore;
use crate::logic::bookmark::BookmarkEditState;
use crate::logic::deeplink::SeqDeduper;
use crate::logic::queue::{QueueStore, SavePlaylistInputState};
use crate::logic::settings::{
    ui_confirm_unsaved_enabled, UnsavedLeaveModalFocusState, SETTING_UI_CONFIRM_UNSAVED,
};
use crate::logic::settings_mgmt::NoticeHistoryStore;
use crate::logic::updater::{UpdateModalFocusState, UpdateState};
use crate::pages::feed::FeedPageState;
use crate::pages::library::LibraryPageState;
use crate::pages::search::SearchPageState;
use crate::pages::settings::SettingsPageState;
use crate::theme::{Theme, UiFontGlobal};

use super::{NavTab, ShellInit, ShellView};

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
        sub_settings_input!(settings_page.deno_path_input, |this: &mut Self, v| {
            this.settings.form.deno_path = v;
        });
        sub_settings_input!(settings_page.po_token_input, |this: &mut Self, v| {
            this.settings.form.po_token = v;
        });
        sub_settings_input!(settings_page.youtube_api_key_input, |this: &mut Self, v| {
            this.settings.form.youtube_api_key = v;
            this.settings.invalidate_ytapi_test();
        });
        sub_settings_input!(
            settings_page.twitch_client_id_input,
            |this: &mut Self, v| {
                this.settings.form.twitch_client_id = v;
            }
        );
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
            let overlay = cx.new(|_| ToastOverlayView::new(5, theme, Some(on_action)));
            overlay.update(cx, |v, cx| v.set_lang(init.initial_lang, cx));
            overlay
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

        let twitch_auth = init.twitch_auth;
        let twitch_session = init.twitch_session;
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
            twitch_auth,
            twitch_session,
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
            deps_install: crate::logic::deps_install::DepsInstallState::new(),
            deps_install_cancel: None,
            deps_overrides: crate::logic::deps_install::ManagedToolOverrides::default(),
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
            smtc_sync: crate::logic::smtc::SmtcMetaSyncCache::new(),
            overlay_meta_sync: crate::logic::overlay_meta::OverlayMetaSyncCache::new(),
            overlay_meta_pending: HashMap::new(),
            overlay_meta_in_flight: HashSet::new(),
            player_switch_in_flight: HashSet::new(),
            bookmarks: Vec::new(),
            bookmarks_req: 0,
            bookmark_edit: BookmarkEditState::default(),
            bookmark_label_input,
            live_waits: Vec::new(),
            live_wait_ids: HashSet::new(),
            live_waits_req: 0,
            tz_offset_minutes,
            context_menu: super::new_context_menu(context_menu_input),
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
            queue_items_scroll_handle: UniformListScrollHandle::new(),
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
            m6_bench: Self::init_m6_bench_state(isolated_perf),
            ui_frame_perf: init.ui_frame_perf,
            toast_overlay,
            notice_history: NoticeHistoryStore::default(),
            nav_tab_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            dropdown_focus: cx.focus_handle().tab_stop(false),
            dropdown_scroll_handle: ScrollHandle::new(),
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
                    let coalesced = super::coalesce_core_event_batch(batch);
                    if this
                        .update(cx, |view, cx| {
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
                        })
                        .is_err()
                    {
                        break;
                    }
                    if closed {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    if this
                        .update(cx, |view, cx| {
                            view.resync_after_event_bus_lag(skipped, cx);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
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
        // 遅延で PlayerEnded / PlayerClosed / PlayerRestarted が欠落し得るため、
        // 生存インスタンスの再送と終了済みエントリの破棄を兼ねて同期前に全消去する。
        self.smtc_sync.clear();
        self.overlay_meta_sync.clear();
        self.overlay_meta_pending.clear();
        self.apply_queue_effects(q_fx, cx);
        for state in live {
            let _ = self.upsert_player_state(state, cx);
        }
        self.sync_overlay_meta_for_active_cards(None, cx);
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
        } else {
            self.feed.reset_show_shorts_tracking_and_invalidate();
        }
        if self.active_tab == NavTab::Library {
            self.library_refresh_all(cx);
        }
    }
}
