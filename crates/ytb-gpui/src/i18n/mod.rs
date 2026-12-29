//! 段階的 i18n 基盤（`ja` / `en` 辞書 + `{name}` プレースホルダ置換 + `ui.language` 連動）。
//!
//! Phase 4-2 ではシェルと共通 UI 用のキーのみを定義し、画面固有キーは Phase 4-3〜4-8 で段階移植する。

mod en;
mod ja;

use std::collections::HashMap;
use std::sync::OnceLock;

use en::EN_MESSAGES;
use ja::JA_MESSAGES;

/// DB 設定キー（Svelte 版 `ui-prefs.ts` と完全互換）。
pub const SETTING_UI_LANGUAGE: &str = "ui.language";

static JA_MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
static EN_MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

fn ja_map() -> &'static HashMap<&'static str, &'static str> {
    JA_MAP.get_or_init(|| JA_MESSAGES.iter().copied().collect())
}

fn en_map() -> &'static HashMap<&'static str, &'static str> {
    EN_MAP.get_or_init(|| EN_MESSAGES.iter().copied().collect())
}

fn t_lookup(lang: Language, key: &str) -> Option<&'static str> {
    let map = match lang {
        Language::Ja => ja_map(),
        Language::En => en_map(),
    };
    if let Some(&v) = map.get(key) {
        return Some(v);
    }
    if lang != Language::Ja {
        if let Some(&v) = ja_map().get(key) {
            return Some(v);
        }
    }
    None
}

/// サポートする UI 言語。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Ja,
    En,
}

impl Language {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("en") => Self::En,
            _ => Self::Ja,
        }
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }
}

/// 静的辞書からキーに対応する文言を取得する。未定義キーはキー文字列をそのまま返す。
pub fn t(lang: Language, key: &'static str) -> &'static str {
    t_lookup(lang, key).unwrap_or(key)
}

/// `{name}` 形式のプレースホルダを置換した文言を返す。
/// 未定義キーの場合はキー文字列自体をテンプレートとして扱う。
pub fn t_fmt(lang: Language, key: &str, args: &[(&str, &str)]) -> String {
    let template = t_lookup(lang, key).unwrap_or(key);
    format_placeholders(template, args)
}

/// テンプレート中の `{name}` を `args` の対応値へ置換する。
pub fn format_placeholders(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];
            if let Some(&(_, value)) = args.iter().find(|&&(k, _)| k == name) {
                out.push_str(value);
            } else {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// SponsorBlock カテゴリ内部識別子を表示用ラベルへ変換する（未知カテゴリはそのまま返す）。
pub fn sponsor_category_label(lang: Language, category: &str) -> &str {
    let key = match category {
        "sponsor" => "sponsor.cat.sponsor",
        "selfpromo" => "sponsor.cat.selfpromo",
        "interaction" => "sponsor.cat.interaction",
        "intro" => "sponsor.cat.intro",
        "outro" => "sponsor.cat.outro",
        "preview" => "sponsor.cat.preview",
        "poi_highlight" => "sponsor.cat.poi_highlight",
        "music_offtopic" => "sponsor.cat.music_offtopic",
        "filler" => "sponsor.cat.filler",
        _ => return category,
    };
    t(lang, key)
}

/// SponsorBlock アクション種別（`skip` / `notify` / `off`）を表示用ラベルへ変換する。
pub fn sponsor_action_label(lang: Language, action: &str) -> &str {
    let key = match action {
        "skip" => "settings.sponsor.action.skip",
        "notify" => "settings.sponsor.action.notify",
        "off" => "settings.sponsor.action.off",
        _ => return action,
    };
    t(lang, key)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn ja_and_en_have_identical_keys() {
        let ja_keys: BTreeSet<&str> = JA_MESSAGES.iter().map(|&(k, _)| k).collect();
        let en_keys: BTreeSet<&str> = EN_MESSAGES.iter().map(|&(k, _)| k).collect();
        assert_eq!(
            ja_keys.len(),
            JA_MESSAGES.len(),
            "duplicate keys in JA_MESSAGES"
        );
        assert_eq!(
            en_keys.len(),
            EN_MESSAGES.len(),
            "duplicate keys in EN_MESSAGES"
        );
        assert_eq!(ja_keys, en_keys);
    }

    #[test]
    fn placeholder_substitution_works() {
        assert_eq!(
            t_fmt(
                Language::Ja,
                "settings.ops.exported",
                &[("path", r"C:\data")]
            ),
            r"エクスポートしました: C:\data"
        );
        assert_eq!(
            t_fmt(
                Language::En,
                "settings.ops.exported",
                &[("path", r"C:\data")]
            ),
            r"Exported: C:\data"
        );
        assert_eq!(
            format_placeholders("{a}-{b}-{missing}", &[("a", "1"), ("b", "2")]),
            "1-2-{missing}"
        );
    }

    #[test]
    fn language_from_setting_defaults_to_ja() {
        assert_eq!(Language::from_setting(None), Language::Ja);
        assert_eq!(Language::from_setting(Some("ja")), Language::Ja);
        assert_eq!(Language::from_setting(Some("en")), Language::En);
        assert_eq!(Language::from_setting(Some("fr")), Language::Ja);
    }

    #[test]
    fn undefined_key_returns_key_verbatim() {
        assert_eq!(t(Language::Ja, "missing.key"), "missing.key");
        assert_eq!(t(Language::En, "missing.key"), "missing.key");
    }

    #[test]
    fn sponsor_category_and_action_labels_localize_known_and_fallback_unknown() {
        assert_eq!(
            sponsor_category_label(Language::Ja, "sponsor"),
            "広告・提供読み"
        );
        assert_eq!(sponsor_category_label(Language::En, "intro"), "Intro");
        assert_eq!(
            sponsor_category_label(Language::Ja, "custom_unknown"),
            "custom_unknown"
        );
        assert_eq!(sponsor_action_label(Language::Ja, "skip"), "スキップ");
        assert_eq!(sponsor_action_label(Language::En, "notify"), "Notify only");
        assert_eq!(sponsor_action_label(Language::En, "other"), "other");
    }

    #[test]
    fn jtl_ui_02_jump_to_live_label_defined_for_ja_and_en() {
        assert_eq!(t(Language::Ja, "player.jumpToLive"), "ライブ先頭へ");
        assert_eq!(t(Language::En, "player.jumpToLive"), "Jump to Live");
    }

    #[test]
    fn ux_c_i18n_terminology_and_narrow_labels() {
        assert_eq!(t(Language::Ja, "common.ok"), "OK");
        assert_eq!(t(Language::En, "common.ok"), "OK");
        assert_eq!(t(Language::Ja, "player.audioDevice.refresh"), "再読み込み");
        assert_eq!(
            t(Language::Ja, "player.frameBack.tooltip"),
            "1 コマ戻す（一時停止中に有効）"
        );
        assert_eq!(
            t(Language::Ja, "player.frameForward.tooltip"),
            "1 コマ進める（一時停止中に有効）"
        );
        assert_eq!(t(Language::Ja, "player.channel.subscribing"), "登録処理中…");
        assert_eq!(
            t(Language::Ja, "livewait.addFailed"),
            "ライブ待機の登録に失敗: {message}"
        );
        assert_eq!(t(Language::En, "library.playlist.queue"), "Play from here");
        assert_eq!(t(Language::En, "library.playlist.queueStop"), "Stop queue");
        assert_eq!(
            t(Language::En, "library.playlist.queueFailed"),
            "Failed to start playlist playback: {message}"
        );
        assert_eq!(
            t(Language::Ja, "shell.status.data_dir"),
            "shell.status.data_dir"
        );
    }
}
