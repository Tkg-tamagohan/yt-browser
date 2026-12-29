//! `/settings` のフォーム状態・DB 読込・保存計画・コミット反映。

use std::collections::{BTreeMap, HashMap};

use crate::theme::UiFontFamily;

use super::validation::{
    effective_quality_format, format_clean_number, is_valid_pip_geometry, normalize_optional_raw,
    parse_feed_auto_read_days, parse_off_disabled_enabled, parse_on_off_enabled,
    parse_optional_finite_text, ui_confirm_unsaved_enabled, validate_auto_read_days,
    validate_non_negative_int_optional, validate_optional_range, validate_wheel_delta, RangeResult,
    WheelDeltaResult,
};
use super::{
    tone_mapping_from_mpv, tone_mapping_to_mpv, COMPUTE_PEAK_OPTIONS, CUSTOM_QUALITY,
    DEFAULT_PIP_GEOMETRY, DEMUXER_MAX_BACK_BYTES_OPTIONS, DEMUXER_MAX_BYTES_OPTIONS, HWDEC_MODES,
    QUALITY_PRESETS, SPONSOR_ACTIONS, SPONSOR_CATEGORIES,
};

/// `/settings` 画面で編集・保存する全設定フォーム状態（39 設定対応）。
///
/// 数値入力欄は不正文字列入力中も差分検出・保存時検証ができるようテキストのまま保持する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsFormState {
    pub selected: String,
    pub custom_format: String,
    pub sponsor_actions: BTreeMap<String, String>,
    pub sponsor_show_segments: bool,
    pub wheel_delta: String,
    pub pip_geometry: String,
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
    pub player_smtc: bool,
    pub tone_mapping: String,
    pub compute_peak: String,
    pub mpv_extra_args: String,
    pub mpv_network_timeout: String,
    pub mpv_hwdec: String,
    pub mpv_demuxer_max_bytes: String,
    pub mpv_demuxer_max_back_bytes: String,
    pub ytdlp_path: String,
    pub deno_path: String,
    pub po_token: String,
    pub youtube_api_key: String,
    pub twitch_client_id: String,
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
        pip_geometry: DEFAULT_PIP_GEOMETRY.to_string(),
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
        player_smtc: true,
        tone_mapping: "auto".to_string(),
        compute_peak: "auto".to_string(),
        mpv_extra_args: String::new(),
        mpv_network_timeout: String::new(),
        mpv_hwdec: "auto-safe".to_string(),
        mpv_demuxer_max_bytes: "48MiB".to_string(),
        mpv_demuxer_max_back_bytes: "16MiB".to_string(),
        ytdlp_path: String::new(),
        deno_path: String::new(),
        po_token: String::new(),
        youtube_api_key: String::new(),
        twitch_client_id: String::new(),
    }
}

/// DB から読み込んだキー別の生文字列群を `SettingsFormState` へ変換する。
pub fn parse_settings_form_state(values: &HashMap<String, Option<String>>) -> SettingsFormState {
    let raw = |k: &str| -> Option<&str> { values.get(k).and_then(|v| v.as_deref()) };

    let mut next = default_settings_form_state();

    if let Some(cf) = raw(ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        next.custom_format = cf.to_string();
    }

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

    if let Some(geo) = raw("pip.geometry").map(str::trim) {
        if is_valid_pip_geometry(geo) {
            next.pip_geometry = geo.to_string();
        }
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
    next.player_smtc = parse_off_disabled_enabled(raw(ytb_core::mpv::SETTING_PLAYER_SMTC));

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
    if let Some(p) = raw(ytb_core::yt::SETTING_DENO_PATH) {
        next.deno_path = p.trim().to_string();
    }
    if let Some(tok) = raw("ytdlp.po_token") {
        next.po_token = tok.trim().to_string();
    }
    if let Some(api_key) = raw("youtube.api_key") {
        next.youtube_api_key = api_key.trim().to_string();
    }
    if let Some(cid) = raw(ytb_core::twitch::auth::SETTING_TWITCH_CLIENT_ID) {
        next.twitch_client_id = cid.trim().to_string();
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

// =============================================================================
// 保存計画・`savedSnapshot` / `onCommitted` 不変条件
// =============================================================================

/// 1 件の DB 書込操作とコミット後のスナップショット反映内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommittedField {
    Quality {
        selected: String,
        custom_format: Option<String>,
    },
    QualityCustomFormat(String),
    SponsorActions(BTreeMap<String, String>),
    SponsorShowSegments(bool),
    WheelDelta(String),
    PipGeometry(String),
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
    PlayerSmtc(bool),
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
    DenoPath(String),
    PoToken(String),
    YoutubeApiKey(String),
    TwitchClientId(String),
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

    // 1. quality.format / quality.custom_format
    let saved_q = effective_quality_format(&saved.selected, &saved.custom_format);
    let curr_q = effective_quality_format(&form.selected, &form.custom_format);
    if form.selected == CUSTOM_QUALITY && curr_q.is_empty() {
        plan.quality_skipped = true;
    } else if !curr_q.is_empty() && curr_q != saved_q {
        plan.quality_to_apply = Some(curr_q.clone());
        let committed_custom = (form.selected == CUSTOM_QUALITY).then(|| curr_q.clone());
        plan.ops.push(SettingsWriteOp {
            db_key: "quality.format",
            write_value: curr_q,
            committed: CommittedField::Quality {
                selected: form.selected.clone(),
                custom_format: committed_custom,
            },
        });
    }
    let saved_cf = saved.custom_format.trim();
    let curr_cf = form.custom_format.trim();
    if form.selected == CUSTOM_QUALITY {
        if !curr_cf.is_empty() && curr_cf != saved_cf {
            let cf = curr_cf.to_string();
            plan.ops.push(SettingsWriteOp {
                db_key: ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT,
                write_value: cf.clone(),
                committed: CommittedField::QualityCustomFormat(cf),
            });
        }
    } else if saved.selected == CUSTOM_QUALITY && !saved_cf.is_empty() {
        // 旧 DB（quality.custom_format 未設定）からプリセットへ切替時は保存済みカスタム式を退避する
        let cf = saved_cf.to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT,
            write_value: cf.clone(),
            committed: CommittedField::QualityCustomFormat(cf),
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

    // 4. pip.geometry（再生窓の初期位置とサイズ）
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
    if form.player_smtc != saved.player_smtc {
        plan.ops.push(SettingsWriteOp {
            db_key: ytb_core::mpv::SETTING_PLAYER_SMTC,
            write_value: bool_to_on_off(form.player_smtc),
            committed: CommittedField::PlayerSmtc(form.player_smtc),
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

    // 12. deps（ytdlp.path / deno.path / ytdlp.po_token / youtube.api_key）
    if form.ytdlp_path.trim() != saved.ytdlp_path.trim() {
        let v = form.ytdlp_path.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: "ytdlp.path",
            write_value: v.clone(),
            committed: CommittedField::YtdlpPath(v),
        });
    }
    if form.deno_path.trim() != saved.deno_path.trim() {
        let v = form.deno_path.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: ytb_core::yt::SETTING_DENO_PATH,
            write_value: v.clone(),
            committed: CommittedField::DenoPath(v),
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
    if form.twitch_client_id.trim() != saved.twitch_client_id.trim() {
        let v = form.twitch_client_id.trim().to_string();
        plan.ops.push(SettingsWriteOp {
            db_key: ytb_core::twitch::auth::SETTING_TWITCH_CLIENT_ID,
            write_value: v.clone(),
            committed: CommittedField::TwitchClientId(v),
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
            if let Some(cf) = custom_format {
                saved.custom_format = cf.clone();
            }
        }
        CommittedField::QualityCustomFormat(v) => {
            saved.custom_format = v.clone();
        }
        CommittedField::SponsorActions(actions) => {
            saved.sponsor_actions = actions.clone();
        }
        CommittedField::SponsorShowSegments(v) => saved.sponsor_show_segments = *v,
        CommittedField::WheelDelta(v) => saved.wheel_delta = v.clone(),
        CommittedField::PipGeometry(v) => saved.pip_geometry = v.clone(),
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
        CommittedField::PlayerSmtc(v) => saved.player_smtc = *v,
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
        CommittedField::DenoPath(v) => saved.deno_path = v.clone(),
        CommittedField::PoToken(v) => saved.po_token = v.clone(),
        CommittedField::YoutubeApiKey(v) => saved.youtube_api_key = v.clone(),
        CommittedField::TwitchClientId(v) => saved.twitch_client_id = v.clone(),
    }
}

/// 同期書込コールバックに対する `onCommitted` 逐次保存実行結果（単体テスト・逐次コミット検証用）。
#[cfg(test)]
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
#[cfg(test)]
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
