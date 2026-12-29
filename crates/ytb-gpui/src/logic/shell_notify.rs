//! `ShellView` の通知判定（`player://state`・コアイベント）の純粋ロジック。
//!
//! 兄弟 `logic/` サブモジュールおよび GPUI 型へ一切依存せず、
//! タブ × 統合キューパネル表示面の直積を含む通知決定表を単体テストで検証する。

/// `ShellView` の主要ナビゲーションタブ（`shell::NavTab` 非依存の鏡像列挙型）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellTab {
    Play,
    Feed,
    Search,
    Library,
    Settings,
}

impl ShellTab {
    /// 全 5 タブの網羅検証用テーブル。
    #[cfg(test)]
    pub const ALL: [Self; 5] = [
        Self::Play,
        Self::Feed,
        Self::Search,
        Self::Library,
        Self::Settings,
    ];
}

/// 統合 `QueuePanel` の表示面（`logic::queue::QueuePanelSideTab` 非依存の鏡像列挙型）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuePanelSurface {
    /// パネル閉鎖中。
    Closed,
    /// キュー一覧表示中（`panel_open && panel_side_tab.is_none()`）。
    QueueList,
    /// ライブ待機タブ表示中。
    Waits,
    /// ブックマークタブ表示中。
    Bookmarks,
}

impl QueuePanelSurface {
    /// 全 4 表示面の網羅検証用テーブル。
    #[cfg(test)]
    pub const ALL: [Self; 4] = [Self::Closed, Self::QueueList, Self::Waits, Self::Bookmarks];

    /// キュー一覧が実際に画面上へ表示されているか返す。
    pub const fn is_queue_list_visible(self) -> bool {
        matches!(self, Self::QueueList)
    }
}

/// `player://state` 受信時に `ShellView::cx.notify()` が必要かを判定するための入力スナップショット。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayerStateNotifyInput {
    pub active_tab: ShellTab,
    pub queue_surface: QueuePanelSurface,
    /// 該当 `instance_id` のカードが今回新規作成されたか。
    pub is_new_card: bool,
    /// 既存カードの `PlayerState` が前回と完全に同一だったか（早期復帰経路）。
    pub state_unchanged: bool,
    /// 既存カードの表示項目（整数秒・一時停止・タイトル等）が変化したか。
    pub display_changed: bool,
    /// チャットパネルの表示有無が変化したか。
    pub chat_panel_changed: bool,
    /// `apply_player_media_title_to_queue` によりキュー一覧のタイトルが実更新されたか。
    ///
    /// キュー一覧（`QueuePanelSurface::QueueList`）が非表示の間は実更新されないため通知対象にならない。
    pub queue_title_changed: bool,
}

/// `player://state` 処理後に `ShellView::cx.notify()` を呼ぶべきか判定する。
///
/// - 新規カード作成時は `/play` 表示中、またはキュー一覧表示中にタイトル補完が発生したときのみ通知する。
/// - 既存カードかつ状態不変時は早期復帰経路として `/play` 表示中かつチャットパネル変化時のみ通知する
///   （`display_changed` / `queue_title_changed` は見ない）。
/// - 既存カードかつ状態変化時は `/play` 表示中の表示/チャット変化、またはキュー一覧表示中のタイトル更新時に通知する。
pub const fn should_notify_shell_on_player_state(input: PlayerStateNotifyInput) -> bool {
    let on_play_tab = matches!(input.active_tab, ShellTab::Play);
    let queue_title_visible_update =
        input.queue_surface.is_queue_list_visible() && input.queue_title_changed;
    if input.is_new_card {
        return on_play_tab || queue_title_visible_update;
    }
    if input.state_unchanged {
        return on_play_tab && input.chat_panel_changed;
    }
    (on_play_tab && (input.display_changed || input.chat_panel_changed))
        || queue_title_visible_update
}

/// `AppEvent` の種別（`ytb_core::ports::AppEvent` から抽出した通知判定用分類）。
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreEventKind {
    OpenUrl,
    PlayerState,
    PlayerEnded,
    PlayerClosed,
    PlayerRestarted,
    LiveWaitChanged,
    LibraryPlaylistsChanged,
    FeedNewItems,
    FeedStatus,
    FeedKindUpdated,
    FeedReadUpdated,
    LiveWaitStatus,
    SponsorSegments,
    SponsorSkipped,
    ChatMessage,
    ChatStatus,
    ChatReset,
    ChatOpenPanel,
    SettingsChanged { notifies_shell: bool },
}

/// コアイベント受信時のトースト送出方針（イベントハンドラが直接送出するもの）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventToastPolicy {
    /// 直接は送出しない（非同期再読込タスク側の失敗トーストは呼び出し先の責務）。
    None,
    /// 常に送出する。
    Always,
    /// 条件付きで送出する（エラー種別・ループ設定・チャット警告レベル・ディープリンク結果等）。
    Conditional,
}

/// 単一コアイベント処理に伴う `ShellView` の UI 副作用計画。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreEventUiEffect {
    /// `handle_core_event` の戻り値として `ShellView::cx.notify()` を要求するか。
    ///
    /// - `PlayerState` は [`should_notify_shell_on_player_state`] へ委譲するためここでは `false`。
    /// - 委譲先ハンドラや非同期タスク内部で直接 `cx.notify()` を呼ぶもの（`LibraryPlaylistsChanged`・
    ///   `ChatOpenPanel`・子ビュー更新等）は戻り値契約に含めない。
    pub notify_shell: bool,
    /// フィード一覧の再読込を実行するか。
    pub reload_feed: bool,
    /// イベントハンドラが直接送出するトースト通知の方針。
    ///
    /// `OpenUrl` は `Unsupported` とディープリンク完了ハンドラを含めて `Conditional` とする。
    /// 一覧再読込（`feed_load_items`・`refresh_live_waits`・`library_refresh_playlists`）の
    /// 失敗トーストは各非同期タスク側の責務とし、ここでは `None` と扱う。
    pub toast: EventToastPolicy,
}

/// コアイベント種別と現在のタブから `ShellView` の UI 副作用を計画する。
pub const fn plan_core_event_ui_effect(
    kind: CoreEventKind,
    active_tab: ShellTab,
) -> CoreEventUiEffect {
    let on_feed_tab = matches!(active_tab, ShellTab::Feed);
    match kind {
        CoreEventKind::OpenUrl => CoreEventUiEffect {
            notify_shell: false,
            reload_feed: false,
            toast: EventToastPolicy::Conditional,
        },
        CoreEventKind::PlayerState => CoreEventUiEffect {
            notify_shell: false,
            reload_feed: false,
            toast: EventToastPolicy::None,
        },
        CoreEventKind::PlayerEnded => CoreEventUiEffect {
            notify_shell: true,
            reload_feed: false,
            toast: EventToastPolicy::Conditional,
        },
        CoreEventKind::PlayerClosed => CoreEventUiEffect {
            notify_shell: true,
            reload_feed: false,
            toast: EventToastPolicy::None,
        },
        CoreEventKind::PlayerRestarted
        | CoreEventKind::LiveWaitStatus
        | CoreEventKind::SponsorSkipped => CoreEventUiEffect {
            notify_shell: false,
            reload_feed: false,
            toast: EventToastPolicy::Always,
        },
        CoreEventKind::FeedNewItems => {
            if on_feed_tab {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: true,
                    toast: EventToastPolicy::Always,
                }
            } else {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            }
        }
        CoreEventKind::FeedStatus => {
            if on_feed_tab {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::Always,
                }
            } else {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            }
        }
        CoreEventKind::FeedKindUpdated | CoreEventKind::FeedReadUpdated => {
            if on_feed_tab {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: true,
                    toast: EventToastPolicy::None,
                }
            } else {
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            }
        }
        CoreEventKind::SettingsChanged { notifies_shell } => CoreEventUiEffect {
            notify_shell: notifies_shell,
            reload_feed: false,
            toast: EventToastPolicy::None,
        },
        CoreEventKind::ChatStatus => CoreEventUiEffect {
            notify_shell: false,
            reload_feed: false,
            // `handle_chat_status` が `status.level != "info"` のときのみトーストを送出する
            toast: EventToastPolicy::Conditional,
        },
        CoreEventKind::LiveWaitChanged
        | CoreEventKind::LibraryPlaylistsChanged
        | CoreEventKind::SponsorSegments
        | CoreEventKind::ChatMessage
        | CoreEventKind::ChatReset
        | CoreEventKind::ChatOpenPanel => CoreEventUiEffect {
            notify_shell: false,
            reload_feed: false,
            toast: EventToastPolicy::None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SN-01: 5 タブ × 4 統合キュー表示面の直積で `player://state` 通知判定を検証する。
    #[test]
    fn sn_01_player_state_notify_5x4_cartesian_product() {
        for tab in ShellTab::ALL {
            let on_play = tab == ShellTab::Play;
            for surface in QueuePanelSurface::ALL {
                let queue_visible = surface == QueuePanelSurface::QueueList;

                // 新規カード・キュータイトル更新なし
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: true,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed: false,
                    }),
                    on_play,
                    "new card without queue title update: tab={tab:?}, surface={surface:?}"
                );

                // 既存カード・表示変化のみ
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: true,
                        chat_panel_changed: false,
                        queue_title_changed: false,
                    }),
                    on_play,
                    "display changed: tab={tab:?}, surface={surface:?}"
                );

                // 既存カード・チャットパネル変化のみ
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: true,
                        queue_title_changed: false,
                    }),
                    on_play,
                    "chat panel changed: tab={tab:?}, surface={surface:?}"
                );

                // 既存カード・キュータイトル更新のみ
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed: true,
                    }),
                    queue_visible,
                    "queue title changed: tab={tab:?}, surface={surface:?}"
                );

                // 既存カード・変化なし（キュー非表示含む）
                assert!(
                    !should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed: false,
                    }),
                    "no change: tab={tab:?}, surface={surface:?}"
                );
            }
        }
    }

    /// SN-02: 非 `/play` タブでキュータイトル更新以外の要因が通知を発火せず、`QueueList` 表示中のみ通知する。
    #[test]
    fn sn_02_off_play_tab_notifies_only_for_visible_queue_list_title_update() {
        for tab in ShellTab::ALL {
            if tab == ShellTab::Play {
                continue;
            }
            for surface in QueuePanelSurface::ALL {
                assert!(
                    !should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: true,
                        state_unchanged: false,
                        display_changed: true,
                        chat_panel_changed: true,
                        queue_title_changed: false,
                    }),
                    "off-play without queue title must stay silent: tab={tab:?}, surface={surface:?}"
                );
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: true,
                        state_unchanged: false,
                        display_changed: true,
                        chat_panel_changed: true,
                        queue_title_changed: true,
                    }),
                    surface == QueuePanelSurface::QueueList,
                    "off-play queue title guard: tab={tab:?}, surface={surface:?}"
                );
            }
        }
    }

    /// SN-03: 既存カードかつ `state_unchanged` の早期復帰経路では `display_changed`/`queue_title_changed` を無視する。
    #[test]
    fn sn_03_unchanged_state_early_return_ignores_display_and_queue_title() {
        for tab in ShellTab::ALL {
            let on_play = tab == ShellTab::Play;
            for surface in QueuePanelSurface::ALL {
                assert!(
                    !should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: true,
                        display_changed: true,
                        chat_panel_changed: false,
                        queue_title_changed: true,
                    }),
                    "unchanged without chat change must skip notify: tab={tab:?}, surface={surface:?}"
                );
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab: tab,
                        queue_surface: surface,
                        is_new_card: false,
                        state_unchanged: true,
                        display_changed: false,
                        chat_panel_changed: true,
                        queue_title_changed: false,
                    }),
                    on_play,
                    "unchanged with chat change follows Play tab: tab={tab:?}, surface={surface:?}"
                );
            }
        }
    }

    /// SN-04: `plan_core_event_ui_effect` が全 5 タブでフィード限定更新・通知フラグ・トースト方針を返す。
    #[test]
    fn sn_04_plan_core_event_ui_effect_table() {
        for tab in ShellTab::ALL {
            let on_feed = tab == ShellTab::Feed;

            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::FeedNewItems, tab),
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: on_feed,
                    toast: if on_feed {
                        EventToastPolicy::Always
                    } else {
                        EventToastPolicy::None
                    },
                }
            );
            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::FeedStatus, tab),
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: if on_feed {
                        EventToastPolicy::Always
                    } else {
                        EventToastPolicy::None
                    },
                }
            );
            for kind in [
                CoreEventKind::FeedKindUpdated,
                CoreEventKind::FeedReadUpdated,
            ] {
                assert_eq!(
                    plan_core_event_ui_effect(kind, tab),
                    CoreEventUiEffect {
                        notify_shell: false,
                        reload_feed: on_feed,
                        toast: EventToastPolicy::None,
                    }
                );
            }
            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::PlayerEnded, tab),
                CoreEventUiEffect {
                    notify_shell: true,
                    reload_feed: false,
                    toast: EventToastPolicy::Conditional,
                }
            );
            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::PlayerClosed, tab),
                CoreEventUiEffect {
                    notify_shell: true,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            );
            for kind in [
                CoreEventKind::PlayerRestarted,
                CoreEventKind::LiveWaitStatus,
                CoreEventKind::SponsorSkipped,
            ] {
                assert_eq!(
                    plan_core_event_ui_effect(kind, tab),
                    CoreEventUiEffect {
                        notify_shell: false,
                        reload_feed: false,
                        toast: EventToastPolicy::Always,
                    }
                );
            }
            assert_eq!(
                plan_core_event_ui_effect(
                    CoreEventKind::SettingsChanged {
                        notifies_shell: true
                    },
                    tab
                ),
                CoreEventUiEffect {
                    notify_shell: true,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            );
            assert_eq!(
                plan_core_event_ui_effect(
                    CoreEventKind::SettingsChanged {
                        notifies_shell: false
                    },
                    tab
                ),
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::None,
                }
            );
            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::OpenUrl, tab),
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::Conditional,
                }
            );
            assert_eq!(
                plan_core_event_ui_effect(CoreEventKind::ChatStatus, tab),
                CoreEventUiEffect {
                    notify_shell: false,
                    reload_feed: false,
                    toast: EventToastPolicy::Conditional,
                }
            );
            for kind in [
                CoreEventKind::PlayerState,
                CoreEventKind::LiveWaitChanged,
                CoreEventKind::LibraryPlaylistsChanged,
                CoreEventKind::SponsorSegments,
                CoreEventKind::ChatMessage,
                CoreEventKind::ChatReset,
                CoreEventKind::ChatOpenPanel,
            ] {
                assert_eq!(
                    plan_core_event_ui_effect(kind, tab),
                    CoreEventUiEffect {
                        notify_shell: false,
                        reload_feed: false,
                        toast: EventToastPolicy::None,
                    }
                );
            }
        }
    }
}
