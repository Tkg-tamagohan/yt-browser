//! ライブ配信待機（FR-44、仕様決定 BT）の純粋ロジック。
//!
//! 待機一覧の並び順・待機中判定・予定時刻整形・ステータス文言整形を提供する。

use std::cmp::Ordering;

use ytb_core::model::{LiveWait, LiveWaitAddOutcome};

use crate::i18n::{t, t_fmt, Language};

/// 同一動画が既に待機中か（重複抑止の表示側判定）。
#[cfg(test)]
pub fn is_waiting(waits: &[LiveWait], video_id: &str) -> bool {
    waits.iter().any(|w| w.video_id == video_id)
}

/// 待機一覧の表示順。予定時刻の昇順（未定は末尾）→ 登録時刻昇順 → `video_id` 昇順。
pub fn live_wait_compare(a: &LiveWait, b: &LiveWait) -> Ordering {
    match (a.scheduled_start_ms, b.scheduled_start_ms) {
        (None, None) => a
            .registered_ms
            .cmp(&b.registered_ms)
            .then_with(|| a.video_id.cmp(&b.video_id)),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(sa), Some(sb)) => sa
            .cmp(&sb)
            .then_with(|| a.registered_ms.cmp(&b.registered_ms))
            .then_with(|| a.video_id.cmp(&b.video_id)),
    }
}

/// 予定開始時刻（epoch ms）をオフセット付きローカル表記（`YYYY/MM/DD HH:MM`）へ整形する。
/// `None` のときは空文字列（呼び出し側で `livewait.scheduledUnknown` へフォールバック）。
pub fn fmt_wait_start_with_offset(ms: Option<i64>, offset_minutes: i32) -> String {
    let Some(ms) = ms else {
        return String::new();
    };
    let local_sec = ms.div_euclid(1000) + i64::from(offset_minutes) * 60;
    let days = local_sec.div_euclid(86_400);
    let secs_in_day = local_sec.rem_euclid(86_400);
    let hour = secs_in_day / 3600;
    let minute = (secs_in_day % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}/{month:02}/{day:02} {hour:02}:{minute:02}")
}

/// 予定開始時刻の表示文言。未定（`None`）時は言語別の未定文言を返す。
pub fn wait_start_display(ms: Option<i64>, offset_minutes: i32, lang: Language) -> String {
    let formatted = fmt_wait_start_with_offset(ms, offset_minutes);
    if formatted.is_empty() {
        t(lang, "livewait.scheduledUnknown").to_string()
    } else {
        formatted
    }
}

/// Howard Hinnant のアルゴリズムで 1970-01-01 起点日数から (year, month, day) を求める。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// 登録結果区分に対応する i18n キーを返す。
pub fn wait_add_outcome_key(outcome: &LiveWaitAddOutcome) -> &'static str {
    match outcome {
        LiveWaitAddOutcome::Added { .. } => "livewait.added",
        LiveWaitAddOutcome::Duplicate => "livewait.duplicate",
        LiveWaitAddOutcome::Live => "livewait.live",
        LiveWaitAddOutcome::Ended => "livewait.ended",
        LiveWaitAddOutcome::NotBroadcast => "livewait.notBroadcast",
    }
}

/// `livewait://status` イベント用のトースト文言を整形する。
pub fn format_wait_status_toast(lang: Language, message: &str) -> String {
    t_fmt(lang, "livewait.status", &[("message", message)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(video_id: &str, scheduled_start_ms: Option<i64>, registered_ms: i64) -> LiveWait {
        LiveWait {
            video_id: video_id.into(),
            title: format!("Title {video_id}"),
            channel_id: None,
            channel_title: Some("CH".into()),
            thumbnail_url: None,
            scheduled_start_ms,
            registered_ms,
        }
    }

    /// LW-01: 予定時刻昇順（未定は末尾）→ 登録時刻昇順 → `video_id` 昇順でソートされる。
    #[test]
    fn lw_01_live_wait_compare_order() {
        let mut list = vec![
            sample("vidNoneLate", None, 200),
            sample("vidLate0001", Some(2_000), 10),
            sample("vidNoneEarl", None, 100),
            sample("vidEarlyB01", Some(1_000), 50),
            sample("vidEarlyA01", Some(1_000), 50),
            sample("vidEarly000", Some(1_000), 40),
        ];
        list.sort_by(live_wait_compare);
        let ids: Vec<&str> = list.iter().map(|w| w.video_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "vidEarly000",
                "vidEarlyA01",
                "vidEarlyB01",
                "vidLate0001",
                "vidNoneEarl",
                "vidNoneLate",
            ]
        );
        assert!(is_waiting(&list, "vidLate0001"));
        assert!(!is_waiting(&list, "vidMissing0"));
    }

    /// LW-02: 予定時刻整形（オフセット反映と未定フォールバック）。
    #[test]
    fn lw_02_fmt_wait_start_and_unknown() {
        // 2026-12-05T15:30:00Z -> JST (+540m) = 2026/12/06 00:30
        let ms = 1_796_484_600_000_i64;
        assert_eq!(fmt_wait_start_with_offset(Some(ms), 0), "2026/12/05 15:30");
        assert_eq!(
            fmt_wait_start_with_offset(Some(ms), 540),
            "2026/12/06 00:30"
        );
        assert_eq!(fmt_wait_start_with_offset(None, 540), "");
        assert_eq!(
            wait_start_display(None, 540, Language::Ja),
            t(Language::Ja, "livewait.scheduledUnknown")
        );
        assert_eq!(
            wait_start_display(None, 540, Language::En),
            t(Language::En, "livewait.scheduledUnknown")
        );
    }

    /// LW-03: 登録結果区分キーとステータス文言整形。
    #[test]
    fn lw_03_outcome_keys_and_status_toast() {
        assert_eq!(
            wait_add_outcome_key(&LiveWaitAddOutcome::Added {
                scheduled_start_ms: None
            }),
            "livewait.added"
        );
        assert_eq!(
            wait_add_outcome_key(&LiveWaitAddOutcome::Duplicate),
            "livewait.duplicate"
        );
        assert_eq!(
            wait_add_outcome_key(&LiveWaitAddOutcome::Live),
            "livewait.live"
        );
        assert_eq!(
            wait_add_outcome_key(&LiveWaitAddOutcome::Ended),
            "livewait.ended"
        );
        assert_eq!(
            wait_add_outcome_key(&LiveWaitAddOutcome::NotBroadcast),
            "livewait.notBroadcast"
        );
        assert!(
            format_wait_status_toast(Language::Ja, "配信が開始されました")
                .contains("配信が開始されました")
        );
        assert!(format_wait_status_toast(Language::En, "Stream started").contains("Stream started"));
    }
}
