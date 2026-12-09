//! YouTube Data API v3 応答 JSON パース・エラー整形・LA 日付境界計算。

use serde_json::Value;

use super::{YtApiError, YtPlaylistItem, YtVideoItem};
use crate::model::{is_channel_id, is_video_id, BroadcastStatus, MetaSnapshot, VideoRef};
use crate::util::{iso8601_ms, iso_utc, parse_iso8601_duration};

pub(super) fn parse_video_item(item: &Value) -> Option<YtVideoItem> {
    let video_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let snippet = item.get("snippet");
    let title = snippet
        .and_then(|s| s.get("title"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let channel_id = snippet
        .and_then(|s| s.get("channelId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let channel_title = snippet
        .and_then(|s| s.get("channelTitle"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let description = snippet
        .and_then(|s| s.get("description"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let published_at = snippet
        .and_then(|s| s.get("publishedAt"))
        .and_then(|v| v.as_str())
        .and_then(iso8601_ms)
        .map(iso_utc);
    let thumbnail_url = extract_thumbnail_url(snippet, &video_id);

    let duration_sec = item
        .get("contentDetails")
        .and_then(|c| c.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(parse_iso8601_duration);
    let view_count = item
        .get("statistics")
        .and_then(|s| s.get("viewCount"))
        .and_then(|v| match v {
            Value::String(s) => s.trim().parse::<i64>().ok(),
            Value::Number(n) => n.as_i64(),
            _ => None,
        })
        .filter(|&c| c >= 0);

    let live_broadcast_content = snippet
        .and_then(|s| s.get("liveBroadcastContent"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    let details = item.get("liveStreamingDetails").filter(|v| v.is_object());
    let has_details = details.is_some();
    let detail_ms = |key: &str| {
        details
            .and_then(|d| d.get(key))
            .and_then(|v| v.as_str())
            .and_then(iso8601_ms)
    };
    let start_ms = detail_ms("actualStartTime");
    let end_ms = detail_ms("actualEndTime");
    let scheduled_start_ms = detail_ms("scheduledStartTime");
    let is_upcoming = live_broadcast_content == Some("upcoming");
    let is_live_now = if live_broadcast_content == Some("live") {
        Some(true)
    } else if has_details || is_upcoming {
        Some(false)
    } else {
        None
    };

    let broadcast = BroadcastStatus {
        is_live_now,
        start_ms,
        end_ms,
        scheduled_start_ms,
        has_details,
        is_upcoming,
    };

    let is_broadcast = is_live_now == Some(true) || has_details || is_upcoming;
    let is_live_content = if !is_broadcast {
        Some(false)
    } else if end_ms.is_some() && is_live_now != Some(true) {
        // ガード 4: 終了後はライブアーカイブと公開済みプレミアの判別情報が公式 API に無い。
        None
    } else {
        // 配信前・配信中は尺 0 秒（P0D / PT0S）がライブ、>0 秒がプレミア。
        // 尺が欠落したライブ中応答は None とし、classify_kind 側で live と扱う。
        duration_sec.map(|d| d == 0)
    };

    Some(YtVideoItem {
        video_id: video_id.clone(),
        video_ref: VideoRef {
            video_id,
            title,
            channel_id,
            channel_title,
            thumbnail_url,
        },
        meta: MetaSnapshot {
            published_at,
            broadcast,
            is_live_content,
            playability: Some("OK".to_string()),
            description,
        },
        duration_sec,
        view_count,
    })
}

fn extract_thumbnail_url(snippet: Option<&Value>, video_id: &str) -> Option<String> {
    let thumbnails = snippet.and_then(|s| s.get("thumbnails"));
    ["maxres", "standard", "high", "medium", "default"]
        .into_iter()
        .find_map(|key| {
            thumbnails
                .and_then(|t| t.get(key))
                .and_then(|entry| entry.get("url"))
                .and_then(|u| u.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")))
}

pub(super) fn parse_playlist_item(item: &Value) -> Option<YtPlaylistItem> {
    let privacy = item
        .get("status")
        .and_then(|s| s.get("privacyStatus"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    if !matches!(privacy, Some("public") | Some("unlisted")) {
        return None;
    }

    let snippet = item.get("snippet");
    let content_details = item.get("contentDetails");
    let video_id = snippet
        .and_then(|s| s.get("resourceId"))
        .and_then(|r| r.get("videoId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_video_id(s))
        .or_else(|| {
            content_details
                .and_then(|c| c.get("videoId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| is_video_id(s))
        })?
        .to_string();

    // snippet.channelId はプレイリスト所有者のため絶対に使わず、videoOwnerChannelId のみを採用する
    let channel_id = snippet
        .and_then(|s| s.get("videoOwnerChannelId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_channel_id(s))
        .map(str::to_string);
    let channel_title = snippet
        .and_then(|s| s.get("videoOwnerChannelTitle"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = snippet
        .and_then(|s| s.get("title"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let thumbnail_url = extract_thumbnail_url(snippet, &video_id);
    let published_at = content_details
        .and_then(|c| c.get("videoPublishedAt"))
        .and_then(|v| v.as_str())
        .and_then(iso8601_ms)
        .map(iso_utc);

    Some(YtPlaylistItem {
        video_ref: VideoRef {
            video_id,
            title,
            channel_id,
            channel_title,
            thumbnail_url,
        },
        published_at,
    })
}

pub(super) fn describe_test_error(err: &YtApiError) -> String {
    match err {
        YtApiError::Unset => "API キーが設定されていません".to_string(),
        YtApiError::MalformedKey => "API キーの形式が不正です".to_string(),
        YtApiError::KeyInvalid => {
            "API キーが無効、または API の有効化・制限設定と一致しません".to_string()
        }
        YtApiError::QuotaExhausted(_) => {
            "YouTube Data API の日次クォータ上限に達しています".to_string()
        }
        YtApiError::NotFound => "テスト対象動画が見つかりませんでした (HTTP 404)".to_string(),
        YtApiError::Status(code) => {
            format!("YouTube Data API がエラー応答を返しました (HTTP {code})")
        }
        YtApiError::Http(e) => {
            if e.is_timeout() {
                "YouTube Data API への接続がタイムアウトしました".to_string()
            } else {
                "YouTube Data API への接続に失敗しました".to_string()
            }
        }
        YtApiError::ResponseTooLarge { .. } => {
            "YouTube Data API の応答サイズが上限を超えました".to_string()
        }
        YtApiError::Json(_) => "YouTube Data API の応答を解析できませんでした".to_string(),
        YtApiError::Cooldown => "一時的なエラー後にクールダウン中です".to_string(),
    }
}

pub(super) fn parse_error_reasons(body: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = val
        .get("error")
        .and_then(|e| e.get("errors"))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            if let Some(r) = item.get("reason").and_then(|r| r.as_str()) {
                out.push(r.to_string());
            }
        }
    }
    if let Some(arr) = val
        .get("error")
        .and_then(|e| e.get("details"))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            if let Some(r) = item.get("reason").and_then(|r| r.as_str()) {
                out.push(r.to_string());
            }
        }
    }
    out
}

/// Howard Hinnant `days_from_civil`: 1970-01-01 = 0。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Howard Hinnant `civil_from_days`: 1970-01-01 = 0 -> `(y, m, d)`。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    (y, mo, d)
}

/// 月初の曜日（0 = 日, 1 = 月, ..., 6 = 土）から第 1 日曜の日付（1..=7）を返す。
fn first_sunday(y: i64, m: i64) -> i64 {
    let w1 = (days_from_civil(y, m, 1) + 4).rem_euclid(7);
    1 + (7 - w1) % 7
}

/// 指定年の米国夏時間開始時刻（3 月第 2 日曜 02:00 PST = 10:00 UTC）の epoch 秒。
fn us_dst_start_utc_sec(y: i64) -> i64 {
    let mar_2nd_sun = first_sunday(y, 3) + 7;
    days_from_civil(y, 3, mar_2nd_sun) * 86_400 + 10 * 3_600
}

/// 指定年の米国夏時間終了時刻（11 月第 1 日曜 02:00 PDT = 09:00 UTC）の epoch 秒。
fn us_dst_end_utc_sec(y: i64) -> i64 {
    let nov_1st_sun = first_sunday(y, 11);
    days_from_civil(y, 11, nov_1st_sun) * 86_400 + 9 * 3_600
}

/// 現在 UTC epoch 秒から見て次に来る `00:00 America/Los_Angeles (+60s)` の UTC epoch 秒。
/// 米国夏時間（3 月第 2 日曜 02:00 PST 開始、11 月第 1 日曜 02:00 PDT 終了）を厳密に考慮する。
pub(crate) fn next_la_midnight_plus_60s(now_utc_sec: i64) -> i64 {
    let (utc_y, _, _) = civil_from_days(now_utc_sec.div_euclid(86_400));
    let is_pdt =
        now_utc_sec >= us_dst_start_utc_sec(utc_y) && now_utc_sec < us_dst_end_utc_sec(utc_y);
    let offset_sec = if is_pdt { -7 * 3_600 } else { -8 * 3_600 };

    let (ly, lm, ld) = civil_from_days((now_utc_sec + offset_sec).div_euclid(86_400));
    let next_la_day = days_from_civil(ly, lm, ld) + 1;
    let (ny, _, _) = civil_from_days(next_la_day);

    // 米国 DST の遷移は 02:00 のため、00:00 の時点が DST 中かどうかは
    // 08:00 UTC（PST 00:00）と [dst_start, dst_end) の比較で曖昧さなく決まる。
    let pst_midnight_utc = next_la_day * 86_400 + 8 * 3_600;
    let next_is_pdt =
        pst_midnight_utc >= us_dst_start_utc_sec(ny) && pst_midnight_utc < us_dst_end_utc_sec(ny);
    let midnight_utc = if next_is_pdt {
        pst_midnight_utc - 3_600
    } else {
        pst_midnight_utc
    };
    midnight_utc + 60
}
