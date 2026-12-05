//! 時間表記・タイトル付きリンクコピー・画質プリセット・字幕ラベルの純粋ロジック。

use ytb_core::model::SubTrack;

use crate::i18n::{t, Language};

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

/// URL 形式の仮 `media_title` を空文字へ潰す（FR-34、仕様決定 BC）。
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

/// タイトル付きリンクコピー文面を組み立てる。
pub fn link_copy_text(video_id: &str, media_title: &str) -> String {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let title = sanitize_media_title(media_title);
    if title.is_empty() {
        url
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

/// 画質式の表示名を返す。プリセットに一致しなければ式そのままを返す。
pub fn quality_label(lang: Language, format: &str) -> String {
    if let Some(p) = QUALITY_PRESETS.iter().find(|p| p.format == format) {
        t(lang, p.label_key).to_string()
    } else if format.is_empty() {
        t(lang, "settings.quality.preset.1080").to_string()
    } else {
        format.to_string()
    }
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
}
