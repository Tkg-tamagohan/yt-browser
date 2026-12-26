//! `/settings` 画面の純粋ロジック（定数・フォーム状態・DB 読込・差分・保存計画・バリデーション・節検索）。
//!
//! `src/lib/settings-consts.ts`・`settings-diff-logic.ts`・`settings-save-logic.ts`・
//! `settings-filter.ts` の仕様を GPUI 向けに移植した UI 非依存モジュール。

mod diff;
mod draft;
#[cfg(test)]
mod tests;
mod validation;

use std::collections::{BTreeSet, HashMap};

use crate::i18n::{t, Language};

pub use diff::{diff_settings_form_state, format_screen_label, SettingsChangeItem};
pub use draft::{
    apply_committed_field, build_save_plan, default_settings_form_state, execute_settings_save,
    parse_settings_form_state, CommittedField, SettingsFormState, SettingsSaveExecution,
    SettingsSavePlan, SettingsWriteOp,
};
pub use validation::{
    can_edit_or_save_settings, decide_tab_switch, effective_quality_format,
    is_settings_custom_quality_input_visible, is_settings_section_input_visible,
    is_unsaved_leave_modal_active, is_valid_pip_geometry, normalize_optional_raw,
    parse_feed_auto_read_days, parse_off_disabled_enabled, parse_on_off_enabled,
    resolve_quality_to_apply, select_quality_apply_targets, should_confirm_unsaved_leave,
    should_show_ytapi_test_result, ui_confirm_unsaved_enabled, validate_auto_read_days,
    validate_non_negative_int_optional, validate_optional_range, validate_wheel_delta, RangeResult,
    TabSwitchDecision, TabSwitchGuardInput, TabSwitchOrigin, UnsavedLeaveModalFocusState,
    WheelDeltaResult,
};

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
pub const HWDEC_MODES: &[&str; 13] = &[
    "auto-safe",
    "auto",
    "auto-copy",
    "d3d11va",
    "d3d11va-copy",
    "d3d12va",
    "d3d12va-copy",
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

/// `/settings` で読み書きする全 42 設定キー（`ENCRYPTED_LOCAL_SETTINGS` 4 キーを含む）。
pub const SETTING_KEYS: &[&str; 42] = &[
    "quality.format",
    "quality.custom_format",
    "sponsor.categories",
    "sponsor.show_segments",
    "wheel.volume_delta",
    "pip.geometry",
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
    ytb_core::mpv::SETTING_PLAYER_SMTC,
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
    "deno.path",
    "ytdlp.po_token",
    "youtube.api_key",
    ytb_core::twitch::auth::SETTING_TWITCH_CLIENT_ID,
    ytb_core::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN,
    ytb_core::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN,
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

/// `/settings` 設定画面の 5 大分類カテゴリ。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingsCategory {
    Playback,
    FeedAndLive,
    DisplayAndControls,
    Filters,
    DepsAndData,
}

impl SettingsCategory {
    /// 表示順固定の全 5 大分類一覧。
    pub const ALL: [Self; 5] = [
        Self::Playback,
        Self::FeedAndLive,
        Self::DisplayAndControls,
        Self::Filters,
        Self::DepsAndData,
    ];

    /// カテゴリ表示名の i18n キーを返す。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Playback => "settings.category.playback",
            Self::FeedAndLive => "settings.category.feedAndLive",
            Self::DisplayAndControls => "settings.category.displayAndControls",
            Self::Filters => "settings.category.filters",
            Self::DepsAndData => "settings.category.depsAndData",
        }
    }
}

/// `/settings` 左サイドバー配置へ切り替える最小有効幅（px）。
pub const SETTINGS_SIDEBAR_BREAKPOINT_PX: f32 = 840.0;
/// `/settings` 左カテゴリサイドバーの固定幅（px）。
pub const SETTINGS_SIDEBAR_WIDTH_PX: f32 = 184.0;
/// `/settings` 有効幅計算で差し引く `QueuePanel` 幅（px）。
pub const SETTINGS_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;

/// `/settings` 設定画面の 21 節識別子。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingsSectionId {
    Quality,
    Wheel,
    Player,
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
    Twitch,
    Diag,
    Ops,
    Notices,
    Update,
}

impl SettingsSectionId {
    /// セクションが属する大分類カテゴリを返す。
    pub fn category(self) -> SettingsCategory {
        match self {
            Self::Quality
            | Self::Wheel
            | Self::Player
            | Self::Window
            | Self::Hdr
            | Self::Sponsor => SettingsCategory::Playback,
            Self::Feed | Self::Categories | Self::LiveWait => SettingsCategory::FeedAndLive,
            Self::Shortcuts | Self::ChatPopup | Self::Ui => SettingsCategory::DisplayAndControls,
            Self::Blocked | Self::Filters | Self::NgUsers => SettingsCategory::Filters,
            Self::Deps | Self::Twitch | Self::Diag | Self::Ops | Self::Notices | Self::Update => {
                SettingsCategory::DepsAndData
            }
        }
    }
}

/// 節検索定義。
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
        extra_labels: &["quality.format", "quality.custom_format", "ytdl-format"],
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
            "settings.player.smtc",
        ],
        extra_labels: &[
            "player.backend",
            "player.navigate_on_play",
            "smtc",
            "player.smtc",
        ],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Window,
        label_keys: &[
            "settings.window.title",
            "settings.window.screen",
            "settings.window.geometry",
            "settings.window.closeOnEof",
        ],
        extra_labels: &["window.screen", "pip.geometry", "player.close_on_eof"],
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
            "settings.deps.denoPath",
            "settings.deps.poToken",
            "settings.deps.youtubeApiKey",
        ],
        extra_labels: &[
            "yt-dlp",
            "ytdlp.path",
            "deno",
            "deno.path",
            "ytdlp.po_token",
            "po token",
            "youtube.api_key",
            "api key",
            "youtube data api",
        ],
    },
    SettingsSectionDef {
        id: SettingsSectionId::Twitch,
        label_keys: &[
            "settings.twitch.title",
            "settings.twitch.clientId",
            "settings.twitch.status.label",
            "settings.twitch.login",
            "settings.twitch.signOut",
        ],
        extra_labels: &["twitch", "twitch.client_id", "oauth", "device code"],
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

/// カテゴリと絞り込みクエリの AND 条件に一致する節 ID 集合を返す。
pub fn filter_section_ids_with_category(
    category: Option<SettingsCategory>,
    query: &str,
    lang: Language,
) -> BTreeSet<SettingsSectionId> {
    let mut visible = filter_section_ids(query, lang);
    if let Some(cat) = category {
        visible.retain(|id| id.category() == cat);
    }
    visible
}

/// 特定カテゴリ絞り込み中に検索 0 件となった際、「すべてで検索」導線を表示するか判定する。
pub fn should_show_search_all_categories_action(
    category: Option<SettingsCategory>,
    query: &str,
    visible_count: usize,
) -> bool {
    category.is_some() && !query.trim().is_empty() && visible_count == 0
}

/// 未保存変更の有無に応じて差分展開フラグを正規化する（変更 0 件時は自動で閉鎖へ戻す）。
pub fn reconcile_settings_diff_expanded(diff_expanded: bool, has_changes: bool) -> bool {
    diff_expanded && has_changes
}

/// `QueuePanel` 開閉状態を考慮した `/settings` ペイン有効幅を返す。
pub fn settings_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - SETTINGS_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 有効幅が閾値以上で左カテゴリサイドバー配置を使うべきか判定する。
pub fn settings_use_sidebar_layout(viewport_width: f32, queue_open: bool) -> bool {
    settings_effective_width(viewport_width, queue_open) >= SETTINGS_SIDEBAR_BREAKPOINT_PX
}

/// 復号不能な機微設定キーの破棄可否判定に必要な状態（Issue #534）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscardSecretGuard {
    pub initialized: bool,
    pub loading: bool,
    pub saving: bool,
    pub ops_busy: bool,
    pub ops_dialog_open: bool,
}

/// DB から読み込んだ三状態設定値をフォーム入力用マップと復号不能キー集合へ分離する（Issue #534）。
///
/// `Unreadable` は `None`（フォーム上は空文字）に倒し、キー名のみを集合へ記録して
/// 値や暗号文断片は一切保持しない。
pub fn partition_loaded_secret_states(
    states: impl IntoIterator<Item = (&'static str, ytb_core::db::SecretSettingState)>,
) -> (HashMap<String, Option<String>>, BTreeSet<String>) {
    let mut values = HashMap::new();
    let mut unreadable = BTreeSet::new();
    for (key, state) in states {
        match state {
            ytb_core::db::SecretSettingState::Present(v) => {
                values.insert(key.to_string(), Some(v));
            }
            ytb_core::db::SecretSettingState::Unset => {
                values.insert(key.to_string(), None);
            }
            ytb_core::db::SecretSettingState::Unreadable => {
                values.insert(key.to_string(), None);
                unreadable.insert(key.to_string());
            }
        }
    }
    (values, unreadable)
}

/// 復号不能な機微設定キーの破棄操作を開始できるか判定する（Issue #534・不変条件 #13）。
pub fn can_discard_unreadable_secret(
    key: &str,
    guard: DiscardSecretGuard,
    unreadable_secrets: &BTreeSet<String>,
    discarding_secret_keys: &BTreeSet<String>,
) -> bool {
    ytb_core::db::export::ENCRYPTED_LOCAL_SETTINGS.contains(&key)
        && can_edit_or_save_settings(guard.initialized, guard.loading, guard.saving)
        && !guard.ops_busy
        && !guard.ops_dialog_open
        && unreadable_secrets.contains(key)
        && !discarding_secret_keys.contains(key)
}
