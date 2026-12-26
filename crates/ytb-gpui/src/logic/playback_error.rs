//! 再生開始失敗イベント（`player://ended` の `reason="error"`）から
//! 原因別 7 カテゴリの案内文言と導線アクションを決定する純粋ロジック（FR-95、仕様決定 EA）。

use std::time::Duration;

use crate::i18n::{t, t_fmt, Language};

/// 再生エラー通知の自動消去時間（12 秒）。
pub const PLAYBACK_ERROR_TOAST_DURATION: Duration = Duration::from_secs(12);

/// 再生エラートーストに付与するアクション種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackErrorActionKind {
    OpenDeps,
    OpenLogs,
}

/// 解決済みの再生エラー通知内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackErrorNotice {
    pub msg: String,
    pub action_kind: Option<PlaybackErrorActionKind>,
    pub action_label_key: Option<&'static str>,
}

/// `error_kind` / `error_detail` から 7 カテゴリ別の文言と導線アクションを返す。
pub fn resolve_playback_error_notice(
    lang: Language,
    video_id: &str,
    error_kind: Option<&str>,
    error_detail: Option<&str>,
) -> PlaybackErrorNotice {
    let Some(kind) = error_kind else {
        return PlaybackErrorNotice {
            msg: t_fmt(lang, "player.failed", &[("videoId", video_id)]),
            action_kind: None,
            action_label_key: None,
        };
    };

    match kind {
        "video_unavailable" => {
            let reason_key = match error_detail {
                Some("private") => "player.failed.reason.private",
                Some("unavailable") => "player.failed.reason.unavailable",
                Some("members_only") => "player.failed.reason.membersOnly",
                Some("upcoming") => "player.failed.reason.upcoming",
                Some("twitch_offline") => "player.failed.reason.twitchOffline",
                Some("twitch_subscriber_only") => "player.failed.reason.twitchSubscriberOnly",
                Some("geo_blocked") => "player.failed.reason.geoBlocked",
                _ => "player.failed.reason.other",
            };
            let reason = t(lang, reason_key);
            PlaybackErrorNotice {
                msg: t_fmt(
                    lang,
                    "player.failed.videoUnavailable",
                    &[("reason", reason)],
                ),
                action_kind: None,
                action_label_key: None,
            }
        }
        "cookie_failed" => PlaybackErrorNotice {
            msg: t(lang, "player.failed.cookieFailed").to_string(),
            action_kind: None,
            action_label_key: None,
        },
        "blocked" => PlaybackErrorNotice {
            msg: t(lang, "player.failed.blocked").to_string(),
            action_kind: Some(PlaybackErrorActionKind::OpenDeps),
            action_label_key: Some("player.failed.action.openDeps"),
        },
        "js_challenge" => PlaybackErrorNotice {
            msg: t(lang, "player.failed.jsChallenge").to_string(),
            action_kind: Some(PlaybackErrorActionKind::OpenDeps),
            action_label_key: Some("player.failed.action.openDeps"),
        },
        "no_format" => PlaybackErrorNotice {
            msg: t(lang, "player.failed.noFormat").to_string(),
            action_kind: Some(PlaybackErrorActionKind::OpenDeps),
            action_label_key: Some("player.failed.action.openDeps"),
        },
        "network" => PlaybackErrorNotice {
            msg: t(lang, "player.failed.network").to_string(),
            action_kind: None,
            action_label_key: None,
        },
        _ => {
            let base = t_fmt(lang, "player.failed", &[("videoId", video_id)]);
            let detail = error_detail.map(str::trim).filter(|s| !s.is_empty());
            let msg = match detail {
                Some(d) => t_fmt(
                    lang,
                    "player.failed.detailLine",
                    &[("base", &base), ("detail", d)],
                ),
                None => base,
            };
            PlaybackErrorNotice {
                msg,
                action_kind: Some(PlaybackErrorActionKind::OpenLogs),
                action_label_key: Some("player.failed.action.openLogs"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PE-01: 7 カテゴリすべてと None / 未知カテゴリのアクション・文言分岐。
    #[test]
    fn pe_01_all_seven_categories_and_fallback() {
        let none = resolve_playback_error_notice(Language::Ja, "jNQXAC9IVRw", None, None);
        assert!(none.msg.contains("jNQXAC9IVRw"));
        assert_eq!(none.action_kind, None);

        let unavail = resolve_playback_error_notice(
            Language::Ja,
            "jNQXAC9IVRw",
            Some("video_unavailable"),
            Some("members_only"),
        );
        assert_eq!(unavail.action_kind, None);
        assert!(unavail.msg.contains("メンバー"));

        let cookie =
            resolve_playback_error_notice(Language::Ja, "jNQXAC9IVRw", Some("cookie_failed"), None);
        assert_eq!(cookie.action_kind, None);

        for k in ["blocked", "js_challenge", "no_format"] {
            let res = resolve_playback_error_notice(Language::Ja, "jNQXAC9IVRw", Some(k), None);
            assert_eq!(res.action_kind, Some(PlaybackErrorActionKind::OpenDeps));
            assert_eq!(res.action_label_key, Some("player.failed.action.openDeps"));
        }

        let net = resolve_playback_error_notice(Language::Ja, "jNQXAC9IVRw", Some("network"), None);
        assert_eq!(net.action_kind, None);

        let unk = resolve_playback_error_notice(
            Language::En,
            "jNQXAC9IVRw",
            Some("unknown"),
            Some("HTTP 500"),
        );
        assert_eq!(unk.action_kind, Some(PlaybackErrorActionKind::OpenLogs));
        assert!(unk.msg.contains("HTTP 500"));
    }

    #[test]
    fn twitch_error_details_resolve_localized_notices() {
        let off_ja = resolve_playback_error_notice(
            Language::Ja,
            "tw:live:shroud",
            Some("video_unavailable"),
            Some("twitch_offline"),
        );
        assert!(off_ja.msg.contains("オフライン"));
        let off_en = resolve_playback_error_notice(
            Language::En,
            "tw:live:shroud",
            Some("video_unavailable"),
            Some("twitch_offline"),
        );
        assert!(off_en.msg.contains("offline"));

        let sub_ja = resolve_playback_error_notice(
            Language::Ja,
            "tw:vod:123",
            Some("video_unavailable"),
            Some("twitch_subscriber_only"),
        );
        assert!(sub_ja.msg.contains("サブスク"));
        let sub_en = resolve_playback_error_notice(
            Language::En,
            "tw:vod:123",
            Some("video_unavailable"),
            Some("twitch_subscriber_only"),
        );
        assert!(sub_en.msg.contains("Subscriber-only"));

        let geo_ja = resolve_playback_error_notice(
            Language::Ja,
            "tw:vod:123",
            Some("video_unavailable"),
            Some("geo_blocked"),
        );
        assert!(geo_ja.msg.contains("地域"));
        let geo_en = resolve_playback_error_notice(
            Language::En,
            "tw:vod:123",
            Some("video_unavailable"),
            Some("geo_blocked"),
        );
        assert!(geo_en.msg.contains("region"));
    }
}
