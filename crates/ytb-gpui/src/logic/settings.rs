//! `/settings` 画面の純粋ロジック（定数・フォーム状態・DB 読込・差分・保存計画・バリデーション・節検索）。
//!
//! `src/lib/settings-consts.ts`・`settings-diff-logic.ts`・`settings-save-logic.ts`・
//! `settings-filter.ts` の仕様を GPUI 向けに移植した UI 非依存モジュール。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ytb_core::model::MonitorInfo;

use crate::i18n::{t, t_fmt, Language};
use crate::theme::UiFontFamily;

/// カスタム画質式の選択肢値。
pub const CUSTOM_QUALITY: &str = "custom";

/// `pip.geometry` の既定値（`ytb-core::mpv::DEFAULT_PIP_GEOMETRY` と同一）。
pub const DEFAULT_PIP_GEOMETRY: &str = "480x270-40-40";

/// `ui.confirm_unsaved` の設定キー。
pub const SETTING_UI_CONFIRM_UNSAVED: &str = "ui.confirm_unsaved";

/// 画質プリセット定義。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QualityPreset {
    pub label_key: &'static str,
    pub format: &'static str,
}

/// 画質式（`ytdl-format`）プリセット表（`src/lib/quality.ts` 準拠）。
pub const QUALITY_PRESETS: &[QualityPreset; 4] = &[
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

/// SponsorBlock の 9 カテゴリ（`src/lib/settings-consts.ts` 準拠）。
pub const SPONSOR_CATEGORIES: &[&str; 9] = &[
    "sponsor",
    "selfpromo",
    "interaction",
    "intro",
    "outro",
    "preview",
    "poi_highlight",
    "music_offtopic",
    "filler",
];

/// SponsorBlock の動作選択肢。
pub const SPONSOR_ACTIONS: &[&str; 3] = &["skip", "notify", "off"];

/// HDR トーンマッピングの選択肢 ID（ドット入り mpv 値との対応は `tone_mapping_to_mpv` で変換）。
pub const TONE_MAPPINGS: &[&str; 10] = &[
    "auto", "clip", "hable", "mobius", "reinhard", "gamma", "linear", "spline", "bt2390", "bt2446a",
];

/// HDR ピーク輝度計測の選択肢。
pub const COMPUTE_PEAK_OPTIONS: &[&str; 3] = &["auto", "yes", "no"];

/// `mpv --hwdec` の選択肢（`ytb-core::mpv::is_valid_hwdec` と一致）。
pub const HWDEC_MODES: &[&str; 11] = &[
    "auto-safe",
    "auto",
    "auto-copy",
    "d3d11va",
    "d3d11va-copy",
    "dxva2",
    "dxva2-copy",
    "nvdec",
    "nvdec-copy",
    "vulkan",
    "no",
];

/// `mpv --demuxer-max-bytes` の選択肢。
pub const DEMUXER_MAX_BYTES_OPTIONS: &[&str; 7] = &[
    "16MiB", "32MiB", "48MiB", "64MiB", "128MiB", "256MiB", "mpv",
];

/// `mpv --demuxer-max-back-bytes` の選択肢。
pub const DEMUXER_MAX_BACK_BYTES_OPTIONS: &[&str; 6] =
    &["8MiB", "16MiB", "32MiB", "64MiB", "128MiB", "mpv"];

/// ライブ待機開始時アクションの選択肢。
pub const LIVE_WAIT_ACTIONS: &[&str; 2] = &["play", "notify"];

/// 再生バックエンド（`player.backend`）の選択肢。
pub const PLAYER_BACKEND_OPTIONS: &[&str; 2] = &["ytb-player", "mpv"];

/// `/settings` で読み書きする全 39 設定キー（`src/lib/settings-save-logic.ts` 準拠 + GPUI 独自 `ui.font_family` + `player.backend`）。
pub const SETTING_KEYS: &[&str; 39] = &[
    "quality.format",
    "sponsor.categories",
    "sponsor.show_segments",
    "wheel.volume_delta",
    "pip.default",
    "pip.fit_aspect",
    "pip.geometry",
    "pip.quality.format",
    "feed.show_shorts",
    "feed.notify_new",
    "feed.auto_read_played",
    "feed.auto_read_days",
    "live_wait.action",
    "ui.shortcuts",
    "chat.popup_show_author",
    "chat.popup_font_size",
    "chat.popup_opacity",
    "chat.popup_close_on_end",
    "player.backend",
    "player.initial_speed",
    "player.initial_volume",
    "player.navigate_on_play",
    "window.screen",
    "player.close_on_eof",
    "ui.theme",
    "ui.density",
    "ui.font_family",
    "ui.language",
    "ui.confirm_unsaved",
    "hdr.tone_mapping",
    "hdr.compute_peak",
    "mpv.extra_args",
    "mpv.network_timeout_ms",
    "mpv.hwdec",
    "mpv.demuxer_max_bytes",
    "mpv.demuxer_max_back_bytes",
    "ytdlp.path",
    "ytdlp.po_token",
    "youtube.api_key",
];

/// トーンマッピング選択肢 ID を mpv の `--tone-mapping` 実値へ変換する。
pub fn tone_mapping_to_mpv(id: &str) -> &str {
    match id {
        "bt2390" => "bt.2390",
        "bt2446a" => "bt.2446a",
        other => other,
    }
}

/// DB 保存値（mpv 実値または ID）をトーンマッピング選択肢 ID へ解決する。
pub fn tone_mapping_from_mpv(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    match trimmed {
        "bt.2390" => Some("bt2390"),
        "bt.2446a" => Some("bt2446a"),
        _ => TONE_MAPPINGS.iter().copied().find(|&id| id == trimmed),
    }
}

/// SponsorBlock カテゴリの i18n キーを返す。
pub fn sponsor_category_label_key(cat: &str) -> &'static str {
    match cat {
        "sponsor" => "sponsor.cat.sponsor",
        "selfpromo" => "sponsor.cat.selfpromo",
        "interaction" => "sponsor.cat.interaction",
        "intro" => "sponsor.cat.intro",
        "outro" => "sponsor.cat.outro",
        "preview" => "sponsor.cat.preview",
        "poi_highlight" => "sponsor.cat.poi_highlight",
        "music_offtopic" => "sponsor.cat.music_offtopic",
        "filler" => "sponsor.cat.filler",
        _ => "sponsor.cat.sponsor",
    }
}

/// SponsorBlock 動作の i18n キーを返す。
pub fn sponsor_action_label_key(action: &str) -> &'static str {
    match action {
        "skip" => "settings.sponsor.action.skip",
        "notify" => "settings.sponsor.action.notify",
        _ => "settings.sponsor.action.off",
    }
}

/// テーマ設定値の i18n キーを返す。
pub fn theme_label_key(value: &str) -> &'static str {
    match value {
        "light" => "settings.ui.theme.light",
        "system" => "settings.ui.theme.system",
        _ => "settings.ui.theme.dark",
    }
}

/// 表示密度設定値の i18n キーを返す。
pub fn density_label_key(value: &str) -> &'static str {
    match value {
        "compact" => "settings.ui.density.compact",
        _ => "settings.ui.density.comfortable",
    }
}

/// UI フォント設定値の i18n キーを返す。
pub fn font_family_label_key(value: &str) -> &'static str {
    match value {
        "biz_udp_gothic" => "settings.ui.fontFamily.bizUdpGothic",
        "system" => "settings.ui.fontFamily.system",
        _ => "settings.ui.fontFamily.meiryoUi",
    }
}

/// 言語設定値の i18n キーを返す。
pub fn language_label_key(value: &str) -> &'static str {
    match value {
        "en" => "settings.ui.language.en",
        _ => "settings.ui.language.ja",
    }
}

/// ライブ待機アクションの i18n キーを返す。
pub fn live_wait_action_label_key(value: &str) -> &'static str {
    match value {
        "notify" => "settings.livewait.action.notify",
        _ => "settings.livewait.action.play",
    }
}

/// HDR ピーク輝度計測の i18n キーを返す。
pub fn compute_peak_label_key(value: &str) -> &'static str {
    match value {
        "yes" => "settings.hdr.yes",
        "no" => "settings.hdr.no",
        _ => "settings.hdr.auto",
    }
}

/// `/settings` 設定画面の 21 節識別子（Phase 4-8a 14 節 + Phase 4-8b 管理・運用 6 節 + Phase 4-8c 更新 1 節）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingsSectionId {
    Quality,
    Wheel,
    Player,
    Pip,
    Window,
    Hdr,
    Sponsor,
    Feed,
    Categories,
    LiveWait,
    Shortcuts,
    ChatPopup,
    Ui,
    Blocked,
    Filters,
    NgUsers,
    Deps,
    Diag,
    Ops,
    Notices,
    Update,
}

/// 節検索定義（`src/lib/settings-filter.ts` の全 21 節）。
#[derive(Clone, Copy, Debug)]
pub struct SettingsSectionDef {
    pub id: SettingsSectionId,
    pub label_keys: &'static [&'static str],
    pub extra_labels: &'static [&'static str],
}

/// `/settings` の全 21 節定義一覧（画面表示順）。
pub const SETTINGS_SECTION_DEFS: &[SettingsSectionDef; 21] = &[
    SettingsSectionDef {
        id: SettingsSectionId::Quality,
        label_keys: &[
            "settings.quality.title",
            "settings.quality.format.label",
            "settings.quality.custom",
        ],
        extra_labels: &["quality.format", "ytdl-format"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Wheel,
        label_keys: &["settings.wheel.title", "settings.wheel.volumeDelta"],
        extra_labels: &["wheel.volume_delta"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Player,
        label_keys: &[
            "settings.player.title",
            "settings.player.backend",
            "settings.player.initialSpeed",
            "settings.player.initialVolume",
            "settings.player.navigateOnPlay",
        ],
        extra_labels: &["player.backend", "player.navigate_on_play"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Pip,
        label_keys: &[
            "settings.pip.title",
            "settings.pip.default",
            "settings.pip.fitAspect",
            "settings.pip.geometry",
            "settings.pip.quality",
        ],
        extra_labels: &["pip.default", "pip.fit_aspect", "pip.geometry"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Window,
        label_keys: &[
            "settings.window.title",
            "settings.window.screen",
            "settings.window.closeOnEof",
        ],
        extra_labels: &["window.screen", "player.close_on_eof"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Hdr,
        label_keys: &[
            "settings.hdr.title",
            "settings.hdr.toneMapping",
            "settings.hdr.computePeak",
            "settings.hdr.extraArgs",
            "settings.hdr.networkTimeout",
            "settings.hdr.hwdec",
            "settings.hdr.demuxerMaxBytes",
            "settings.hdr.demuxerMaxBackBytes",
        ],
        extra_labels: &["mpv", "hwdec", "demuxer", "hdr"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Sponsor,
        label_keys: &["settings.sponsor.title", "settings.sponsor.showSegments"],
        extra_labels: &["sponsorblock", "sponsor.categories"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Feed,
        label_keys: &[
            "settings.feed.title",
            "settings.feed.showShorts",
            "settings.feed.notifyNew",
            "settings.feed.autoReadPlayed",
            "settings.feed.autoReadDays",
        ],
        extra_labels: &["shorts", "feed.show_shorts"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Categories,
        label_keys: &["settings.categories.title"],
        extra_labels: &["category", "reorder"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::LiveWait,
        label_keys: &["settings.livewait.title", "settings.livewait.action"],
        extra_labels: &["live_wait.action"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Shortcuts,
        label_keys: &["settings.shortcuts.title", "settings.shortcuts.enabled"],
        extra_labels: &["ui.shortcuts"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::ChatPopup,
        label_keys: &[
            "settings.chatpopup.title",
            "settings.chatpopup.showAuthor",
            "settings.chatpopup.fontSize",
            "settings.chatpopup.opacity",
            "settings.chatpopup.closeOnEnd",
        ],
        extra_labels: &["chat.popup_close_on_end"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Ui,
        label_keys: &[
            "settings.ui.title",
            "settings.ui.theme",
            "settings.ui.density",
            "settings.ui.fontFamily",
            "settings.ui.language",
            "settings.ui.confirmUnsaved",
        ],
        extra_labels: &[
            "ui.confirm_unsaved",
            "ui.theme",
            "ui.density",
            "ui.font_family",
            "ui.language",
        ],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Blocked,
        label_keys: &["blocked.title"],
        extra_labels: &["block", "channel"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Filters,
        label_keys: &[
            "settings.filters.title",
            "settings.filters.target",
            "settings.filters.kind",
        ],
        extra_labels: &["ng", "regex", "highlight"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::NgUsers,
        label_keys: &["settings.ngusers.title"],
        extra_labels: &["chat_author", "ng"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Deps,
        label_keys: &[
            "settings.deps.title",
            "settings.deps.ytdlpPath",
            "settings.deps.poToken",
            "settings.deps.youtubeApiKey",
        ],
        extra_labels: &[
            "yt-dlp",
            "ytdlp.path",
            "ytdlp.po_token",
            "po token",
            "youtube.api_key",
            "api key",
            "youtube data api",
        ],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Diag,
        label_keys: &["settings.diag.title"],
        extra_labels: &["mpv", "yt-dlp", "deno"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Ops,
        label_keys: &[
            "settings.ops.title",
            "settings.ops.export",
            "settings.ops.export.label",
            "settings.ops.import",
            "settings.ops.import.label",
            "settings.ops.diag",
            "settings.ops.dbSize",
            "settings.ops.vacuum",
            "settings.ops.vacuum.label",
            "settings.ops.cleanup",
            "settings.ops.cleanup.label",
        ],
        extra_labels: &["backup", "json", "zip", "sqlite"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Notices,
        label_keys: &["settings.notices.title"],
        extra_labels: &["toast", "history"],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Update,
        label_keys: &["settings.update.title", "settings.update.check"],
        extra_labels: &["update", "version"],
    },
];

/// 1 節が絞り込みクエリに一致するか判定する（空クエリは常に一致、大小文字無視部分一致）。
pub fn section_matches(query: &str, labels: &[String]) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    labels.iter().any(|label| label.to_lowercase().contains(&q))
}

/// 絞り込みクエリに一致する節 ID 集合を返す（空・空白のみなら全 21 節）。
pub fn filter_section_ids(query: &str, lang: Language) -> BTreeSet<SettingsSectionId> {
    let q = query.trim();
    if q.is_empty() {
        return SETTINGS_SECTION_DEFS.iter().map(|def| def.id).collect();
    }
    let q_lower = q.to_lowercase();
    let mut visible = BTreeSet::new();
    for def in SETTINGS_SECTION_DEFS {
        let hit = def
            .label_keys
            .iter()
            .any(|k| t(lang, k).to_lowercase().contains(&q_lower))
            || def
                .extra_labels
                .iter()
                .any(|s| s.to_lowercase().contains(&q_lower));
        if hit {
            visible.insert(def.id);
        }
    }
    visible
}

/// `/settings` 画面で編集・保存する全設定フォーム状態（38 設定対応）。
///
/// 数値入力欄は不正文字列入力中も差分検出・保存時検証ができるようテキストのまま保持する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsFormState {
    pub selected: String,
    pub custom_format: String,
    pub sponsor_actions: BTreeMap<String, String>,
    pub sponsor_show_segments: bool,
    pub wheel_delta: String,
    pub pip_default: bool,
    pub pip_fit_aspect: bool,
    pub pip_geometry: String,
    pub pip_quality: String,
    pub feed_show_shorts: bool,
    pub feed_notify_new: bool,
    pub feed_auto_read_played: bool,
    pub feed_auto_read_days: String,
    pub live_wait_action: String,
    pub shortcuts_on: bool,
    pub chat_show_author: bool,
    pub chat_font_size: String,
    pub chat_opacity: String,
    pub chat_close_on_end: bool,
    pub player_backend: String,
    pub initial_speed: String,
    pub initial_volume: String,
    pub window_screen: String,
    pub close_on_eof: bool,
    pub ui_theme: String,
    pub ui_density: String,
    pub ui_font_family: String,
    pub ui_language: String,
    pub confirm_unsaved: bool,
    pub navigate_on_play: bool,
    pub tone_mapping: String,
    pub compute_peak: String,
    pub mpv_extra_args: String,
    pub mpv_network_timeout: String,
    pub mpv_hwdec: String,
    pub mpv_demuxer_max_bytes: String,
    pub mpv_demuxer_max_back_bytes: String,
    pub ytdlp_path: String,
    pub po_token: String,
    pub youtube_api_key: String,
}

/// 既定値で初期化した設定フォーム状態を返す。
pub fn default_settings_form_state() -> SettingsFormState {
    let mut sponsor_actions = BTreeMap::new();
    for &cat in SPONSOR_CATEGORIES {
        let action = if cat == "sponsor" { "skip" } else { "off" };
        sponsor_actions.insert(cat.to_string(), action.to_string());
    }
    SettingsFormState {
        selected: QUALITY_PRESETS[0].format.to_string(),
        custom_format: String::new(),
        sponsor_actions,
        sponsor_show_segments: true,
        wheel_delta: "2".to_string(),
        pip_default: true,
        pip_fit_aspect: true,
        pip_geometry: DEFAULT_PIP_GEOMETRY.to_string(),
        pip_quality: String::new(),
        feed_show_shorts: false,
        feed_notify_new: false,
        feed_auto_read_played: false,
        feed_auto_read_days: "0".to_string(),
        live_wait_action: "play".to_string(),
        shortcuts_on: false,
        chat_show_author: false,
        chat_font_size: String::new(),
        chat_opacity: String::new(),
        chat_close_on_end: true,
        player_backend: "ytb-player".to_string(),
        initial_speed: String::new(),
        initial_volume: String::new(),
        window_screen: String::new(),
        close_on_eof: false,
        ui_theme: "dark".to_string(),
        ui_density: "comfortable".to_string(),
        ui_font_family: UiFontFamily::default().as_str().to_string(),
        ui_language: "ja".to_string(),
        confirm_unsaved: true,
        navigate_on_play: true,
        tone_mapping: "auto".to_string(),
        compute_peak: "auto".to_string(),
        mpv_extra_args: String::new(),
        mpv_network_timeout: String::new(),
        mpv_hwdec: "auto-safe".to_string(),
        mpv_demuxer_max_bytes: "48MiB".to_string(),
        mpv_demuxer_max_back_bytes: "16MiB".to_string(),
        ytdlp_path: String::new(),
        po_token: String::new(),
        youtube_api_key: String::new(),
    }
}

/// `on` / `true` / `1` / `yes`（大小文字・前後空白許容）のみ `true`、その他・未設定は `false`。
pub fn parse_on_off_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        )
    })
    .unwrap_or(false)
}

/// `off` / `false` / `0` / `no`（大小文字・前後空白許容）のみ `false`、その他・未設定は `true`。
pub fn parse_off_disabled_enabled(raw: Option<&str>) -> bool {
    raw.map(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "0" | "no"
        )
    })
    .unwrap_or(true)
}

/// `ui.confirm_unsaved` の設定解釈（既定 `true`）。
pub fn ui_confirm_unsaved_enabled(raw: Option<&str>) -> bool {
    parse_off_disabled_enabled(raw)
}

/// `feed.auto_read_days` の保存値を 0 以上の日数へ解釈する（1 以上の整数のみ受理、その他は 0）。
pub fn parse_feed_auto_read_days(raw: Option<&str>) -> u64 {
    let Some(s) = raw.map(str::trim) else {
        return 0;
    };
    if s.is_empty() {
        return 0;
    }
    match s.parse::<i64>() {
        Ok(n) if n > 0 => n as u64,
        _ => 0,
    }
}

/// `pip.geometry` の形式検証（`WxH` + 任意の `±x±y`、2〜5 桁の数値部）。
pub fn is_valid_pip_geometry(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let pos_at = trimmed.find(['+', '-']).unwrap_or(trimmed.len());
    let (wh, pos) = trimmed.split_at(pos_at);
    let Some((w, h)) = wh.split_once('x') else {
        return false;
    };
    let is_digits_2_5 =
        |p: &str| (2..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    if !is_digits_2_5(w) || !is_digits_2_5(h) {
        return false;
    }
    if pos.is_empty() {
        return true;
    }
    // `±x±y` 形式（符号 + 1〜5 桁が 2 回）
    let mut rest = pos;
    for _ in 0..2 {
        let Some(first) = rest.as_bytes().first() else {
            return false;
        };
        if *first != b'+' && *first != b'-' {
            return false;
        }
        rest = &rest[1..];
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if !(1..=5).contains(&digits_len) {
            return false;
        }
        rest = &rest[digits_len..];
    }
    rest.is_empty()
}

fn parse_optional_finite_text(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim) else {
        return String::new();
    };
    if s.is_empty() {
        return String::new();
    }
    match s.parse::<f64>() {
        Ok(n) if n.is_finite() => format_clean_number(n, s),
        _ => String::new(),
    }
}

fn format_clean_number(n: f64, fallback: &str) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else if fallback.parse::<f64>().ok() == Some(n) {
        fallback.to_string()
    } else {
        n.to_string()
    }
}

/// DB から読み込んだキー別の生文字列群を `SettingsFormState` へ変換する。
pub fn parse_settings_form_state(values: &HashMap<String, Option<String>>) -> SettingsFormState {
    let raw = |k: &str| -> Option<&str> { values.get(k).and_then(|v| v.as_deref()) };

    let mut next = default_settings_form_state();

    if let Some(stored) = raw("quality.format")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if QUALITY_PRESETS.iter().any(|p| p.format == stored) {
            next.selected = stored.to_string();
        } else {
            next.selected = CUSTOM_QUALITY.to_string();
            next.custom_format = stored.to_string();
        }
    }

    next.pip_default = parse_off_disabled_enabled(raw("pip.default"));
    next.pip_fit_aspect = parse_off_disabled_enabled(raw("pip.fit_aspect"));
    if let Some(geo) = raw("pip.geometry").map(str::trim) {
        if is_valid_pip_geometry(geo) {
            next.pip_geometry = geo.to_string();
        }
    }
    if let Some(pq) = raw("pip.quality.format") {
        next.pip_quality = pq.trim().to_string();
    }

    next.feed_show_shorts = parse_on_off_enabled(raw("feed.show_shorts"));
    next.feed_notify_new = parse_on_off_enabled(raw("feed.notify_new"));
    next.feed_auto_read_played = parse_on_off_enabled(raw("feed.auto_read_played"));
    next.feed_auto_read_days = parse_feed_auto_read_days(raw("feed.auto_read_days")).to_string();

    next.live_wait_action = match raw("live_wait.action").map(str::trim) {
        Some("notify") => "notify".to_string(),
        _ => "play".to_string(),
    };
    next.shortcuts_on = parse_on_off_enabled(raw("ui.shortcuts"));

    next.chat_show_author = parse_on_off_enabled(raw("chat.popup_show_author"));
    if let Some(s) = raw("chat.popup_font_size") {
        next.chat_font_size = s.trim().to_string();
    }
    if let Some(s) = raw("chat.popup_opacity") {
        next.chat_opacity = s.trim().to_string();
    }
    next.chat_close_on_end = parse_off_disabled_enabled(raw("chat.popup_close_on_end"));

    next.player_backend = ytb_core::mpv::player_backend(raw("player.backend").map(str::to_string))
        .as_str()
        .to_string();
    next.initial_speed = parse_optional_finite_text(raw("player.initial_speed"));
    next.initial_volume = parse_optional_finite_text(raw("player.initial_volume"));
    next.navigate_on_play = parse_off_disabled_enabled(raw("player.navigate_on_play"));

    if let Some(screen) = raw("window.screen") {
        next.window_screen = screen.trim().to_string();
    }
    next.close_on_eof = parse_on_off_enabled(raw("player.close_on_eof"));

    next.ui_theme = match raw("ui.theme")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("light") => "light".to_string(),
        Some("system") => "system".to_string(),
        _ => "dark".to_string(),
    };
    next.ui_density = match raw("ui.density")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("compact") => "compact".to_string(),
        _ => "comfortable".to_string(),
    };
    next.ui_font_family = UiFontFamily::from_setting(raw("ui.font_family"))
        .as_str()
        .to_string();
    next.ui_language = match raw("ui.language")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("en") => "en".to_string(),
        _ => "ja".to_string(),
    };
    next.confirm_unsaved = ui_confirm_unsaved_enabled(raw("ui.confirm_unsaved"));

    if let Some(tone) = raw("hdr.tone_mapping").and_then(tone_mapping_from_mpv) {
        next.tone_mapping = tone.to_string();
    }
    if let Some(peak) = raw("hdr.compute_peak").map(str::trim) {
        if COMPUTE_PEAK_OPTIONS.contains(&peak) {
            next.compute_peak = peak.to_string();
        }
    }
    if let Some(extra) = raw("mpv.extra_args") {
        next.mpv_extra_args = extra.to_string();
    }
    next.mpv_network_timeout = parse_optional_finite_text(raw("mpv.network_timeout_ms"));
    if let Some(hw) = raw("mpv.hwdec").map(str::trim) {
        if HWDEC_MODES.contains(&hw) {
            next.mpv_hwdec = hw.to_string();
        }
    }
    if let Some(v) = raw("mpv.demuxer_max_bytes").map(str::trim) {
        if DEMUXER_MAX_BYTES_OPTIONS.contains(&v) {
            next.mpv_demuxer_max_bytes = v.to_string();
        }
    }
    if let Some(v) = raw("mpv.demuxer_max_back_bytes").map(str::trim) {
        if DEMUXER_MAX_BACK_BYTES_OPTIONS.contains(&v) {
            next.mpv_demuxer_max_back_bytes = v.to_string();
        }
    }

    if let Some(p) = raw("ytdlp.path") {
        next.ytdlp_path = p.trim().to_string();
    }
    if let Some(tok) = raw("ytdlp.po_token") {
        next.po_token = tok.trim().to_string();
    }
    if let Some(api_key) = raw("youtube.api_key") {
        next.youtube_api_key = api_key.trim().to_string();
    }

    if let Some(w_raw) = raw("wheel.volume_delta").map(str::trim) {
        if let Ok(n) = w_raw.parse::<f64>() {
            if n.is_finite() {
                next.wheel_delta = format_clean_number(n, w_raw);
            }
        }
    }

    // 未設定・その他の値は on（前後空白・大小文字無視で off/false/0/no のみ false、ShellView の setting_off_disabled と同一）
    next.sponsor_show_segments = parse_off_disabled_enabled(raw("sponsor.show_segments"));
    if let Some(sponsor_raw) = raw("sponsor.categories").filter(|s| !s.is_empty()) {
        if let Ok(parsed) = serde_json::from_str::<HashMap<String, String>>(sponsor_raw) {
            for &cat in SPONSOR_CATEGORIES {
                if let Some(act) = parsed.get(cat) {
                    if SPONSOR_ACTIONS.contains(&act.as_str()) {
                        next.sponsor_actions.insert(cat.to_string(), act.clone());
                    }
                }
            }
        }
    }

    next
}

/// 画質設定の実効式（プリセット時はその式、カスタム時はトリム済み入力式）。
pub fn effective_quality_format(selected: &str, custom_format: &str) -> String {
    if selected == CUSTOM_QUALITY {
        custom_format.trim().to_string()
    } else {
        selected.to_string()
    }
}

/// 変更内容の 1 項目（未保存変更バー・離脱確認ダイアログ表示用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsChangeItem {
    pub id: String,
    pub section_label: String,
    pub field_label: String,
    pub before_text: String,
    pub after_text: String,
    pub note: Option<String>,
}

fn quality_text(selected: &str, custom_format: &str, lang: Language) -> String {
    if selected == CUSTOM_QUALITY {
        let trimmed = custom_format.trim();
        if trimmed.is_empty() {
            t(lang, "settings.value.qualityEmpty").to_string()
        } else {
            t_fmt(lang, "settings.value.customFormat", &[("format", trimmed)])
        }
    } else if let Some(preset) = QUALITY_PRESETS.iter().find(|p| p.format == selected) {
        t(lang, preset.label_key).to_string()
    } else {
        selected.to_string()
    }
}

/// モニター選択値の表示文言を整形する。
pub fn format_screen_label(screen: &str, monitors: &[MonitorInfo], lang: Language) -> String {
    if screen.is_empty() {
        return t(lang, "settings.window.screen.auto").to_string();
    }
    let Some(found) = monitors.iter().find(|m| m.name.as_deref() == Some(screen)) else {
        return t_fmt(lang, "settings.window.screen.missing", &[("name", screen)]);
    };
    let dims = format!("{}x{}", found.width, found.height);
    if found.primary {
        t_fmt(
            lang,
            "settings.window.monitorPrimary",
            &[("name", screen), ("dims", &dims)],
        )
    } else {
        t_fmt(
            lang,
            "settings.window.monitor",
            &[("name", screen), ("dims", &dims)],
        )
    }
}

/// 保存済みスナップショットと現在の編集値を比較し、画面表示順の変更内容一覧を返す。
pub fn diff_settings_form_state(
    saved: &SettingsFormState,
    current: &SettingsFormState,
    lang: Language,
    monitors: &[MonitorInfo],
) -> Vec<SettingsChangeItem> {
    let mut items = Vec::new();

    let bool_text = |v: bool| -> String {
        if v {
            t(lang, "settings.value.on").to_string()
        } else {
            t(lang, "settings.value.off").to_string()
        }
    };
    let or_empty = |v: &str| -> String {
        if v.is_empty() {
            t(lang, "settings.value.empty").to_string()
        } else {
            v.to_string()
        }
    };
    let optional_reset_text = |v: &str, is_after: bool, def_val: &str| -> String {
        if !v.is_empty() {
            v.to_string()
        } else if is_after {
            t_fmt(lang, "settings.value.resetDefault", &[("value", def_val)])
        } else {
            t(lang, "settings.value.empty").to_string()
        }
    };

    let push_toggle = |items: &mut Vec<SettingsChangeItem>,
                       id: &str,
                       section: &'static str,
                       field: &'static str,
                       prev: bool,
                       curr: bool| {
        if prev != curr {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: bool_text(prev),
                after_text: bool_text(curr),
                note: None,
            });
        }
    };

    let push_select = |items: &mut Vec<SettingsChangeItem>,
                       id: &str,
                       section: &'static str,
                       field: &'static str,
                       prev: &str,
                       curr: &str,
                       fmt: &dyn Fn(&str) -> String| {
        if prev != curr {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: fmt(prev),
                after_text: fmt(curr),
                note: None,
            });
        }
    };

    let push_trimmed = |items: &mut Vec<SettingsChangeItem>,
                        id: &str,
                        section: &'static str,
                        field: &'static str,
                        prev: &str,
                        curr: &str,
                        fmt: &dyn Fn(&str, bool) -> String| {
        let p = prev.trim();
        let c = curr.trim();
        if p != c {
            items.push(SettingsChangeItem {
                id: id.to_string(),
                section_label: t(lang, section).to_string(),
                field_label: t(lang, field).to_string(),
                before_text: fmt(p, false),
                after_text: fmt(c, true),
                note: None,
            });
        }
    };

    // 1. 画質（quality.format）
    let saved_q = effective_quality_format(&saved.selected, &saved.custom_format);
    let curr_q = effective_quality_format(&current.selected, &current.custom_format);
    let empty_custom = current.selected == CUSTOM_QUALITY && curr_q.is_empty();
    if empty_custom || saved_q != curr_q {
        items.push(SettingsChangeItem {
            id: "quality.format".to_string(),
            section_label: t(lang, "settings.quality.title").to_string(),
            field_label: t(lang, "settings.quality.format.label").to_string(),
            before_text: quality_text(&saved.selected, &saved.custom_format, lang),
            after_text: quality_text(&current.selected, &current.custom_format, lang),
            note: empty_custom.then(|| t(lang, "settings.value.skippedNote").to_string()),
        });
    }

    // 2. ホイール割り当て（wheel.volume_delta）
    let saved_wd = saved.wheel_delta.trim();
    let curr_wd = current.wheel_delta.trim();
    if saved_wd != curr_wd {
        items.push(SettingsChangeItem {
            id: "wheel.volume_delta".to_string(),
            section_label: t(lang, "settings.wheel.title").to_string(),
            field_label: t(lang, "settings.wheel.volumeDelta").to_string(),
            before_text: or_empty(saved_wd),
            after_text: or_empty(curr_wd),
            note: curr_wd
                .is_empty()
                .then(|| t(lang, "settings.value.skippedNote").to_string()),
        });
    }

    // 3. 再生（player.*）
    push_trimmed(
        &mut items,
        "player.backend",
        "settings.player.title",
        "settings.player.backend",
        &saved.player_backend,
        &current.player_backend,
        &|v, _| {
            if v == "ytb-player" {
                t(lang, "settings.player.backend.ytbPlayer").to_string()
            } else {
                t(lang, "settings.player.backend.mpv").to_string()
            }
        },
    );
    push_trimmed(
        &mut items,
        "player.initial_speed",
        "settings.player.title",
        "settings.player.initialSpeed",
        &saved.initial_speed,
        &current.initial_speed,
        &|v, is_after| optional_reset_text(v, is_after, "1.0"),
    );
    push_trimmed(
        &mut items,
        "player.initial_volume",
        "settings.player.title",
        "settings.player.initialVolume",
        &saved.initial_volume,
        &current.initial_volume,
        &|v, is_after| optional_reset_text(v, is_after, "100"),
    );
    push_toggle(
        &mut items,
        "player.navigate_on_play",
        "settings.player.title",
        "settings.player.navigateOnPlay",
        saved.navigate_on_play,
        current.navigate_on_play,
    );

    // 4. PiP（pip.*）
    push_toggle(
        &mut items,
        "pip.default",
        "settings.pip.title",
        "settings.pip.default",
        saved.pip_default,
        current.pip_default,
    );
    push_toggle(
        &mut items,
        "pip.fit_aspect",
        "settings.pip.title",
        "settings.pip.fitAspect",
        saved.pip_fit_aspect,
        current.pip_fit_aspect,
    );
    push_trimmed(
        &mut items,
        "pip.geometry",
        "settings.pip.title",
        "settings.pip.geometry",
        &saved.pip_geometry,
        &current.pip_geometry,
        &|v, is_after| optional_reset_text(v, is_after, DEFAULT_PIP_GEOMETRY),
    );
    push_trimmed(
        &mut items,
        "pip.quality.format",
        "settings.pip.title",
        "settings.pip.quality",
        &saved.pip_quality,
        &current.pip_quality,
        &|v, _| or_empty(v),
    );

    // 5. 再生窓
    push_select(
        &mut items,
        "window.screen",
        "settings.window.title",
        "settings.window.screen",
        &saved.window_screen,
        &current.window_screen,
        &|v| format_screen_label(v, monitors, lang),
    );
    push_toggle(
        &mut items,
        "player.close_on_eof",
        "settings.window.title",
        "settings.window.closeOnEof",
        saved.close_on_eof,
        current.close_on_eof,
    );

    // 6. HDR・mpv 引数
    push_select(
        &mut items,
        "hdr.tone_mapping",
        "settings.hdr.title",
        "settings.hdr.toneMapping",
        &saved.tone_mapping,
        &current.tone_mapping,
        &|v| {
            if v == "auto" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                tone_mapping_to_mpv(v).to_string()
            }
        },
    );
    push_select(
        &mut items,
        "hdr.compute_peak",
        "settings.hdr.title",
        "settings.hdr.computePeak",
        &saved.compute_peak,
        &current.compute_peak,
        &|v| t(lang, compute_peak_label_key(v)).to_string(),
    );
    push_trimmed(
        &mut items,
        "mpv.extra_args",
        "settings.hdr.title",
        "settings.hdr.extraArgs",
        &saved.mpv_extra_args,
        &current.mpv_extra_args,
        &|v, _| or_empty(v),
    );
    push_trimmed(
        &mut items,
        "mpv.network_timeout_ms",
        "settings.hdr.title",
        "settings.hdr.networkTimeout",
        &saved.mpv_network_timeout,
        &current.mpv_network_timeout,
        &|v, is_after| optional_reset_text(v, is_after, "30000"),
    );
    push_select(
        &mut items,
        "mpv.hwdec",
        "settings.hdr.title",
        "settings.hdr.hwdec",
        &saved.mpv_hwdec,
        &current.mpv_hwdec,
        &|v| v.to_string(),
    );
    push_select(
        &mut items,
        "mpv.demuxer_max_bytes",
        "settings.hdr.title",
        "settings.hdr.demuxerMaxBytes",
        &saved.mpv_demuxer_max_bytes,
        &current.mpv_demuxer_max_bytes,
        &|v| {
            if v == "mpv" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                v.to_string()
            }
        },
    );
    push_select(
        &mut items,
        "mpv.demuxer_max_back_bytes",
        "settings.hdr.title",
        "settings.hdr.demuxerMaxBackBytes",
        &saved.mpv_demuxer_max_back_bytes,
        &current.mpv_demuxer_max_back_bytes,
        &|v| {
            if v == "mpv" {
                t(lang, "settings.hdr.auto").to_string()
            } else {
                v.to_string()
            }
        },
    );

    // 7. SponsorBlock
    push_toggle(
        &mut items,
        "sponsor.show_segments",
        "settings.sponsor.title",
        "settings.sponsor.showSegments",
        saved.sponsor_show_segments,
        current.sponsor_show_segments,
    );
    for &cat in SPONSOR_CATEGORIES {
        let prev = saved
            .sponsor_actions
            .get(cat)
            .map(String::as_str)
            .unwrap_or("off");
        let curr = current
            .sponsor_actions
            .get(cat)
            .map(String::as_str)
            .unwrap_or("off");
        if prev != curr {
            items.push(SettingsChangeItem {
                id: format!("sponsor.categories:{cat}"),
                section_label: t(lang, "settings.sponsor.title").to_string(),
                field_label: t(lang, sponsor_category_label_key(cat)).to_string(),
                before_text: t(lang, sponsor_action_label_key(prev)).to_string(),
                after_text: t(lang, sponsor_action_label_key(curr)).to_string(),
                note: None,
            });
        }
    }

    // 8. フィード
    push_toggle(
        &mut items,
        "feed.show_shorts",
        "settings.feed.title",
        "settings.feed.showShorts",
        saved.feed_show_shorts,
        current.feed_show_shorts,
    );
    push_toggle(
        &mut items,
        "feed.notify_new",
        "settings.feed.title",
        "settings.feed.notifyNew",
        saved.feed_notify_new,
        current.feed_notify_new,
    );
    push_toggle(
        &mut items,
        "feed.auto_read_played",
        "settings.feed.title",
        "settings.feed.autoReadPlayed",
        saved.feed_auto_read_played,
        current.feed_auto_read_played,
    );
    let saved_days = saved.feed_auto_read_days.trim();
    let curr_days = current.feed_auto_read_days.trim();
    if saved_days != curr_days {
        items.push(SettingsChangeItem {
            id: "feed.auto_read_days".to_string(),
            section_label: t(lang, "settings.feed.title").to_string(),
            field_label: t(lang, "settings.feed.autoReadDays").to_string(),
            before_text: or_empty(saved_days),
            after_text: if curr_days.is_empty() {
                t(lang, "settings.value.resetZero").to_string()
            } else {
                curr_days.to_string()
            },
            note: None,
        });
    }

    // 9. ライブ待機
    push_select(
        &mut items,
        "live_wait.action",
        "settings.livewait.title",
        "settings.livewait.action",
        &saved.live_wait_action,
        &current.live_wait_action,
        &|v| t(lang, live_wait_action_label_key(v)).to_string(),
    );

    // 10. ショートカット
    push_toggle(
        &mut items,
        "ui.shortcuts",
        "settings.shortcuts.title",
        "settings.shortcuts.enabled",
        saved.shortcuts_on,
        current.shortcuts_on,
    );

    // 11. チャットポップアップ
    push_toggle(
        &mut items,
        "chat.popup_show_author",
        "settings.chatpopup.title",
        "settings.chatpopup.showAuthor",
        saved.chat_show_author,
        current.chat_show_author,
    );
    push_trimmed(
        &mut items,
        "chat.popup_font_size",
        "settings.chatpopup.title",
        "settings.chatpopup.fontSize",
        &saved.chat_font_size,
        &current.chat_font_size,
        &|v, is_after| optional_reset_text(v, is_after, "14"),
    );
    push_trimmed(
        &mut items,
        "chat.popup_opacity",
        "settings.chatpopup.title",
        "settings.chatpopup.opacity",
        &saved.chat_opacity,
        &current.chat_opacity,
        &|v, is_after| optional_reset_text(v, is_after, "1.0"),
    );
    push_toggle(
        &mut items,
        "chat.popup_close_on_end",
        "settings.chatpopup.title",
        "settings.chatpopup.closeOnEnd",
        saved.chat_close_on_end,
        current.chat_close_on_end,
    );

    // 12. 表示
    push_select(
        &mut items,
        "ui.theme",
        "settings.ui.title",
        "settings.ui.theme",
        &saved.ui_theme,
        &current.ui_theme,
        &|v| t(lang, theme_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.density",
        "settings.ui.title",
        "settings.ui.density",
        &saved.ui_density,
        &current.ui_density,
        &|v| t(lang, density_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.font_family",
        "settings.ui.title",
        "settings.ui.fontFamily",
        &saved.ui_font_family,
        &current.ui_font_family,
        &|v| t(lang, font_family_label_key(v)).to_string(),
    );
    push_select(
        &mut items,
        "ui.language",
        "settings.ui.title",
        "settings.ui.language",
        &saved.ui_language,
        &current.ui_language,
        &|v| t(lang, language_label_key(v)).to_string(),
    );
    push_toggle(
        &mut items,
        "ui.confirm_unsaved",
        "settings.ui.title",
        "settings.ui.confirmUnsaved",
        saved.confirm_unsaved,
        current.confirm_unsaved,
    );

    // 13. 依存コマンド
    push_trimmed(
        &mut items,
        "ytdlp.path",
        "settings.deps.title",
        "settings.deps.ytdlpPath",
        &saved.ytdlp_path,
        &current.ytdlp_path,
        &|v, _| or_empty(v),
    );
    // 秘匿設定は平文を出さずマスク表示する
    push_masked_secret(
        &mut items,
        "ytdlp.po_token",
        "settings.deps.poToken",
        &saved.po_token,
        &current.po_token,
        lang,
    );
    push_masked_secret(
        &mut items,
        "youtube.api_key",
        "settings.deps.youtubeApiKey",
        &saved.youtube_api_key,
        &current.youtube_api_key,
        lang,
    );

    items
}

fn push_masked_secret(
    items: &mut Vec<SettingsChangeItem>,
    id: &str,
    field: &'static str,
    saved: &str,
    current: &str,
    lang: Language,
) {
    let s = saved.trim();
    let c = current.trim();
    if s == c {
        return;
    }
    let before_text = if s.is_empty() {
        t(lang, "settings.value.empty").to_string()
    } else {
        t(lang, "settings.value.masked").to_string()
    };
    let after_text = if c.is_empty() {
        t(lang, "settings.value.empty").to_string()
    } else if !s.is_empty() {
        t(lang, "settings.value.maskedChanged").to_string()
    } else {
        t(lang, "settings.value.masked").to_string()
    };
    items.push(SettingsChangeItem {
        id: id.to_string(),
        section_label: t(lang, "settings.deps.title").to_string(),
        field_label: t(lang, field).to_string(),
        before_text,
        after_text,
        note: None,
    });
}

// =============================================================================
// 入力バリデーション
// =============================================================================

/// 任意数値・整数範囲検証の結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeResult {
    Ok(String),
    Invalid(String),
}

/// `wheel.volume_delta` の検証結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WheelDeltaResult {
    Skip,
    Ok(String),
    Invalid(String),
}

/// 前後の空白を除去した比較・検証用文字列を返す。
pub fn normalize_optional_raw(raw: &str) -> String {
    raw.trim().to_string()
}

/// 空欄は既定値リセット（`""`）として受理し、非空は有限数値 `[min, max]` を検証する。
pub fn validate_optional_range(raw: &str, min: f64, max: f64) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok(String::new());
    }
    match trimmed.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= min && n <= max => RangeResult::Ok(trimmed.to_string()),
        _ => RangeResult::Invalid(trimmed.to_string()),
    }
}

/// `feed.auto_read_days` の検証（空欄は `"0"`、非空は 0 以上の整数文字列のみ受理）。
pub fn validate_auto_read_days(raw: &str) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok("0".to_string());
    }
    match trimmed.parse::<u64>() {
        Ok(n) => RangeResult::Ok(n.to_string()),
        Err(_) => RangeResult::Invalid(trimmed.to_string()),
    }
}

/// `wheel.volume_delta` の検証（空欄はスキップ、有限数値かつ `|delta| <= 100` を受理）。
pub fn validate_wheel_delta(raw: &str) -> WheelDeltaResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return WheelDeltaResult::Skip;
    }
    match trimmed.parse::<f64>() {
        Ok(n) if n.is_finite() && n.abs() <= 100.0 => WheelDeltaResult::Ok(trimmed.to_string()),
        _ => WheelDeltaResult::Invalid(trimmed.to_string()),
    }
}

/// `mpv.network_timeout_ms` の検証（空欄は `""`、非空は 0 以上の整数のみ受理）。
pub fn validate_non_negative_int_optional(raw: &str) -> RangeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeResult::Ok(String::new());
    }
    match trimmed.parse::<u64>() {
        Ok(n) => RangeResult::Ok(n.to_string()),
        Err(_) => RangeResult::Invalid(trimmed.to_string()),
    }
}

// =============================================================================
// 保存計画・`savedSnapshot` / `onCommitted` 不変条件
// =============================================================================

/// 1 件の DB 書込操作とコミット後のスナップショット反映内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommittedField {
    Quality {
        selected: String,
        custom_format: String,
    },
    SponsorActions(BTreeMap<String, String>),
    SponsorShowSegments(bool),
    WheelDelta(String),
    PipDefault(bool),
    PipFitAspect(bool),
    PipGeometry(String),
    PipQuality(String),
    FeedShowShorts(bool),
    FeedNotifyNew(bool),
    FeedAutoReadPlayed(bool),
    FeedAutoReadDays(String),
    LiveWaitAction(String),
    ShortcutsOn(bool),
    ChatShowAuthor(bool),
    ChatFontSize(String),
    ChatOpacity(String),
    ChatCloseOnEnd(bool),
    PlayerBackend(String),
    InitialSpeed(String),
    InitialVolume(String),
    NavigateOnPlay(bool),
    WindowScreen(String),
    CloseOnEof(bool),
    UiTheme(String),
    UiDensity(String),
    UiFontFamily(String),
    UiLanguage(String),
    ConfirmUnsaved(bool),
    ToneMapping(String),
    ComputePeak(String),
    MpvExtraArgs(String),
    MpvNetworkTimeout(String),
    MpvHwdec(String),
    MpvDemuxerMaxBytes(String),
    MpvDemuxerMaxBackBytes(String),
    YtdlpPath(String),
    PoToken(String),
    YoutubeApiKey(String),
}

/// DB へ書き込む 1 エントリ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsWriteOp {
    pub db_key: &'static str,
    pub write_value: String,
    pub committed: CommittedField,
}

/// 保存事前計画（検証済み書込列・入力エラー一覧・スキップ正規化指示）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsSavePlan {
    pub ops: Vec<SettingsWriteOp>,
    pub validation_errors: Vec<String>,
    pub quality_skipped: bool,
    pub wheel_skipped: bool,
    pub quality_to_apply: Option<String>,
    pub ytapi_key_changed: bool,
}

/// 変更がある設定項目を検証し、DB 書込計画を構築する。
pub fn build_save_plan(saved: &SettingsFormState, form: &SettingsFormState) -> SettingsSavePlan {
    let mut plan = SettingsSavePlan::default();

    // 1. quality.format
    let saved_q = effective_quality_format(&saved.selected, &saved.custom_format);
    let curr_q = effective_quality_format(&form.selected, &form.custom_format);
    if form.selected == CUSTOM_QUALITY && curr_q.is_empty() {
        plan.quality_skipped = true;
    } else if !curr_q.is_empty() && curr_q != saved_q {
        plan.quality_to_apply = Some(curr_q.clone());
        plan.ops.push(SettingsWriteOp {
            db_key: "quality.format",
            write_value: curr_q,
            committed: CommittedField::Quality {
                selected: form.selected.clone(),
                custom_format: form.custom_format.trim().to_string(),
            },
        });
    }

    // 2. sponsor.categories / sponsor.show_segments
    if form.sponsor_actions != saved.sponsor_actions {
        if let Ok(json) = serde_json::to_string(&form.sponsor_actions) {
            plan.ops.push(SettingsWriteOp {
                db_key: "sponsor.categories",
                write_value: json,
                committed: CommittedField::SponsorActions(form.sponsor_actions.clone()),
            });
        }
    }
    if form.sponsor_show_segments != saved.sponsor_show_segments {
        plan.ops.push(SettingsWriteOp {
            db_key: "sponsor.show_segments",
            write_value: bool_to_on_off(form.sponsor_show_segments),
            committed: CommittedField::SponsorShowSegments(form.sponsor_show_segments),
        });
    }

    // 3. wheel.volume_delta
    if form.wheel_delta.trim() != saved.wheel_delta.trim() {
        match validate_wheel_delta(&form.wheel_delta) {
            WheelDeltaResult::Skip => {
                plan.wheel_skipped = true;
            }
            WheelDeltaResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "wheel.volume_delta",
                    write_value: v.clone(),
                    committed: CommittedField::WheelDelta(v),
                });
            }
            WheelDeltaResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("wheel.volume_delta: {raw}"));
            }
        }
    }

    // 4. pip.*
    if form.pip_default != saved.pip_default {
        plan.ops.push(SettingsWriteOp {
            db_key: "pip.default",
            write_value: bool_to_on_off(form.pip_default),
            committed: CommittedField::PipDefault(form.pip_default),
        });
    }
    if form.pip_fit_aspect != saved.pip_fit_aspect {
        plan.ops.push(SettingsWriteOp {
            db_key: "pip.fit_aspect",
            write_value: bool_to_on_off(form.pip_fit_aspect),
            committed: CommittedField::PipFitAspect(form.pip_fit_aspect),
        });
    }
    if form.pip_geometry.trim() != saved.pip_geometry.trim() {
        let geo = form.pip_geometry.trim();
        if geo.is_empty() {
            plan.ops.push(SettingsWriteOp {
                db_key: "pip.geometry",
                write_value: DEFAULT_PIP_GEOMETRY.to_string(),
                committed: CommittedField::PipGeometry(DEFAULT_PIP_GEOMETRY.to_string()),
            });
        } else if is_valid_pip_geometry(geo) {
            plan.ops.push(SettingsWriteOp {
                db_key: "pip.geometry",
                write_value: geo.to_string(),
                committed: CommittedField::PipGeometry(geo.to_string()),
            });
        } else {
            plan.validation_errors.push(format!("pip.geometry: {geo}"));
        }
    }
    if form.pip_quality.trim() != saved.pip_quality.trim() {
        let pq = form.pip_quality.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "pip.quality.format",
            write_value: pq.clone(),
            committed: CommittedField::PipQuality(pq),
        });
    }

    // 5. feed.*
    if form.feed_show_shorts != saved.feed_show_shorts {
        plan.ops.push(SettingsWriteOp {
            db_key: "feed.show_shorts",
            write_value: bool_to_on_off(form.feed_show_shorts),
            committed: CommittedField::FeedShowShorts(form.feed_show_shorts),
        });
    }
    if form.feed_notify_new != saved.feed_notify_new {
        plan.ops.push(SettingsWriteOp {
            db_key: "feed.notify_new",
            write_value: bool_to_on_off(form.feed_notify_new),
            committed: CommittedField::FeedNotifyNew(form.feed_notify_new),
        });
    }
    if form.feed_auto_read_played != saved.feed_auto_read_played {
        plan.ops.push(SettingsWriteOp {
            db_key: "feed.auto_read_played",
            write_value: bool_to_on_off(form.feed_auto_read_played),
            committed: CommittedField::FeedAutoReadPlayed(form.feed_auto_read_played),
        });
    }
    if form.feed_auto_read_days.trim() != saved.feed_auto_read_days.trim() {
        match validate_auto_read_days(&form.feed_auto_read_days) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "feed.auto_read_days",
                    write_value: v.clone(),
                    committed: CommittedField::FeedAutoReadDays(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("feed.auto_read_days: {raw}"));
            }
        }
    }

    // 6. live_wait.action / ui.shortcuts
    if form.live_wait_action != saved.live_wait_action {
        plan.ops.push(SettingsWriteOp {
            db_key: "live_wait.action",
            write_value: form.live_wait_action.clone(),
            committed: CommittedField::LiveWaitAction(form.live_wait_action.clone()),
        });
    }
    if form.shortcuts_on != saved.shortcuts_on {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.shortcuts",
            write_value: bool_to_on_off(form.shortcuts_on),
            committed: CommittedField::ShortcutsOn(form.shortcuts_on),
        });
    }

    // 7. chat.popup_*
    if form.chat_show_author != saved.chat_show_author {
        plan.ops.push(SettingsWriteOp {
            db_key: "chat.popup_show_author",
            write_value: bool_to_on_off(form.chat_show_author),
            committed: CommittedField::ChatShowAuthor(form.chat_show_author),
        });
    }
    if normalize_optional_raw(&form.chat_font_size) != normalize_optional_raw(&saved.chat_font_size)
    {
        match validate_optional_range(&form.chat_font_size, 10.0, 32.0) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "chat.popup_font_size",
                    write_value: v.clone(),
                    committed: CommittedField::ChatFontSize(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("chat.popup_font_size: {raw}"));
            }
        }
    }
    if normalize_optional_raw(&form.chat_opacity) != normalize_optional_raw(&saved.chat_opacity) {
        match validate_optional_range(&form.chat_opacity, 0.2, 1.0) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "chat.popup_opacity",
                    write_value: v.clone(),
                    committed: CommittedField::ChatOpacity(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("chat.popup_opacity: {raw}"));
            }
        }
    }
    if form.chat_close_on_end != saved.chat_close_on_end {
        plan.ops.push(SettingsWriteOp {
            db_key: "chat.popup_close_on_end",
            write_value: bool_to_on_off(form.chat_close_on_end),
            committed: CommittedField::ChatCloseOnEnd(form.chat_close_on_end),
        });
    }

    // 8. player.*
    if form.player_backend != saved.player_backend {
        let normalized = ytb_core::mpv::player_backend(Some(form.player_backend.clone()))
            .as_str()
            .to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "player.backend",
            write_value: normalized.clone(),
            committed: CommittedField::PlayerBackend(normalized),
        });
    }
    if normalize_optional_raw(&form.initial_speed) != normalize_optional_raw(&saved.initial_speed) {
        match validate_optional_range(&form.initial_speed, 0.25, 4.0) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "player.initial_speed",
                    write_value: v.clone(),
                    committed: CommittedField::InitialSpeed(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("player.initial_speed: {raw}"));
            }
        }
    }
    if normalize_optional_raw(&form.initial_volume) != normalize_optional_raw(&saved.initial_volume)
    {
        match validate_optional_range(&form.initial_volume, 0.0, 130.0) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "player.initial_volume",
                    write_value: v.clone(),
                    committed: CommittedField::InitialVolume(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("player.initial_volume: {raw}"));
            }
        }
    }
    if form.navigate_on_play != saved.navigate_on_play {
        plan.ops.push(SettingsWriteOp {
            db_key: "player.navigate_on_play",
            write_value: bool_to_on_off(form.navigate_on_play),
            committed: CommittedField::NavigateOnPlay(form.navigate_on_play),
        });
    }

    // 9. window.screen / player.close_on_eof
    if form.window_screen != saved.window_screen {
        plan.ops.push(SettingsWriteOp {
            db_key: "window.screen",
            write_value: form.window_screen.clone(),
            committed: CommittedField::WindowScreen(form.window_screen.clone()),
        });
    }
    if form.close_on_eof != saved.close_on_eof {
        plan.ops.push(SettingsWriteOp {
            db_key: "player.close_on_eof",
            write_value: bool_to_on_off(form.close_on_eof),
            committed: CommittedField::CloseOnEof(form.close_on_eof),
        });
    }

    // 10. ui.*
    if form.ui_theme != saved.ui_theme {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.theme",
            write_value: form.ui_theme.clone(),
            committed: CommittedField::UiTheme(form.ui_theme.clone()),
        });
    }
    if form.ui_density != saved.ui_density {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.density",
            write_value: form.ui_density.clone(),
            committed: CommittedField::UiDensity(form.ui_density.clone()),
        });
    }
    if form.ui_font_family != saved.ui_font_family {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.font_family",
            write_value: form.ui_font_family.clone(),
            committed: CommittedField::UiFontFamily(form.ui_font_family.clone()),
        });
    }
    if form.ui_language != saved.ui_language {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.language",
            write_value: form.ui_language.clone(),
            committed: CommittedField::UiLanguage(form.ui_language.clone()),
        });
    }
    if form.confirm_unsaved != saved.confirm_unsaved {
        plan.ops.push(SettingsWriteOp {
            db_key: "ui.confirm_unsaved",
            write_value: bool_to_on_off(form.confirm_unsaved),
            committed: CommittedField::ConfirmUnsaved(form.confirm_unsaved),
        });
    }

    // 11. hdr.* / mpv.*
    if form.tone_mapping != saved.tone_mapping {
        plan.ops.push(SettingsWriteOp {
            db_key: "hdr.tone_mapping",
            write_value: tone_mapping_to_mpv(&form.tone_mapping).to_string(),
            committed: CommittedField::ToneMapping(form.tone_mapping.clone()),
        });
    }
    if form.compute_peak != saved.compute_peak {
        plan.ops.push(SettingsWriteOp {
            db_key: "hdr.compute_peak",
            write_value: form.compute_peak.clone(),
            committed: CommittedField::ComputePeak(form.compute_peak.clone()),
        });
    }
    if form.mpv_extra_args.trim() != saved.mpv_extra_args.trim() {
        let v = form.mpv_extra_args.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "mpv.extra_args",
            write_value: v.clone(),
            committed: CommittedField::MpvExtraArgs(v),
        });
    }
    if normalize_optional_raw(&form.mpv_network_timeout)
        != normalize_optional_raw(&saved.mpv_network_timeout)
    {
        match validate_non_negative_int_optional(&form.mpv_network_timeout) {
            RangeResult::Ok(v) => {
                plan.ops.push(SettingsWriteOp {
                    db_key: "mpv.network_timeout_ms",
                    write_value: v.clone(),
                    committed: CommittedField::MpvNetworkTimeout(v),
                });
            }
            RangeResult::Invalid(raw) => {
                plan.validation_errors
                    .push(format!("mpv.network_timeout_ms: {raw}"));
            }
        }
    }
    if form.mpv_hwdec != saved.mpv_hwdec {
        plan.ops.push(SettingsWriteOp {
            db_key: "mpv.hwdec",
            write_value: form.mpv_hwdec.clone(),
            committed: CommittedField::MpvHwdec(form.mpv_hwdec.clone()),
        });
    }
    if form.mpv_demuxer_max_bytes != saved.mpv_demuxer_max_bytes {
        plan.ops.push(SettingsWriteOp {
            db_key: "mpv.demuxer_max_bytes",
            write_value: form.mpv_demuxer_max_bytes.clone(),
            committed: CommittedField::MpvDemuxerMaxBytes(form.mpv_demuxer_max_bytes.clone()),
        });
    }
    if form.mpv_demuxer_max_back_bytes != saved.mpv_demuxer_max_back_bytes {
        plan.ops.push(SettingsWriteOp {
            db_key: "mpv.demuxer_max_back_bytes",
            write_value: form.mpv_demuxer_max_back_bytes.clone(),
            committed: CommittedField::MpvDemuxerMaxBackBytes(
                form.mpv_demuxer_max_back_bytes.clone(),
            ),
        });
    }

    // 12. deps（ytdlp.path / ytdlp.po_token / youtube.api_key）
    if form.ytdlp_path.trim() != saved.ytdlp_path.trim() {
        let v = form.ytdlp_path.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "ytdlp.path",
            write_value: v.clone(),
            committed: CommittedField::YtdlpPath(v),
        });
    }
    if form.po_token.trim() != saved.po_token.trim() {
        let v = form.po_token.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "ytdlp.po_token",
            write_value: v.clone(),
            committed: CommittedField::PoToken(v),
        });
    }
    if form.youtube_api_key.trim() != saved.youtube_api_key.trim() {
        let v = form.youtube_api_key.trim().to_string();
        plan.ytapi_key_changed = true;
        plan.ops.push(SettingsWriteOp {
            db_key: "youtube.api_key",
            write_value: v.clone(),
            committed: CommittedField::YoutubeApiKey(v),
        });
    }

    plan
}

fn bool_to_on_off(v: bool) -> String {
    if v {
        "on".to_string()
    } else {
        "off".to_string()
    }
}

/// DB 書込成功直後にのみ呼び、`saved_snapshot` の該当項目を 1 件ずつ確定させる（`onCommitted` 不変条件）。
pub fn apply_committed_field(saved: &mut SettingsFormState, field: &CommittedField) {
    match field {
        CommittedField::Quality {
            selected,
            custom_format,
        } => {
            saved.selected = selected.clone();
            saved.custom_format = custom_format.clone();
        }
        CommittedField::SponsorActions(actions) => {
            saved.sponsor_actions = actions.clone();
        }
        CommittedField::SponsorShowSegments(v) => saved.sponsor_show_segments = *v,
        CommittedField::WheelDelta(v) => saved.wheel_delta = v.clone(),
        CommittedField::PipDefault(v) => saved.pip_default = *v,
        CommittedField::PipFitAspect(v) => saved.pip_fit_aspect = *v,
        CommittedField::PipGeometry(v) => saved.pip_geometry = v.clone(),
        CommittedField::PipQuality(v) => saved.pip_quality = v.clone(),
        CommittedField::FeedShowShorts(v) => saved.feed_show_shorts = *v,
        CommittedField::FeedNotifyNew(v) => saved.feed_notify_new = *v,
        CommittedField::FeedAutoReadPlayed(v) => saved.feed_auto_read_played = *v,
        CommittedField::FeedAutoReadDays(v) => saved.feed_auto_read_days = v.clone(),
        CommittedField::LiveWaitAction(v) => saved.live_wait_action = v.clone(),
        CommittedField::ShortcutsOn(v) => saved.shortcuts_on = *v,
        CommittedField::ChatShowAuthor(v) => saved.chat_show_author = *v,
        CommittedField::ChatFontSize(v) => saved.chat_font_size = v.clone(),
        CommittedField::ChatOpacity(v) => saved.chat_opacity = v.clone(),
        CommittedField::ChatCloseOnEnd(v) => saved.chat_close_on_end = *v,
        CommittedField::PlayerBackend(v) => saved.player_backend = v.clone(),
        CommittedField::InitialSpeed(v) => saved.initial_speed = v.clone(),
        CommittedField::InitialVolume(v) => saved.initial_volume = v.clone(),
        CommittedField::NavigateOnPlay(v) => saved.navigate_on_play = *v,
        CommittedField::WindowScreen(v) => saved.window_screen = v.clone(),
        CommittedField::CloseOnEof(v) => saved.close_on_eof = *v,
        CommittedField::UiTheme(v) => saved.ui_theme = v.clone(),
        CommittedField::UiDensity(v) => saved.ui_density = v.clone(),
        CommittedField::UiFontFamily(v) => saved.ui_font_family = v.clone(),
        CommittedField::UiLanguage(v) => saved.ui_language = v.clone(),
        CommittedField::ConfirmUnsaved(v) => saved.confirm_unsaved = *v,
        CommittedField::ToneMapping(v) => saved.tone_mapping = v.clone(),
        CommittedField::ComputePeak(v) => saved.compute_peak = v.clone(),
        CommittedField::MpvExtraArgs(v) => saved.mpv_extra_args = v.clone(),
        CommittedField::MpvNetworkTimeout(v) => saved.mpv_network_timeout = v.clone(),
        CommittedField::MpvHwdec(v) => saved.mpv_hwdec = v.clone(),
        CommittedField::MpvDemuxerMaxBytes(v) => saved.mpv_demuxer_max_bytes = v.clone(),
        CommittedField::MpvDemuxerMaxBackBytes(v) => saved.mpv_demuxer_max_back_bytes = v.clone(),
        CommittedField::YtdlpPath(v) => saved.ytdlp_path = v.clone(),
        CommittedField::PoToken(v) => saved.po_token = v.clone(),
        CommittedField::YoutubeApiKey(v) => saved.youtube_api_key = v.clone(),
    }
}

/// 同期書込コールバックに対する `onCommitted` 逐次保存実行結果（単体テスト・逐次コミット検証用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsSaveExecution {
    pub committed_keys: Vec<&'static str>,
    pub failed_writes: Vec<(&'static str, String)>,
    pub validation_errors: Vec<String>,
    pub quality_skipped: bool,
    pub wheel_skipped: bool,
}

/// 保存計画を 1 件ずつ実行し、書込成功直後にのみ `saved` を更新する。
/// 途中で書込失敗した場合、失敗項目は `saved` へ反映せず未保存のまま残す。
pub fn execute_settings_save<F>(
    saved: &mut SettingsFormState,
    form: &SettingsFormState,
    mut write_fn: F,
) -> SettingsSaveExecution
where
    F: FnMut(&'static str, &str) -> Result<(), String>,
{
    let plan = build_save_plan(saved, form);
    let mut exec = SettingsSaveExecution {
        validation_errors: plan.validation_errors,
        quality_skipped: plan.quality_skipped,
        wheel_skipped: plan.wheel_skipped,
        ..Default::default()
    };
    for op in &plan.ops {
        match write_fn(op.db_key, &op.write_value) {
            Ok(()) => {
                // DB 書込成功直後にのみスナップショットを更新する（onCommitted 不変条件）
                apply_committed_field(saved, &op.committed);
                exec.committed_keys.push(op.db_key);
            }
            Err(err) => {
                exec.failed_writes.push((op.db_key, err));
                break;
            }
        }
    }
    exec
}

// =============================================================================
// 離脱確認・TextInput 可視条件ヘルパ
// =============================================================================

/// `/settings` のフォームが編集・保存・接続テストを実行可能な状態か判定する。
pub fn can_edit_or_save_settings(initialized: bool, loading: bool, saving: bool) -> bool {
    initialized && !loading && !saving
}

/// 全体画質（`quality.format`）保存時の即時適用対象インスタンス ID を抽出する。
/// セッション内で個別画質指定（`format_overrides`）済みのインスタンスは除外する（仕様決定 X）。
pub fn select_quality_apply_targets(live_ids: &[u32], format_overrides: &HashSet<u32>) -> Vec<u32> {
    live_ids
        .iter()
        .copied()
        .filter(|id| !format_overrides.contains(id))
        .collect()
}

/// 全体画質の即時適用対象式を解決する（今回新規保存した式、または前回部分失敗して
/// `pending_quality_apply` に残存し現在実効式と一致する式）。
pub fn resolve_quality_to_apply(
    committed_quality: Option<&str>,
    pending_quality_apply: Option<&str>,
    current_effective_format: &str,
) -> Option<String> {
    if let Some(fmt) = committed_quality.filter(|s| !s.is_empty()) {
        return Some(fmt.to_string());
    }
    if current_effective_format.is_empty() {
        return None;
    }
    pending_quality_apply
        .filter(|&p| p == current_effective_format)
        .map(str::to_string)
}

/// YouTube Data API 接続テスト結果を表示してよいか判定する（テスト実行時のキーと現在入力が一致かつ非空）。
pub fn should_show_ytapi_test_result(tested_key: &str, current_key: &str) -> bool {
    let t = tested_key.trim();
    !t.is_empty() && t == current_key.trim()
}

/// 未保存離脱確認モーダルが現在アクティブ（描画・ショートカット抑止対象）か判定する。
/// `/settings` 以外のタブへ遷移した後に孤立残留しないよう `on_settings_tab` を必須条件とする。
pub fn is_unsaved_leave_modal_active(on_settings_tab: bool, has_pending_leave: bool) -> bool {
    on_settings_tab && has_pending_leave
}

/// 非 `Window` 経路からの未保存離脱確認モーダル起動に伴う遅延フォーカス遷移要求の状態。
///
/// `switch_tab_respecting_unsaved` 等は `&mut Window` を持たないため、起動時に
/// `request_deferred_focus` を立て、`ShellView::render(&mut Window)` で `take_deferred_focus`
/// を 1 回消費して背面 `TextInput` の `blur` とモーダルへの `focus` を実行する。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnsavedLeaveModalFocusState {
    pub needs_focus: bool,
}

impl UnsavedLeaveModalFocusState {
    /// 非 `Window` 経路からモーダルを開いたときに遅延フォーカス移動を要求する。
    pub fn request_deferred_focus(&mut self) {
        self.needs_focus = true;
    }

    /// 描画時にフォーカス移動要求を 1 回消費する。モーダルが非アクティブなら要求を破棄して `false` を返す。
    pub fn take_deferred_focus(&mut self, modal_active: bool) -> bool {
        if !modal_active {
            self.needs_focus = false;
            return false;
        }
        std::mem::take(&mut self.needs_focus)
    }

    /// モーダル閉鎖・キャンセル・タブ遷移時に未消費のフォーカス移動要求を解除する。
    pub fn clear(&mut self) {
        self.needs_focus = false;
    }
}

/// `/settings` から別タブへ切り替える際に未保存離脱確認モーダルを表示すべきか判定する。
pub fn should_confirm_unsaved_leave(
    loading_or_uninitialized: bool,
    confirm_unsaved: bool,
    has_changes: bool,
    from_settings: bool,
    to_settings: bool,
) -> bool {
    from_settings && !to_settings && !loading_or_uninitialized && confirm_unsaved && has_changes
}

/// `/settings` の節内 `TextInput` が現在画面へマウントされているか判定する。
pub fn is_settings_section_input_visible(on_settings_tab: bool, section_visible: bool) -> bool {
    on_settings_tab && section_visible
}

/// `/settings` のカスタム画質 `TextInput` が現在画面へマウントされているか判定する。
pub fn is_settings_custom_quality_input_visible(
    on_settings_tab: bool,
    quality_section_visible: bool,
    is_custom: bool,
) -> bool {
    on_settings_tab && quality_section_visible && is_custom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitors() -> Vec<MonitorInfo> {
        vec![
            MonitorInfo {
                name: Some("DISPLAY1".to_string()),
                index: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            },
            MonitorInfo {
                name: Some("DISPLAY2".to_string()),
                index: 1,
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                primary: false,
            },
        ]
    }

    /// ST-01: 既定フォーム状態と定数群の件数・初期値を検証する。
    #[test]
    fn st_01_default_form_state_and_constants() {
        assert_eq!(SPONSOR_CATEGORIES.len(), 9);
        assert_eq!(TONE_MAPPINGS.len(), 10);
        assert_eq!(HWDEC_MODES.len(), 11);
        assert_eq!(DEMUXER_MAX_BYTES_OPTIONS.len(), 7);
        assert_eq!(DEMUXER_MAX_BACK_BYTES_OPTIONS.len(), 6);
        assert_eq!(SETTING_KEYS.len(), 39);

        let def = default_settings_form_state();
        assert_eq!(def.selected, QUALITY_PRESETS[0].format);
        assert_eq!(def.sponsor_actions.len(), 9);
        assert_eq!(
            def.sponsor_actions.get("sponsor").map(String::as_str),
            Some("skip")
        );
        for &cat in &SPONSOR_CATEGORIES[1..] {
            assert_eq!(
                def.sponsor_actions.get(cat).map(String::as_str),
                Some("off")
            );
        }
        assert!(def.sponsor_show_segments);
        assert_eq!(def.wheel_delta, "2");
        assert!(def.pip_default);
        assert!(def.pip_fit_aspect);
        assert_eq!(def.pip_geometry, DEFAULT_PIP_GEOMETRY);
        assert_eq!(def.feed_auto_read_days, "0");
        assert_eq!(def.live_wait_action, "play");
        assert!(!def.shortcuts_on);
        assert!(def.chat_close_on_end);
        assert!(def.confirm_unsaved);
        assert!(def.navigate_on_play);
        assert_eq!(def.ui_theme, "dark");
        assert_eq!(def.ui_density, "comfortable");
        assert_eq!(def.ui_font_family, "meiryo_ui");
        assert_eq!(def.ui_language, "ja");
        assert_eq!(def.mpv_hwdec, "auto-safe");
        assert_eq!(def.mpv_demuxer_max_bytes, "48MiB");
        assert_eq!(def.mpv_demuxer_max_back_bytes, "16MiB");
    }

    /// ST-02: DB 生文字列群のパース（カスタム画質・bt.2390 逆引き・不正値フォールバック）を検証する。
    #[test]
    fn st_02_parse_settings_form_state() {
        let mut vals = HashMap::new();
        vals.insert(
            "quality.format".to_string(),
            Some("bestvideo+bestaudio".to_string()),
        );
        vals.insert("hdr.tone_mapping".to_string(), Some("bt.2390".to_string()));
        vals.insert("hdr.compute_peak".to_string(), Some("yes".to_string()));
        vals.insert("pip.default".to_string(), Some("off".to_string()));
        vals.insert("pip.geometry".to_string(), Some("invalid-geo".to_string()));
        vals.insert("mpv.hwdec".to_string(), Some("unknown-mode".to_string()));
        vals.insert("ui.theme".to_string(), Some("LIGHT".to_string()));
        vals.insert("ui.density".to_string(), Some("compact".to_string()));
        vals.insert(
            "ui.font_family".to_string(),
            Some(" BIZ_UDP_GOTHIC ".to_string()),
        );
        vals.insert("ui.language".to_string(), Some("EN".to_string()));
        vals.insert("ui.confirm_unsaved".to_string(), Some("false".to_string()));
        vals.insert(
            "sponsor.categories".to_string(),
            Some("{broken json".to_string()),
        );
        vals.insert(
            "sponsor.show_segments".to_string(),
            Some(" FALSE ".to_string()),
        );
        vals.insert("feed.auto_read_days".to_string(), Some("14".to_string()));
        vals.insert("wheel.volume_delta".to_string(), Some("5".to_string()));

        let parsed = parse_settings_form_state(&vals);
        assert_eq!(parsed.selected, CUSTOM_QUALITY);
        assert_eq!(parsed.custom_format, "bestvideo+bestaudio");
        assert_eq!(parsed.tone_mapping, "bt2390");
        assert_eq!(parsed.compute_peak, "yes");
        assert!(!parsed.pip_default);
        // 不正値は既定値を維持する
        assert_eq!(parsed.pip_geometry, DEFAULT_PIP_GEOMETRY);
        assert_eq!(parsed.mpv_hwdec, "auto-safe");
        assert_eq!(parsed.ui_theme, "light");
        assert_eq!(parsed.ui_density, "compact");
        assert_eq!(parsed.ui_font_family, "biz_udp_gothic");
        assert_eq!(parsed.ui_language, "en");
        assert!(!parsed.confirm_unsaved);
        assert!(!parsed.sponsor_show_segments);
        assert_eq!(
            parsed.sponsor_actions.get("sponsor").map(String::as_str),
            Some("skip")
        );
        assert_eq!(parsed.feed_auto_read_days, "14");
        assert_eq!(parsed.wheel_delta, "5");

        // sponsor.show_segments の "0" / "no" も false、未設定は true
        let mut vals_zero = HashMap::new();
        vals_zero.insert("sponsor.show_segments".to_string(), Some("0".to_string()));
        assert!(!parse_settings_form_state(&vals_zero).sponsor_show_segments);
        let mut vals_no = HashMap::new();
        vals_no.insert("sponsor.show_segments".to_string(), Some("no".to_string()));
        assert!(!parse_settings_form_state(&vals_no).sponsor_show_segments);
        assert!(parse_settings_form_state(&HashMap::new()).sponsor_show_segments);
    }

    /// ST-03: `effective_quality_format` がプリセットとカスタム（トリム）を正しく返す。
    #[test]
    fn st_03_effective_quality_format() {
        assert_eq!(effective_quality_format("bv*+ba/b", "ignored"), "bv*+ba/b");
        assert_eq!(
            effective_quality_format(CUSTOM_QUALITY, "  bv*[height<=720]+ba  "),
            "bv*[height<=720]+ba"
        );
        assert_eq!(effective_quality_format(CUSTOM_QUALITY, "   "), "");
    }

    /// ST-04: `diff_settings_form_state` が無変更・各種変更・空カスタムスキップ注記・モニター表示を算出する。
    #[test]
    fn st_04_diff_settings_form_state_changes_and_monitors() {
        let saved = default_settings_form_state();
        let monitors = sample_monitors();
        assert!(diff_settings_form_state(&saved, &saved, Language::Ja, &monitors).is_empty());

        let mut curr = saved.clone();
        curr.selected = CUSTOM_QUALITY.to_string();
        curr.custom_format = "   ".to_string();
        curr.window_screen = "DISPLAY1".to_string();
        curr.tone_mapping = "bt2446a".to_string();
        curr.sponsor_actions
            .insert("intro".to_string(), "notify".to_string());

        let diff = diff_settings_form_state(&saved, &curr, Language::Ja, &monitors);
        let ids: Vec<&str> = diff.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "quality.format",
                "window.screen",
                "hdr.tone_mapping",
                "sponsor.categories:intro",
            ]
        );
        assert!(diff[0].note.is_some());
        assert!(diff[1].after_text.contains("DISPLAY1"));
        assert!(diff[1].after_text.contains("1920x1080"));
        assert_eq!(diff[2].after_text, "bt.2446a");
    }

    /// ST-05: 秘匿設定（`ytdlp.po_token` / `youtube.api_key`）の差分表示に平文が露出しない。
    #[test]
    fn st_05_diff_masks_secret_values() {
        let mut saved = default_settings_form_state();
        let mut curr = saved.clone();
        let secret_a = ["Secret", "Token", "Alpha", "111"].concat();
        let secret_b = ["Secret", "ApiKey", "Beta", "222"].concat();
        curr.po_token = secret_a.clone();
        curr.youtube_api_key = secret_b.clone();

        let diff1 = diff_settings_form_state(&saved, &curr, Language::En, &[]);
        assert_eq!(diff1.len(), 2);
        for item in &diff1 {
            assert!(!item.before_text.contains(&secret_a));
            assert!(!item.after_text.contains(&secret_a));
            assert!(!item.before_text.contains(&secret_b));
            assert!(!item.after_text.contains(&secret_b));
            assert_eq!(item.before_text, "Unset");
            assert_eq!(item.after_text, "***");
        }

        saved.youtube_api_key = secret_b;
        curr.youtube_api_key = ["Secret", "ApiKey", "Gamma", "333"].concat();
        curr.po_token.clear();
        let diff2 = diff_settings_form_state(&saved, &curr, Language::En, &[]);
        assert_eq!(diff2.len(), 1);
        assert_eq!(diff2[0].id, "youtube.api_key");
        assert_eq!(diff2[0].before_text, "***");
        assert_eq!(diff2[0].after_text, "*** (modified)");
    }

    /// ST-06: `validate_optional_range` の境界値・空欄・不正文字列を検証する。
    #[test]
    fn st_06_validate_optional_range() {
        assert_eq!(
            validate_optional_range("   ", 0.25, 4.0),
            RangeResult::Ok(String::new())
        );
        assert_eq!(
            validate_optional_range("0.25", 0.25, 4.0),
            RangeResult::Ok("0.25".to_string())
        );
        assert_eq!(
            validate_optional_range(" 4.0 ", 0.25, 4.0),
            RangeResult::Ok("4.0".to_string())
        );
        assert_eq!(
            validate_optional_range("0.24", 0.25, 4.0),
            RangeResult::Invalid("0.24".to_string())
        );
        assert_eq!(
            validate_optional_range("4.1", 0.25, 4.0),
            RangeResult::Invalid("4.1".to_string())
        );
        assert_eq!(
            validate_optional_range("abc", 0.25, 4.0),
            RangeResult::Invalid("abc".to_string())
        );
        assert_eq!(
            validate_optional_range("NaN", 0.25, 4.0),
            RangeResult::Invalid("NaN".to_string())
        );
    }

    /// ST-07: `validate_auto_read_days` の空欄・0 以上整数・負数・小数・非数を検証する。
    #[test]
    fn st_07_validate_auto_read_days() {
        assert_eq!(
            validate_auto_read_days(""),
            RangeResult::Ok("0".to_string())
        );
        assert_eq!(
            validate_auto_read_days(" 0 "),
            RangeResult::Ok("0".to_string())
        );
        assert_eq!(
            validate_auto_read_days("30"),
            RangeResult::Ok("30".to_string())
        );
        assert_eq!(
            validate_auto_read_days("-1"),
            RangeResult::Invalid("-1".to_string())
        );
        assert_eq!(
            validate_auto_read_days("1.5"),
            RangeResult::Invalid("1.5".to_string())
        );
        assert_eq!(
            validate_auto_read_days("xyz"),
            RangeResult::Invalid("xyz".to_string())
        );
    }

    /// ST-08: `validate_wheel_delta` の空欄スキップ・境界 ±100・範囲外・非数を検証する。
    #[test]
    fn st_08_validate_wheel_delta() {
        assert_eq!(validate_wheel_delta("  "), WheelDeltaResult::Skip);
        assert_eq!(
            validate_wheel_delta("-100"),
            WheelDeltaResult::Ok("-100".to_string())
        );
        assert_eq!(
            validate_wheel_delta("100"),
            WheelDeltaResult::Ok("100".to_string())
        );
        assert_eq!(
            validate_wheel_delta("2.5"),
            WheelDeltaResult::Ok("2.5".to_string())
        );
        assert_eq!(
            validate_wheel_delta("101"),
            WheelDeltaResult::Invalid("101".to_string())
        );
        assert_eq!(
            validate_wheel_delta("-100.5"),
            WheelDeltaResult::Invalid("-100.5".to_string())
        );
        assert_eq!(
            validate_wheel_delta("inf"),
            WheelDeltaResult::Invalid("inf".to_string())
        );
    }

    /// ST-09: `is_valid_pip_geometry`・`validate_non_negative_int_optional`・`normalize_optional_raw` を検証する。
    #[test]
    fn st_09_pip_geometry_and_timeout_validation() {
        assert!(is_valid_pip_geometry("480x270"));
        assert!(is_valid_pip_geometry("480x270-40-40"));
        assert!(is_valid_pip_geometry("1280x720+10+20"));
        assert!(!is_valid_pip_geometry("4x4"));
        assert!(!is_valid_pip_geometry("480x270-40"));
        assert!(!is_valid_pip_geometry("abc"));

        assert_eq!(
            validate_non_negative_int_optional(""),
            RangeResult::Ok(String::new())
        );
        assert_eq!(
            validate_non_negative_int_optional("0"),
            RangeResult::Ok("0".to_string())
        );
        assert_eq!(
            validate_non_negative_int_optional("30000"),
            RangeResult::Ok("30000".to_string())
        );
        assert_eq!(
            validate_non_negative_int_optional("-5"),
            RangeResult::Invalid("-5".to_string())
        );
        assert_eq!(normalize_optional_raw("  42  "), "42");
    }

    /// ST-10: 全保存成功時に全変更項目が `saved_snapshot` に確定され差分 0 になる。
    #[test]
    fn st_10_execute_settings_save_commits_all_on_success() {
        let mut saved = default_settings_form_state();
        let mut form = saved.clone();
        form.ui_theme = "light".to_string();
        form.ui_density = "compact".to_string();
        form.tone_mapping = "bt2390".to_string();
        form.shortcuts_on = true;

        let mut written = Vec::new();
        let res = execute_settings_save(&mut saved, &form, |k, v| {
            written.push((k, v.to_string()));
            Ok(())
        });

        assert!(res.validation_errors.is_empty());
        assert!(res.failed_writes.is_empty());
        assert!(written.contains(&("hdr.tone_mapping", "bt.2390".to_string())));
        assert!(written.contains(&("ui.shortcuts", "on".to_string())));
        assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());
    }

    /// ST-11: 途中失敗時は成功済み項目だけ `saved_snapshot` へ反映し、失敗項目以降は未保存のまま残す（`onCommitted` 不変条件）。
    #[test]
    fn st_11_execute_settings_save_partial_failure_keeps_failed_unsaved() {
        let mut saved = default_settings_form_state();
        let mut form = saved.clone();
        form.ui_theme = "light".to_string();
        form.ui_density = "compact".to_string();
        form.ui_language = "en".to_string();

        let res = execute_settings_save(&mut saved, &form, |k, _| {
            if k == "ui.density" {
                Err("db busy".to_string())
            } else {
                Ok(())
            }
        });

        assert_eq!(res.committed_keys, vec!["ui.theme"]);
        assert_eq!(res.failed_writes.len(), 1);
        assert_eq!(res.failed_writes[0].0, "ui.density");
        // 成功済みの ui.theme だけスナップショットへ反映済み
        assert_eq!(saved.ui_theme, "light");
        // 失敗した ui.density と未実行の ui.language は未保存のまま残る
        assert_eq!(saved.ui_density, "comfortable");
        assert_eq!(saved.ui_language, "ja");

        let remaining = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
        let remaining_ids: Vec<&str> = remaining.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(remaining_ids, vec!["ui.density", "ui.language"]);
    }

    /// ST-12: バリデーション不正項目と有効項目が混在するとき、有効項目のみ保存・コミットし不正項目はエラー報告する。
    #[test]
    fn st_12_execute_settings_save_mixed_valid_and_invalid() {
        let mut saved = default_settings_form_state();
        let mut form = saved.clone();
        form.initial_speed = "9.9".to_string(); // 範囲外（0.25..4.0）
        form.pip_default = false; // 有効

        let res = execute_settings_save(&mut saved, &form, |_k, _v| Ok(()));
        assert_eq!(res.validation_errors, vec!["player.initial_speed: 9.9"]);
        assert_eq!(res.committed_keys, vec!["pip.default"]);
        assert!(!saved.pip_default);
        assert_eq!(saved.initial_speed, "");
    }

    /// ST-13: 節検索フィルタが日本語・英語・`extra_labels`・大小無視・0 件・全 21 節を正しく判定する。
    #[test]
    fn st_13_filter_section_ids() {
        assert_eq!(filter_section_ids("", Language::Ja).len(), 21);
        assert_eq!(filter_section_ids("   ", Language::En).len(), 21);

        let ja_hits = filter_section_ids("画質", Language::Ja);
        assert!(ja_hits.contains(&SettingsSectionId::Quality));
        assert!(ja_hits.contains(&SettingsSectionId::Pip));

        let en_hits = filter_section_ids("TONE MAPPING", Language::En);
        assert!(en_hits.contains(&SettingsSectionId::Hdr));
        assert_eq!(en_hits.len(), 1);

        let extra_hits = filter_section_ids("PO TOKEN", Language::Ja);
        assert!(extra_hits.contains(&SettingsSectionId::Deps));

        let diag_hits = filter_section_ids("deno", Language::Ja);
        assert!(diag_hits.contains(&SettingsSectionId::Diag));

        // Phase 4-8b 追加 6 節の検索確認
        assert!(
            filter_section_ids("カテゴリ", Language::Ja).contains(&SettingsSectionId::Categories)
        );
        assert!(filter_section_ids("ブロック", Language::Ja).contains(&SettingsSectionId::Blocked));
        assert!(
            filter_section_ids("NG フィルタ", Language::Ja).contains(&SettingsSectionId::Filters)
        );
        assert!(
            filter_section_ids("NG ユーザー", Language::Ja).contains(&SettingsSectionId::NgUsers)
        );
        assert!(filter_section_ids("VACUUM", Language::En).contains(&SettingsSectionId::Ops));
        assert!(filter_section_ids("通知履歴", Language::Ja).contains(&SettingsSectionId::Notices));

        // Phase 4-8c 追加 update 節の検索確認
        assert!(
            filter_section_ids("アプリの更新", Language::Ja).contains(&SettingsSectionId::Update)
        );
        assert!(filter_section_ids("今すぐ確認", Language::Ja).contains(&SettingsSectionId::Update));
        assert!(filter_section_ids("App update", Language::En).contains(&SettingsSectionId::Update));

        assert!(filter_section_ids("zzz_no_such_setting_xyz", Language::Ja).is_empty());
    }

    /// ST-14: 離脱確認判定と TextInput 可視判定ヘルパを検証する。
    #[test]
    fn st_14_unsaved_leave_and_input_visibility_helpers() {
        assert!(should_confirm_unsaved_leave(false, true, true, true, false));
        assert!(!should_confirm_unsaved_leave(true, true, true, true, false));
        assert!(!should_confirm_unsaved_leave(
            false, false, true, true, false
        ));
        assert!(!should_confirm_unsaved_leave(
            false, true, false, true, false
        ));
        assert!(!should_confirm_unsaved_leave(false, true, true, true, true));
        assert!(!should_confirm_unsaved_leave(
            false, true, true, false, false
        ));

        assert!(is_settings_section_input_visible(true, true));
        assert!(!is_settings_section_input_visible(false, true));
        assert!(!is_settings_section_input_visible(true, false));

        assert!(is_settings_custom_quality_input_visible(true, true, true));
        assert!(!is_settings_custom_quality_input_visible(true, true, false));
        assert!(!is_settings_custom_quality_input_visible(false, true, true));
    }

    /// ST-15: `TONE_MAPPINGS` と mpv 値の双方向変換を検証する。
    #[test]
    fn st_15_tone_mapping_roundtrip() {
        assert_eq!(tone_mapping_to_mpv("bt2390"), "bt.2390");
        assert_eq!(tone_mapping_to_mpv("bt2446a"), "bt.2446a");
        assert_eq!(tone_mapping_to_mpv("hable"), "hable");
        assert_eq!(tone_mapping_from_mpv("bt.2390"), Some("bt2390"));
        assert_eq!(tone_mapping_from_mpv("bt.2446a"), Some("bt2446a"));
        assert_eq!(tone_mapping_from_mpv("bt2390"), Some("bt2390"));
        assert_eq!(tone_mapping_from_mpv("unknown"), None);
    }

    /// ST-16: 全体画質適用時の個別指定除外（`format_overrides`）と部分失敗後の再適用対象解決を検証する。
    #[test]
    fn st_16_quality_apply_targets_and_pending_retry() {
        let overrides = HashSet::from([2u32, 4u32]);
        assert_eq!(
            select_quality_apply_targets(&[1, 2, 3, 4, 5], &overrides),
            vec![1, 3, 5]
        );
        // 新規コミットがある場合はその式を優先
        assert_eq!(
            resolve_quality_to_apply(Some("bv*+ba/b"), None, "bv*+ba/b"),
            Some("bv*+ba/b".to_string())
        );
        // 新規コミットなしでも前回部分失敗の pending が現在実効式と一致すれば再適用対象になる
        assert_eq!(
            resolve_quality_to_apply(None, Some("bv*+ba/b"), "bv*+ba/b"),
            Some("bv*+ba/b".to_string())
        );
        // 現在実効式と不一致または空なら再適用しない
        assert_eq!(
            resolve_quality_to_apply(
                None,
                Some("bv*+ba/b"),
                "bv*[height<=1080]+ba/b[height<=1080]"
            ),
            None
        );
        assert_eq!(resolve_quality_to_apply(None, Some("bv*+ba/b"), ""), None);
    }

    /// ST-17: 非 `/settings` タブ遷移時に未保存離脱モーダルが孤立残留しないことを検証する。
    #[test]
    fn st_17_unsaved_leave_modal_requires_settings_tab() {
        assert!(is_unsaved_leave_modal_active(true, true));
        assert!(!is_unsaved_leave_modal_active(false, true));
        assert!(!is_unsaved_leave_modal_active(true, false));
        assert!(!is_unsaved_leave_modal_active(false, false));
    }

    /// ST-18: YouTube Data API 接続テスト結果がテスト時キーと現在入力一致かつ非空のときのみ表示されることを検証する。
    #[test]
    fn st_18_ytapi_test_result_matches_current_key_only() {
        let key_a = ["Sample", "Key", "Alpha"].concat();
        let key_b = ["Sample", "Key", "Beta"].concat();
        assert!(should_show_ytapi_test_result(
            &key_a,
            &format!("  {key_a}  ")
        ));
        assert!(!should_show_ytapi_test_result(&key_a, &key_b));
        assert!(!should_show_ytapi_test_result(&key_a, ""));
        assert!(!should_show_ytapi_test_result("", ""));
    }

    /// ST-19: 未初期化・読込中・保存中の設定フォームは編集・保存・接続テスト不可であることを検証する。
    #[test]
    fn st_19_uninitialized_settings_blocks_edit_and_save() {
        assert!(can_edit_or_save_settings(true, false, false));
        assert!(!can_edit_or_save_settings(false, false, false));
        assert!(!can_edit_or_save_settings(true, true, false));
        assert!(!can_edit_or_save_settings(true, false, true));
    }

    /// ST-20: 非 `Window` 経路からの離脱モーダル起動時の遅延フォーカス要求・1 回消費・非アクティブ/閉鎖時解除を検証する。
    #[test]
    fn st_20_unsaved_leave_modal_deferred_focus_lifecycle() {
        let mut st = UnsavedLeaveModalFocusState::default();
        assert!(!st.take_deferred_focus(true));

        // 起動要求 → アクティブ時の初回消費のみ true、2 回目は false
        st.request_deferred_focus();
        assert!(st.needs_focus);
        assert!(st.take_deferred_focus(true));
        assert!(!st.needs_focus);
        assert!(!st.take_deferred_focus(true));

        // モーダルが既に非アクティブ（他タブ遷移等）なら要求を破棄して false
        st.request_deferred_focus();
        assert!(!st.take_deferred_focus(false));
        assert!(!st.needs_focus);

        // 明示的な clear でも解除される
        st.request_deferred_focus();
        st.clear();
        assert!(!st.needs_focus);
        assert!(!st.take_deferred_focus(true));
    }

    /// ST-21: `ui.font_family` の既定値・正規化・差分検出・保存計画・`apply_committed_field`・節検索を検証する。
    #[test]
    fn st_21_ui_font_family_parse_diff_save_and_commit() {
        let def = default_settings_form_state();
        assert_eq!(def.ui_font_family, "meiryo_ui");

        // 正規化（未設定・未知値→meiryo_ui、前後空白・大文字許容）
        for (raw_val, expected) in [
            (None, "meiryo_ui"),
            (Some("meiryo_ui"), "meiryo_ui"),
            (Some("biz_udp_gothic"), "biz_udp_gothic"),
            (Some("  BIZ_UDP_GOTHIC  "), "biz_udp_gothic"),
            (Some("system"), "system"),
            (Some(" SYSTEM "), "system"),
            (Some("unknown_font"), "meiryo_ui"),
            (Some(""), "meiryo_ui"),
        ] {
            let mut vals = HashMap::new();
            vals.insert("ui.font_family".to_string(), raw_val.map(str::to_string));
            assert_eq!(parse_settings_form_state(&vals).ui_font_family, expected);
        }

        // 差分検出（日本語・英語）
        let mut saved = default_settings_form_state();
        let mut form = saved.clone();
        form.ui_font_family = "system".to_string();

        let diffs_ja = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
        assert_eq!(diffs_ja.len(), 1);
        assert_eq!(diffs_ja[0].id, "ui.font_family");
        assert_eq!(diffs_ja[0].field_label, "UI フォント");
        assert_eq!(diffs_ja[0].before_text, "Meiryo UI");
        assert_eq!(diffs_ja[0].after_text, "システム既定");

        let diffs_en = diff_settings_form_state(&saved, &form, Language::En, &[]);
        assert_eq!(diffs_en.len(), 1);
        assert_eq!(diffs_en[0].field_label, "UI font");
        assert_eq!(diffs_en[0].before_text, "Meiryo UI");
        assert_eq!(diffs_en[0].after_text, "System default");

        // 保存計画と apply_committed_field
        let plan = build_save_plan(&saved, &form);
        assert!(plan.validation_errors.is_empty());
        assert_eq!(plan.ops.len(), 1);
        assert_eq!(plan.ops[0].db_key, "ui.font_family");
        assert_eq!(plan.ops[0].write_value, "system");
        assert_eq!(
            plan.ops[0].committed,
            CommittedField::UiFontFamily("system".to_string())
        );

        apply_committed_field(&mut saved, &plan.ops[0].committed);
        assert_eq!(saved.ui_font_family, "system");
        assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());

        // 節検索で UI 節がヒットする
        assert!(filter_section_ids("UI フォント", Language::Ja).contains(&SettingsSectionId::Ui));
        assert!(filter_section_ids("ui.font_family", Language::En).contains(&SettingsSectionId::Ui));
    }

    #[test]
    fn player_backend_setting_parse_diff_and_save_plan() {
        for (raw_val, expected) in [
            (None, "ytb-player"),
            (Some("mpv"), "mpv"),
            (Some(" MPV "), "mpv"),
            (Some("ytb-player"), "ytb-player"),
            (Some(" YTB-PLAYER "), "ytb-player"),
            (Some("invalid"), "ytb-player"),
            (Some(""), "ytb-player"),
        ] {
            let mut vals = HashMap::new();
            vals.insert("player.backend".to_string(), raw_val.map(str::to_string));
            assert_eq!(parse_settings_form_state(&vals).player_backend, expected);
        }

        let mut saved = default_settings_form_state();
        assert_eq!(saved.player_backend, "ytb-player");
        let mut form = saved.clone();
        form.player_backend = "mpv".to_string();

        let diffs_ja = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
        assert_eq!(diffs_ja.len(), 1);
        assert_eq!(diffs_ja[0].id, "player.backend");

        let plan = build_save_plan(&saved, &form);
        assert!(plan.validation_errors.is_empty());
        assert_eq!(plan.ops.len(), 1);
        assert_eq!(plan.ops[0].db_key, "player.backend");
        assert_eq!(plan.ops[0].write_value, "mpv");
        assert_eq!(
            plan.ops[0].committed,
            CommittedField::PlayerBackend("mpv".to_string())
        );

        apply_committed_field(&mut saved, &plan.ops[0].committed);
        assert_eq!(saved.player_backend, "mpv");
        assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());

        assert!(
            filter_section_ids("player.backend", Language::En).contains(&SettingsSectionId::Player)
        );
    }
}
