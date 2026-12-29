//! カスタムスキーム `yt-browser://open?url=<encoded>` の解析・分類・`seq` 重複排除。
//!
//! コア実装は `ytb_core::deep_link` に置き、ここでは再エクスポートと単体テストを提供する。

#[cfg(test)]
pub use ytb_core::deep_link::parse_time_param_from_str;
pub use ytb_core::deep_link::{parse_open_url, OpenTarget, SeqDeduper};

/// `OpenUrlItem` 受信時の振り分け決定（重複排除・パース・キュー初期化待ちを含む）。
#[derive(Clone, Debug, PartialEq)]
pub enum OpenUrlDispatch {
    /// 既に処理済みの `seq` のため無視する。
    IgnoreDuplicate,
    /// 動画を即時再生する。
    PlayVideo {
        video_id: String,
        start_sec: Option<f64>,
    },
    /// プレイリストを取り込む。
    ImportPlaylist { url: String },
    /// キュー初期化完了済みのため即時にキュー／プレイリスト追加処理を実行する。
    DispatchQueueTarget(OpenTarget),
    /// キュー初期化未完了のため保留バッファへ退避する。
    BufferPendingQueueTarget(OpenTarget),
    /// 未対応 URL または不正なディープリンクのため警告トーストを出す。
    Unsupported,
}

/// ディープリンク `OpenUrlItem` の重複排除・解析・実行タイミングを純粋に振り分ける。
pub fn plan_open_url_dispatch(
    dedup: &mut SeqDeduper,
    seq: u64,
    url: &str,
    queue_init_done: bool,
) -> OpenUrlDispatch {
    if !dedup.accept(seq) {
        return OpenUrlDispatch::IgnoreDuplicate;
    }
    match parse_open_url(url) {
        Some(OpenTarget::Video {
            video_id,
            start_sec,
        }) => OpenUrlDispatch::PlayVideo {
            video_id,
            start_sec,
        },
        Some(OpenTarget::Playlist { url }) => OpenUrlDispatch::ImportPlaylist { url },
        Some(target @ (OpenTarget::Queue { .. } | OpenTarget::PlaylistAdd { .. })) => {
            if queue_init_done {
                OpenUrlDispatch::DispatchQueueTarget(target)
            } else {
                OpenUrlDispatch::BufferPendingQueueTarget(target)
            }
        }
        None => OpenUrlDispatch::Unsupported,
    }
}

/// ディープリンク動画再生タスクの完了結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlVideoOutcome {
    Ok,
    WorkflowError,
    JoinError,
}

/// ディープリンク プレイリスト取込タスクの完了結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlPlaylistOutcome {
    Ok,
    WorkflowError,
    JoinError,
}

/// ディープリンク完了時の遷移先タブ（`shell::NavTab` 非依存）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlTargetTab {
    Play,
    Library,
}

/// ディープリンク完了時のトースト種別（`components::toast::ToastKind` 非依存）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlToastKind {
    Info,
    Success,
    Danger,
}

/// ディープリンク非同期タスク完了後のタブ遷移・トースト通知計画。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenUrlCompletionPlan {
    pub navigate_to: Option<OpenUrlTargetTab>,
    pub toast_kind: OpenUrlToastKind,
    pub toast_key: &'static str,
    /// `true` の場合は FR-95 診断付きの `push_play_error_toast` を使う。
    pub use_play_error_toast: bool,
}

/// 動画再生ディープリンク完了後のルーティングと通知種別を決定する。
pub const fn plan_open_url_video_completion(
    outcome: OpenUrlVideoOutcome,
    navigate_on_play: bool,
) -> OpenUrlCompletionPlan {
    match outcome {
        OpenUrlVideoOutcome::Ok => OpenUrlCompletionPlan {
            navigate_to: if navigate_on_play {
                Some(OpenUrlTargetTab::Play)
            } else {
                None
            },
            toast_kind: OpenUrlToastKind::Info,
            toast_key: "deeplink.playing",
            use_play_error_toast: false,
        },
        OpenUrlVideoOutcome::WorkflowError => OpenUrlCompletionPlan {
            navigate_to: None,
            toast_kind: OpenUrlToastKind::Danger,
            toast_key: "deeplink.failed",
            use_play_error_toast: true,
        },
        OpenUrlVideoOutcome::JoinError => OpenUrlCompletionPlan {
            navigate_to: None,
            toast_kind: OpenUrlToastKind::Danger,
            toast_key: "deeplink.failed",
            use_play_error_toast: false,
        },
    }
}

/// プレイリスト取込ディープリンク完了後のルーティングと通知種別を決定する。
pub const fn plan_open_url_playlist_completion(
    outcome: OpenUrlPlaylistOutcome,
) -> OpenUrlCompletionPlan {
    match outcome {
        OpenUrlPlaylistOutcome::Ok => OpenUrlCompletionPlan {
            navigate_to: Some(OpenUrlTargetTab::Library),
            toast_kind: OpenUrlToastKind::Success,
            toast_key: "deeplink.imported",
            use_play_error_toast: false,
        },
        OpenUrlPlaylistOutcome::WorkflowError | OpenUrlPlaylistOutcome::JoinError => {
            OpenUrlCompletionPlan {
                navigate_to: None,
                toast_kind: OpenUrlToastKind::Danger,
                toast_key: "deeplink.failed",
                use_play_error_toast: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DL-01: 動画 URL・プレイリスト URL・watch+list 複合（動画優先）の分類。
    #[test]
    fn dl_01_classify_video_playlist_and_watch_with_list() {
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DjNQXAC9IVRw%26list%3DPL123%26t%3D1m30s"
            ),
            Some(OpenTarget::Video {
                video_id: "jNQXAC9IVRw".into(),
                start_sec: Some(90.0),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser:open?url=https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLabcdef"
            ),
            Some(OpenTarget::Playlist {
                url: "https://www.youtube.com/playlist?list=PLabcdef".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser:///open?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw%3Fstart%3D42"
            ),
            Some(OpenTarget::Video {
                video_id: "jNQXAC9IVRw".into(),
                start_sec: Some(42.0),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fexample.com%2Fwatch%3Fv%3DjNQXAC9IVRw"
            ),
            None
        );
    }

    /// DL-02: t=/start= パース（不正な t= から有効な start= へフォールバック）。
    #[test]
    fn dl_02_parse_time_param_fallback() {
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=abc&start=15"),
            Some(15.0)
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=1h2m3s"),
            Some(3723.0)
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=3m1h"),
            None
        );
    }

    /// DL-03: queue / playlist_add と seq 重複排除。
    #[test]
    fn dl_03_queue_playlist_add_and_seq_dedup() {
        assert_eq!(
            parse_open_url("yt-browser://queue?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw"),
            Some(OpenTarget::Queue {
                video_id: "jNQXAC9IVRw".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://playlist_add?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw&playlist_id=7"
            ),
            Some(OpenTarget::PlaylistAdd {
                video_id: "jNQXAC9IVRw".into(),
                playlist_id: 7,
            })
        );
        let mut dedup = SeqDeduper::with_capacity(2);
        assert!(dedup.accept(1));
        assert!(!dedup.accept(1));
        assert!(dedup.accept(2));
        // 上限 2 件を超えると最古の 1 が追い出される
        assert!(dedup.accept(3));
        assert!(!dedup.accept(2));
        assert!(dedup.accept(1));
    }

    /// DL-04: m.youtube.com プレイリスト受理と多重 www. 拒否。
    #[test]
    fn dl_04_mobile_playlist_and_double_www_rejection() {
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fm.youtube.com%2Fplaylist%3Flist%3DPLmobile123"
            ),
            Some(OpenTarget::Playlist {
                url: "https://m.youtube.com/playlist?list=PLmobile123".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fwww.www.youtube.com%2Fwatch%3Fv%3DjNQXAC9IVRw"
            ),
            None
        );
    }

    /// DL-05: `plan_open_url_dispatch` の重複 `seq` 無視・未対応 URL 警告・動画/プレイリスト振り分け。
    #[test]
    fn dl_05_plan_open_url_dispatch_dedup_and_targets() {
        let mut dedup = SeqDeduper::with_capacity(4);
        let video_url = "yt-browser://open?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw%3Ft%3D12";
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 1, video_url, true),
            OpenUrlDispatch::PlayVideo {
                video_id: "jNQXAC9IVRw".into(),
                start_sec: Some(12.0),
            }
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 1, video_url, true),
            OpenUrlDispatch::IgnoreDuplicate
        );

        let pl_url =
            "yt-browser://open?url=https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLxyz";
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 2, pl_url, false),
            OpenUrlDispatch::ImportPlaylist {
                url: "https://www.youtube.com/playlist?list=PLxyz".into(),
            }
        );

        // 未対応 URL も seq を消費し、同一 seq 再送は IgnoreDuplicate となる
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 3, "yt-browser://unknown?url=foo", true),
            OpenUrlDispatch::Unsupported
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 3, video_url, true),
            OpenUrlDispatch::IgnoreDuplicate
        );
    }

    /// DL-06: `Queue` / `PlaylistAdd` の `queue_init_done` による即時実行／保留分岐。
    #[test]
    fn dl_06_plan_open_url_dispatch_queue_init_gating() {
        let mut dedup = SeqDeduper::with_capacity(8);
        let queue_url = "yt-browser://queue?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw";
        let pl_add_url =
            "yt-browser://playlist_add?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw&playlist_id=9";

        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 10, queue_url, false),
            OpenUrlDispatch::BufferPendingQueueTarget(OpenTarget::Queue {
                video_id: "jNQXAC9IVRw".into(),
            })
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 11, queue_url, true),
            OpenUrlDispatch::DispatchQueueTarget(OpenTarget::Queue {
                video_id: "jNQXAC9IVRw".into(),
            })
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 12, pl_add_url, false),
            OpenUrlDispatch::BufferPendingQueueTarget(OpenTarget::PlaylistAdd {
                video_id: "jNQXAC9IVRw".into(),
                playlist_id: 9,
            })
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 13, pl_add_url, true),
            OpenUrlDispatch::DispatchQueueTarget(OpenTarget::PlaylistAdd {
                video_id: "jNQXAC9IVRw".into(),
                playlist_id: 9,
            })
        );
    }

    /// DL-07: 動画ディープリンク完了後のタブ遷移・エラー通知ルーティング。
    #[test]
    fn dl_07_plan_open_url_video_completion_routing() {
        assert_eq!(
            plan_open_url_video_completion(OpenUrlVideoOutcome::Ok, true),
            OpenUrlCompletionPlan {
                navigate_to: Some(OpenUrlTargetTab::Play),
                toast_kind: OpenUrlToastKind::Info,
                toast_key: "deeplink.playing",
                use_play_error_toast: false,
            }
        );
        assert_eq!(
            plan_open_url_video_completion(OpenUrlVideoOutcome::Ok, false),
            OpenUrlCompletionPlan {
                navigate_to: None,
                toast_kind: OpenUrlToastKind::Info,
                toast_key: "deeplink.playing",
                use_play_error_toast: false,
            }
        );
        assert_eq!(
            plan_open_url_video_completion(OpenUrlVideoOutcome::WorkflowError, true),
            OpenUrlCompletionPlan {
                navigate_to: None,
                toast_kind: OpenUrlToastKind::Danger,
                toast_key: "deeplink.failed",
                use_play_error_toast: true,
            }
        );
        assert_eq!(
            plan_open_url_video_completion(OpenUrlVideoOutcome::JoinError, true),
            OpenUrlCompletionPlan {
                navigate_to: None,
                toast_kind: OpenUrlToastKind::Danger,
                toast_key: "deeplink.failed",
                use_play_error_toast: false,
            }
        );
    }

    /// DL-08: プレイリスト取込ディープリンク完了後のタブ遷移・エラー通知ルーティング。
    #[test]
    fn dl_08_plan_open_url_playlist_completion_routing() {
        assert_eq!(
            plan_open_url_playlist_completion(OpenUrlPlaylistOutcome::Ok),
            OpenUrlCompletionPlan {
                navigate_to: Some(OpenUrlTargetTab::Library),
                toast_kind: OpenUrlToastKind::Success,
                toast_key: "deeplink.imported",
                use_play_error_toast: false,
            }
        );
        for err in [
            OpenUrlPlaylistOutcome::WorkflowError,
            OpenUrlPlaylistOutcome::JoinError,
        ] {
            assert_eq!(
                plan_open_url_playlist_completion(err),
                OpenUrlCompletionPlan {
                    navigate_to: None,
                    toast_kind: OpenUrlToastKind::Danger,
                    toast_key: "deeplink.failed",
                    use_play_error_toast: false,
                }
            );
        }
    }

    #[test]
    fn dl_twitch_urls_dispatch_for_play_and_queue() {
        let mut dedup = SeqDeduper::default();
        assert_eq!(
            plan_open_url_dispatch(
                &mut dedup,
                1,
                "yt-browser://open?url=https%3A%2F%2Fwww.twitch.tv%2Fvideos%2F123456%3Ft%3D1m30s",
                true
            ),
            OpenUrlDispatch::PlayVideo {
                video_id: "tw:vod:123456".to_string(),
                start_sec: Some(90.0),
            }
        );
        assert_eq!(
            plan_open_url_dispatch(
                &mut dedup,
                2,
                "yt-browser://queue?url=https%3A%2F%2Fclips.twitch.tv%2FSampleSlug",
                true
            ),
            OpenUrlDispatch::DispatchQueueTarget(OpenTarget::Queue {
                video_id: "tw:clip:SampleSlug".to_string(),
            })
        );
    }
}
