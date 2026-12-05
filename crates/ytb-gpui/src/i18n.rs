//! 段階的 i18n 基盤（`ja` / `en` 辞書 + `{name}` プレースホルダ置換 + `ui.language` 連動）。
//!
//! Phase 4-2 ではシェルと共通 UI 用のキーのみを定義し、画面固有キーは Phase 4-3〜4-8 で段階移植する。

/// DB 設定キー（Svelte 版 `ui-prefs.ts` と完全互換）。
pub const SETTING_UI_LANGUAGE: &str = "ui.language";

/// サポートする UI 言語。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Ja,
    En,
}

impl Language {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("en") => Self::En,
            _ => Self::Ja,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }
}

/// 静的辞書からキーに対応する文言を取得する。未定義キーはキー文字列をそのまま返す。
pub fn t(lang: Language, key: &str) -> &str {
    let table = match lang {
        Language::Ja => JA_MESSAGES,
        Language::En => EN_MESSAGES,
    };
    for &(k, v) in table {
        if k == key {
            return v;
        }
    }
    // 未定義時は ja フォールバックを試す
    if lang != Language::Ja {
        for &(k, v) in JA_MESSAGES {
            if k == key {
                return v;
            }
        }
    }
    key
}

/// `{name}` 形式のプレースホルダを置換した文言を返す。
/// 未定義キーの場合はキー文字列自体をテンプレートとして扱う。
pub fn t_fmt(lang: Language, key: &str, args: &[(&str, &str)]) -> String {
    let template = t(lang, key);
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

const JA_MESSAGES: &[(&str, &str)] = &[
    ("app.title", "yt-browser (GPUI)"),
    ("app.subtitle", "Phase 4-2 ネイティブシェル・共通 UI 基盤"),
    ("nav.shell", "シェル"),
    ("nav.components", "UI 部品"),
    ("nav.virtual_list", "仮想リスト"),
    ("nav.image_cache", "画像キャッシュ"),
    ("nav.os_bridge", "OS 連携"),
    ("settings.ui.theme", "配色テーマ"),
    ("settings.ui.theme.dark", "ダーク"),
    ("settings.ui.theme.light", "ライト"),
    ("settings.ui.theme.system", "システムに合わせる"),
    ("settings.ui.density", "表示密度"),
    ("settings.ui.density.comfortable", "標準"),
    ("settings.ui.density.compact", "コンパクト"),
    ("settings.ui.language", "UI 言語"),
    ("settings.ui.language.ja", "日本語"),
    ("settings.ui.language.en", "English"),
    ("common.close", "閉じる"),
    ("common.cancel", "キャンセル"),
    ("common.confirm", "確定"),
    ("common.open", "開く"),
    ("common.enabled", "有効"),
    ("common.disabled", "無効"),
    ("shell.status.data_dir", "データ保存先: {path}"),
    ("shell.status.mode.isolated", "隔離ベンチモード（IPC・レジストリ抑止）"),
    ("shell.status.mode.custom", "開発分離モード（YB_DATA_DIR）"),
    ("shell.status.mode.default", "標準モード（Tauri 版互換パス）"),
    ("shell.status.db_ok", "SQLite 接続: 正常"),
    ("shell.status.deep_link", "最新 deep link: {url}"),
    ("shell.status.deep_link_none", "最新 deep link: 未受信"),
    ("shell.input.placeholder", "日本語 IME 入力・Enter 確定をテスト..."),
    ("shell.input.submitted", "確定テキスト: {text}"),
    ("shell.toggle.disable_input", "入力欄を無効化"),
    ("shell.modal.open", "モーダルを開く"),
    ("shell.modal.title", "モーダル確認（ESC で閉じる）"),
    ("shell.modal.body", "フォーカストラップと ESC キーによる閉鎖を確認できます。"),
    ("shell.toast.show", "トースト表示"),
    ("shell.toast.sample", "トースト通知 #{count}（× または自動消去）"),
    ("shell.vlist.summary", "全 {total} 件（表示密度: {density} / 可視範囲＋オーバースキャンのみ描画）"),
    ("shell.vlist.row", "行 #{index} — 仮想リスト項目（定数描画）"),
    ("shell.cache.summary", "キャッシュ: {items}/{max_items} 枚 ・ {bytes}/{max_bytes} B ・ エビクション: {evictions} 回"),
    ("shell.cache.load_demo", "デモ画像をキャッシュ投入 (+4 枚)"),
    ("shell.cache.clear", "キャッシュ全消去"),
    ("shell.os.copy_clip", "クリップボードへコピー"),
    ("shell.os.read_clip", "クリップボード読取"),
    ("shell.os.copied", "クリップボードへコピーしました"),
    ("shell.os.clip_value", "クリップボード内容: {text}"),
    ("shell.os.open_dialog", "ファイル選択ダイアログ"),
    ("shell.os.save_dialog", "保存先ダイアログ"),
    ("shell.os.dialog_result", "ダイアログ結果: {path}"),
    ("shell.os.notify", "デスクトップ通知テスト"),
    ("shell.os.notify_title", "yt-browser (GPUI)"),
    ("shell.os.notify_body", "Windows デスクトップ通知のテストです"),
    ("shell.os.open_data_dir", "データフォルダを開く"),
    ("shell.os.monitors", "接続モニター数: {count}"),
];

const EN_MESSAGES: &[(&str, &str)] = &[
    ("app.title", "yt-browser (GPUI)"),
    ("app.subtitle", "Phase 4-2 Native Shell & UI Foundation"),
    ("nav.shell", "Shell"),
    ("nav.components", "Components"),
    ("nav.virtual_list", "Virtual List"),
    ("nav.image_cache", "Image Cache"),
    ("nav.os_bridge", "OS Bridge"),
    ("settings.ui.theme", "Color theme"),
    ("settings.ui.theme.dark", "Dark"),
    ("settings.ui.theme.light", "Light"),
    ("settings.ui.theme.system", "Follow system"),
    ("settings.ui.density", "List density"),
    ("settings.ui.density.comfortable", "Comfortable"),
    ("settings.ui.density.compact", "Compact"),
    ("settings.ui.language", "UI language"),
    ("settings.ui.language.ja", "日本語"),
    ("settings.ui.language.en", "English"),
    ("common.close", "Close"),
    ("common.cancel", "Cancel"),
    ("common.confirm", "Confirm"),
    ("common.open", "Open"),
    ("common.enabled", "Enabled"),
    ("common.disabled", "Disabled"),
    ("shell.status.data_dir", "Data directory: {path}"),
    (
        "shell.status.mode.isolated",
        "Isolated perf mode (IPC & registry suppressed)",
    ),
    (
        "shell.status.mode.custom",
        "Dev isolated mode (YB_DATA_DIR)",
    ),
    (
        "shell.status.mode.default",
        "Standard mode (Tauri-compatible path)",
    ),
    ("shell.status.db_ok", "SQLite connection: OK"),
    ("shell.status.deep_link", "Latest deep link: {url}"),
    ("shell.status.deep_link_none", "Latest deep link: none"),
    (
        "shell.input.placeholder",
        "Test Japanese IME input and Enter submit...",
    ),
    ("shell.input.submitted", "Submitted text: {text}"),
    ("shell.toggle.disable_input", "Disable text input"),
    ("shell.modal.open", "Open modal"),
    ("shell.modal.title", "Modal dialog (press ESC to close)"),
    (
        "shell.modal.body",
        "Verify focus trap and ESC key dismissal.",
    ),
    ("shell.toast.show", "Show toast"),
    (
        "shell.toast.sample",
        "Toast notification #{count} (dismiss or auto-hide)",
    ),
    (
        "shell.vlist.summary",
        "{total} items total (density: {density} / visible + overscan only)",
    ),
    (
        "shell.vlist.row",
        "Row #{index} — Virtual list item (constant-time render)",
    ),
    (
        "shell.cache.summary",
        "Cache: {items}/{max_items} items · {bytes}/{max_bytes} B · Evictions: {evictions}",
    ),
    ("shell.cache.load_demo", "Insert demo images (+4)"),
    ("shell.cache.clear", "Clear cache"),
    ("shell.os.copy_clip", "Copy to clipboard"),
    ("shell.os.read_clip", "Read clipboard"),
    ("shell.os.copied", "Copied to clipboard"),
    ("shell.os.clip_value", "Clipboard value: {text}"),
    ("shell.os.open_dialog", "Open file dialog"),
    ("shell.os.save_dialog", "Save file dialog"),
    ("shell.os.dialog_result", "Dialog result: {path}"),
    ("shell.os.notify", "Test desktop notification"),
    ("shell.os.notify_title", "yt-browser (GPUI)"),
    ("shell.os.notify_body", "Windows desktop notification test"),
    ("shell.os.open_data_dir", "Reveal data folder"),
    ("shell.os.monitors", "Connected monitors: {count}"),
];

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
                "shell.status.data_dir",
                &[("path", r"C:\data")]
            ),
            r"データ保存先: C:\data"
        );
        assert_eq!(
            t_fmt(
                Language::En,
                "shell.status.data_dir",
                &[("path", r"C:\data")]
            ),
            r"Data directory: C:\data"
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
}
