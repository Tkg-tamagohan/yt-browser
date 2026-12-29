//! 時間表記・タイトル付きリンクコピー・画質プリセット・字幕ラベルの純粋ロジック。

use ytb_core::model::{AudioDevice, SubTrack};

use crate::i18n::{t, t_fmt, Language};

/// 画質プリセット 1 件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QualityPreset {
    pub label_key: &'static str,
    pub format: &'static str,
}

/// 全体既定とプレイヤーカードで共有する画質プリセット表（`src/lib/quality.ts` と同一）。
pub const QUALITY_PRESETS: &[QualityPreset] = &[
    QualityPreset {
        label_key: "settings.quality.preset.1080",
        format: "bv*[height<=1080]+ba/b[height<=1080]",
    },
    QualityPreset {
        label_key: "settings.quality.preset.1080p60",
        format: "bv*[height<=1080][fps>30]+ba/bv*[height<=1080]+ba/b[height<=1080]",
    },
    QualityPreset {
        label_key: "settings.quality.preset.av1",
        format:
            "bv*[vcodec^=av01][height<=1080]+ba/bv*[vcodec^=vp9][height<=1080]+ba/b[height<=1080]",
    },
    QualityPreset {
        label_key: "settings.quality.preset.best",
        format: "bv*+ba/b",
    },
];

/// 再生速度プリセット（プレイヤーカード用）。
pub const SPEED_PRESETS: &[f64] = &[0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// 秒数を `m:ss` または `h:mm:ss` へ整形する。
pub fn fmt_duration(sec: f64) -> String {
    if !sec.is_finite() || sec <= 0.0 {
        return "0:00".to_string();
    }
    let total = sec.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// チャット投稿時刻（`posted_at_usec`、1970-01-01 起点マイクロ秒）をローカル時刻
/// `HH:MM:SS` へ整形する（`src/lib/format.ts` の `fmtChatTime` 準拠）。
pub fn fmt_chat_time(posted_at_usec: i64, tz_offset_minutes: i32) -> String {
    let local_sec = posted_at_usec.div_euclid(1_000_000) + i64::from(tz_offset_minutes) * 60;
    let secs_in_day = local_sec.rem_euclid(86_400);
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;
    let s = secs_in_day % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// UNIX エポック（ミリ秒）をローカル日時 `YYYY/MM/DD HH:MM` へ整形する（0 以下は空文字）。
pub fn fmt_broadcast_datetime(epoch_ms: i64, tz_offset_minutes: i32) -> String {
    if epoch_ms <= 0 {
        return String::new();
    }
    let local_sec = epoch_ms.div_euclid(1_000) + i64::from(tz_offset_minutes) * 60;
    let days = local_sec.div_euclid(86_400);
    let secs_in_day = local_sec.rem_euclid(86_400);
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;

    // Howard Hinnant's civil_from_days algorithm（外部クレート非依存）
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}/{mo:02}/{d:02} {h:02}:{m:02}")
}

/// URL 形式の仮 `media_title` を空文字へ潰す（FR-34、仕様決定 BC）。
#[allow(dead_code)]
pub fn sanitize_media_title(title: &str) -> &str {
    let trimmed = title.trim();
    if trimmed.starts_with("watch?")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        ""
    } else {
        trimmed
    }
}

/// メディア ID を加味して仮 `media_title`（URL 片・Twitch URL 末尾片）を空文字へ潰す。
pub fn sanitize_media_title_for_video<'a>(video_id: &str, title: &'a str) -> &'a str {
    ytb_core::model::sanitize_media_title_for_video(video_id, title)
}

/// タイトル付きリンクコピー文面を組み立てる。
pub fn link_copy_text(video_id: &str, media_title: &str) -> String {
    let url = ytb_core::model::watch_url_for_id(video_id).unwrap_or_else(|| {
        if video_id.starts_with("tw:") {
            String::new()
        } else {
            format!("https://www.youtube.com/watch?v={video_id}")
        }
    });
    let title = sanitize_media_title_for_video(video_id, media_title);
    if title.is_empty() {
        url
    } else if url.is_empty() {
        title.to_string()
    } else {
        format!("{title}\n{url}")
    }
}

/// 字幕トラックの表示名を組み立てる（FR-40、仕様決定 BP）。
pub fn sub_track_label(track: &SubTrack) -> String {
    let title = track.title.as_deref().unwrap_or("").trim();
    let lang = track.lang.as_deref().unwrap_or("").trim();
    if !title.is_empty() && !lang.is_empty() && title != lang {
        format!("{title} ({lang})")
    } else if !title.is_empty() {
        title.to_string()
    } else if !lang.is_empty() {
        lang.to_string()
    } else {
        format!("#{}", track.id)
    }
}

/// 選択中の字幕トラック表示名を返す（プルダウントリガー用）。
pub fn selected_sub_label(lang: Language, sid: &str, tracks: &[SubTrack]) -> String {
    if sid == "no" {
        return t(lang, "player.subtitle.off").to_string();
    }
    if sid.is_empty() || sid == "auto" {
        return t(lang, "player.subtitle.auto").to_string();
    }
    if let Some(track) = tracks.iter().find(|tr| tr.id.to_string() == sid) {
        sub_track_label(track)
    } else {
        format!("#{sid}")
    }
}

/// 選択中の音声出力先表示名を返す（プルダウントリガー用）。
pub fn selected_audio_device_label(
    lang: Language,
    current_audio: &str,
    devices: &[AudioDevice],
) -> String {
    if current_audio.is_empty() || current_audio == "auto" {
        return t(lang, "player.audioDevice.auto").to_string();
    }
    if let Some(dev) = devices.iter().find(|d| d.name == current_audio) {
        if dev.name == "auto" {
            t(lang, "player.audioDevice.auto").to_string()
        } else if !dev.description.trim().is_empty() {
            dev.description.clone()
        } else {
            dev.name.clone()
        }
    } else {
        current_audio.to_string()
    }
}

/// 画質式の表示名を返す。プリセットに一致しない非空文字列は生の式を露出せず「カスタム」を返す。
pub fn quality_label(lang: Language, format: &str) -> String {
    if let Some(p) = QUALITY_PRESETS.iter().find(|p| p.format == format) {
        t(lang, p.label_key).to_string()
    } else if format.is_empty() {
        t(lang, "settings.quality.preset.1080").to_string()
    } else {
        t(lang, "settings.quality.custom").to_string()
    }
}

/// DB から読み込んだ `quality.custom_format` と `quality.format` から保存済みカスタム画質式を解決する。
///
/// `parse_settings_form_state` と優先順位を揃え、`quality.format` がプリセット外の非空文字列であれば
/// それを最優先で返し、プリセットまたは空の場合のみ `quality.custom_format` を返す。
pub fn resolve_saved_custom_quality(
    custom_format_raw: Option<&str>,
    quality_format_raw: Option<&str>,
) -> Option<String> {
    if let Some(qf) = quality_format_raw
        .map(str::trim)
        .filter(|s| !s.is_empty() && !QUALITY_PRESETS.iter().any(|p| p.format == *s))
    {
        return Some(qf.to_string());
    }
    custom_format_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn format_thousands_i64(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 検索結果の再生数を短縮表示する（`src/lib/format.ts` の `fmtViews` 準拠）。
/// `ja` は億（`1e8`）・万（`1e4`）、`en` は B（`1e9`）・M（`1e6`）・K（`1e3`）で縮める。
pub fn fmt_views(lang: Language, views: Option<i64>) -> String {
    let Some(n) = views else {
        return String::new();
    };
    match lang {
        Language::En => {
            if n >= 1_000_000_000 {
                let s = format!("{:.1}", (n as f64) / 1_000_000_000.0);
                t_fmt(lang, "search.views.large", &[("count", &s)])
            } else if n >= 1_000_000 {
                let s = format!("{:.1}", (n as f64) / 1_000_000.0);
                t_fmt(lang, "search.views.medium", &[("count", &s)])
            } else if n >= 1_000 {
                let s = format!("{:.1}K", (n as f64) / 1_000.0);
                t_fmt(lang, "search.views.count", &[("count", &s)])
            } else {
                let s = format_thousands_i64(n);
                t_fmt(lang, "search.views.count", &[("count", &s)])
            }
        }
        Language::Ja => {
            if n >= 100_000_000 {
                let s = format!("{:.1}", (n as f64) / 100_000_000.0);
                t_fmt(lang, "search.views.large", &[("count", &s)])
            } else if n >= 10_000 {
                let s = format!("{:.1}", (n as f64) / 10_000.0);
                t_fmt(lang, "search.views.medium", &[("count", &s)])
            } else {
                let s = format_thousands_i64(n);
                t_fmt(lang, "search.views.count", &[("count", &s)])
            }
        }
    }
}

/// 現在再生速度に一致するプリセット値文字列を返す（該当なし時は空文字）。
pub fn selected_speed_preset(speed: f64) -> String {
    SPEED_PRESETS
        .iter()
        .find(|&&spd| (speed - spd).abs() < 0.01)
        .map(|spd| format!("{spd}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FM-01: 時間整形・リンクコピー・字幕ラベル。
    #[test]
    fn fm_01_duration_copy_link_and_sub_label() {
        assert_eq!(fmt_duration(0.0), "0:00");
        assert_eq!(fmt_duration(65.9), "1:05");
        assert_eq!(fmt_duration(3661.0), "1:01:01");

        assert_eq!(
            link_copy_text("jNQXAC9IVRw", "Me at the zoo"),
            "Me at the zoo\nhttps://www.youtube.com/watch?v=jNQXAC9IVRw"
        );
        assert_eq!(
            link_copy_text("jNQXAC9IVRw", "https://www.youtube.com/watch?v=jNQXAC9IVRw"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        );
        assert_eq!(
            link_copy_text("tw:live:shroud", "Live Stream"),
            "Live Stream\nhttps://www.twitch.tv/shroud"
        );
        assert_eq!(
            link_copy_text("tw:vod:123456789", ""),
            "https://www.twitch.tv/videos/123456789"
        );
        assert_eq!(
            link_copy_text("tw:clip:FunSlug-1", "Funny Clip"),
            "Funny Clip\nhttps://clips.twitch.tv/FunSlug-1"
        );
        assert_eq!(
            link_copy_text("tw:vod:123456789", "123456789"),
            "https://www.twitch.tv/videos/123456789"
        );
        assert_eq!(
            link_copy_text("tw:live:shroud", "shroud"),
            "https://www.twitch.tv/shroud"
        );
        assert_eq!(link_copy_text("tw:live:BAD", "Bad"), "Bad");

        let sub = SubTrack {
            id: 2,
            title: Some("Japanese".into()),
            lang: Some("ja".into()),
        };
        assert_eq!(sub_track_label(&sub), "Japanese (ja)");
        let sub_id_only = SubTrack {
            id: 3,
            title: None,
            lang: None,
        };
        assert_eq!(sub_track_label(&sub_id_only), "#3");
    }

    /// FM-02: `fmt_views` の日英単位切替と境界値整形（`src/lib/format.ts` 準拠）。
    #[test]
    fn fm_02_fmt_views_ja_and_en() {
        assert_eq!(fmt_views(Language::Ja, None), "");
        assert_eq!(fmt_views(Language::En, None), "");

        assert_eq!(fmt_views(Language::Ja, Some(0)), "0 回視聴");
        assert_eq!(fmt_views(Language::Ja, Some(999)), "999 回視聴");
        assert_eq!(fmt_views(Language::Ja, Some(1_234)), "1,234 回視聴");
        assert_eq!(fmt_views(Language::Ja, Some(9_999)), "9,999 回視聴");
        assert_eq!(fmt_views(Language::Ja, Some(10_000)), "1.0万回");
        assert_eq!(fmt_views(Language::Ja, Some(123_456)), "12.3万回");
        assert_eq!(fmt_views(Language::Ja, Some(100_000_000)), "1.0億回");

        assert_eq!(fmt_views(Language::En, Some(0)), "0 views");
        assert_eq!(fmt_views(Language::En, Some(999)), "999 views");
        assert_eq!(fmt_views(Language::En, Some(1_000)), "1.0K views");
        assert_eq!(fmt_views(Language::En, Some(12_345)), "12.3K views");
        assert_eq!(fmt_views(Language::En, Some(1_000_000)), "1.0M views");
        assert_eq!(fmt_views(Language::En, Some(1_500_000_000)), "1.5B views");
    }

    /// FM-03: `fmt_chat_time` のマイクロ秒→ローカル `HH:MM:SS` 整形（タイムゾーン加算・日付跨ぎ含む）。
    #[test]
    fn fm_03_fmt_chat_time_formats_hh_mm_ss_with_tz_offset() {
        // 1970-01-01 00:00:00 UTC -> UTC=00:00:00, JST(+540)=09:00:00, UTC-5(-300)=19:00:00
        assert_eq!(fmt_chat_time(0, 0), "00:00:00");
        assert_eq!(fmt_chat_time(0, 540), "09:00:00");
        assert_eq!(fmt_chat_time(0, -300), "19:00:00");

        // 23:59:59.999999 UTC -> UTC=23:59:59, JST(+540)=08:59:59
        let usec = (23 * 3600 + 59 * 60 + 59) * 1_000_000 + 999_999;
        assert_eq!(fmt_chat_time(usec, 0), "23:59:59");
        assert_eq!(fmt_chat_time(usec, 540), "08:59:59");

        // 実タイムスタンプ例: 2023-11-14 22:13:20 UTC (1_700_000_000_000_000) -> JST 07:13:20
        assert_eq!(fmt_chat_time(1_700_000_000_123_456, 0), "22:13:20");
        assert_eq!(fmt_chat_time(1_700_000_000_123_456, 540), "07:13:20");
    }

    /// FM-04: `quality_label` がプリセット外で生フォーマット式を露出しないこと・字幕/音声ラベル解決・カスタム画質解決。
    #[test]
    fn fm_04_quality_sub_and_audio_dropdown_labels() {
        // プリセット一致
        assert_eq!(
            quality_label(Language::Ja, QUALITY_PRESETS[0].format),
            t(Language::Ja, "settings.quality.preset.1080")
        );
        // 空文字は 1080p 既定
        assert_eq!(
            quality_label(Language::En, ""),
            t(Language::En, "settings.quality.preset.1080")
        );
        // プリセット外は生の式を返さず「カスタム」を返す
        let custom_expr = "bv*[height<=1440]+ba/b";
        assert_eq!(
            quality_label(Language::Ja, custom_expr),
            t(Language::Ja, "settings.quality.custom")
        );
        assert_eq!(
            quality_label(Language::En, custom_expr),
            t(Language::En, "settings.quality.custom")
        );
        assert!(!quality_label(Language::Ja, custom_expr).contains("bv*"));

        // 字幕ラベル
        let tracks = vec![
            SubTrack {
                id: 1,
                title: Some("日本語".into()),
                lang: Some("ja".into()),
            },
            SubTrack {
                id: 2,
                title: None,
                lang: Some("en".into()),
            },
        ];
        assert_eq!(
            selected_sub_label(Language::Ja, "no", &tracks),
            t(Language::Ja, "player.subtitle.off")
        );
        assert_eq!(
            selected_sub_label(Language::Ja, "auto", &tracks),
            t(Language::Ja, "player.subtitle.auto")
        );
        assert_eq!(
            selected_sub_label(Language::Ja, "", &tracks),
            t(Language::Ja, "player.subtitle.auto")
        );
        assert_eq!(
            selected_sub_label(Language::Ja, "1", &tracks),
            "日本語 (ja)"
        );
        assert_eq!(selected_sub_label(Language::Ja, "2", &tracks), "en");
        assert_eq!(selected_sub_label(Language::Ja, "99", &tracks), "#99");

        // 音声出力先ラベル
        let devices = vec![
            AudioDevice {
                name: "wasapi/speakers".into(),
                description: "Speakers (USB)".into(),
            },
            AudioDevice {
                name: "wasapi/headphones".into(),
                description: "   ".into(),
            },
        ];
        assert_eq!(
            selected_audio_device_label(Language::Ja, "", &devices),
            t(Language::Ja, "player.audioDevice.auto")
        );
        assert_eq!(
            selected_audio_device_label(Language::En, "auto", &devices),
            t(Language::En, "player.audioDevice.auto")
        );
        assert_eq!(
            selected_audio_device_label(Language::Ja, "wasapi/speakers", &devices),
            "Speakers (USB)"
        );
        assert_eq!(
            selected_audio_device_label(Language::Ja, "wasapi/headphones", &devices),
            "wasapi/headphones"
        );
        assert_eq!(
            selected_audio_device_label(Language::Ja, "wasapi/unknown", &devices),
            "wasapi/unknown"
        );

        // カスタム画質解決（優先順位と後方互換）
        assert_eq!(
            resolve_saved_custom_quality(
                Some("  bv*[height<=1440]+ba  "),
                Some(QUALITY_PRESETS[0].format)
            ),
            Some("bv*[height<=1440]+ba".to_string())
        );
        assert_eq!(
            resolve_saved_custom_quality(None, Some("bv*[height<=1440]+ba")),
            Some("bv*[height<=1440]+ba".to_string())
        );
        assert_eq!(
            resolve_saved_custom_quality(None, Some(QUALITY_PRESETS[0].format)),
            None
        );
        // 両キー不一致かつ quality.format が非プリセットなら quality.format を最優先（parse_settings_form_state と統一）
        assert_eq!(
            resolve_saved_custom_quality(Some("bv*[height<=720]+ba"), Some("bv*[height<=1440]+ba")),
            Some("bv*[height<=1440]+ba".to_string())
        );
    }

    /// PL-05: 速度プリセット一致時は値文字列、非一致時は空文字を返すこと。
    #[test]
    fn pl_05_selected_speed_preset_matching_and_non_matching() {
        for &spd in SPEED_PRESETS {
            assert_eq!(selected_speed_preset(spd), format!("{spd}"));
        }
        // 0.01 未満の誤差は最も近いプリセットへ一致する
        assert_eq!(selected_speed_preset(1.004), "1");
        assert_eq!(selected_speed_preset(1.249), "1.25");
        // プリセット外・NaN は空文字を返す
        assert_eq!(selected_speed_preset(0.9), "");
        assert_eq!(selected_speed_preset(1.1), "");
        assert_eq!(selected_speed_preset(3.0), "");
        assert_eq!(selected_speed_preset(f64::NAN), "");
    }
}
