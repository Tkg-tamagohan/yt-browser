//! `/settings` 設定画面（骨格・節検索・未保存変更バー・離脱確認モーダル・設定フォーム 14 節＋管理・運用 6 節）。
//!
//! 3 層一方向依存を維持するため、`shell` へ逆参照せず全操作をコールバック経由で受け取る。

use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, FocusHandle, Focusable, IntoElement,
    SharedString, Window,
};
use ytb_core::model::{DepStatus, MonitorInfo, YtApiAvailability, YtApiStatus, YtApiTestOutcome};

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{modal_overlay_closable, DismissModal};
use crate::components::text_input::TextInput;
use crate::components::toggle::toggle;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::async_guard::RequestGeneration;
use crate::logic::format::fmt_broadcast_datetime;
use crate::logic::settings::{
    can_edit_or_save_settings, compute_peak_label_key, default_settings_form_state,
    density_label_key, diff_settings_form_state, filter_section_ids, font_family_label_key,
    format_screen_label, is_settings_custom_quality_input_visible,
    is_settings_section_input_visible, language_label_key, live_wait_action_label_key,
    should_show_ytapi_test_result, sponsor_action_label_key, sponsor_category_label_key,
    theme_label_key, tone_mapping_to_mpv, SettingsChangeItem, SettingsFormState, SettingsSectionId,
    COMPUTE_PEAK_OPTIONS, CUSTOM_QUALITY, DEFAULT_PIP_GEOMETRY, DEMUXER_MAX_BACK_BYTES_OPTIONS,
    DEMUXER_MAX_BYTES_OPTIONS, HWDEC_MODES, LIVE_WAIT_ACTIONS, QUALITY_PRESETS, SPONSOR_ACTIONS,
    SPONSOR_CATEGORIES, TONE_MAPPINGS,
};
use crate::logic::settings_mgmt::NoticeHistoryStore;
use crate::logic::shortcuts::TextInputFocusState;
use crate::pages::settings_mgmt::{
    render_blocked_section, render_categories_section, render_filters_section,
    render_ngusers_section, render_notices_section, render_ops_section, SettingsMgmtCallbacks,
    SettingsMgmtState,
};
use crate::theme::{Density, Theme};

/// `/settings` ページが保持する全 16 個の `TextInput` スロット識別子。
///
/// 新規入力欄を追加した際に [`SettingsPageState::text_input`] と
/// [`SettingsPageState::is_text_input_visible`] の双方の網羅的 `match` を
/// コンパイル時に強制し、フォーカス検査・IME 未確定文字列クリアの片側登録漏れを防ぐ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsTextInputSlot {
    Filter,
    CustomFormat,
    WheelDelta,
    InitialSpeed,
    InitialVolume,
    PipGeometry,
    MpvExtraArgs,
    MpvNetworkTimeout,
    FeedAutoReadDays,
    ChatFontSize,
    ChatOpacity,
    YtDlpPath,
    PoToken,
    YoutubeApiKey,
    MgmtFilterPattern,
    MgmtNgUserPattern,
}

impl SettingsTextInputSlot {
    /// `/settings` 内の全 16 `TextInput` スロットの単一列挙テーブル。
    pub const ALL: [Self; 16] = [
        Self::Filter,
        Self::CustomFormat,
        Self::WheelDelta,
        Self::InitialSpeed,
        Self::InitialVolume,
        Self::PipGeometry,
        Self::MpvExtraArgs,
        Self::MpvNetworkTimeout,
        Self::FeedAutoReadDays,
        Self::ChatFontSize,
        Self::ChatOpacity,
        Self::YtDlpPath,
        Self::PoToken,
        Self::YoutubeApiKey,
        Self::MgmtFilterPattern,
        Self::MgmtNgUserPattern,
    ];
}

/// `/settings` ページが所有するフォーム状態・管理状態と 16 個の `TextInput` エンティティ。
pub struct SettingsPageState {
    pub initialized: bool,
    pub loading: bool,
    pub load_req: RequestGeneration,
    pub load_error: Option<String>,
    pub saving: bool,
    pub pending_quality_apply: Option<String>,
    pub form: SettingsFormState,
    pub saved_snapshot: SettingsFormState,
    pub monitors: Vec<MonitorInfo>,
    pub ytapi_status: Option<YtApiStatus>,
    pub ytapi_testing: bool,
    pub ytapi_test_req: RequestGeneration,
    pub ytapi_test_result: Option<(String, YtApiTestOutcome)>,
    pub show_po_token: bool,
    pub show_api_key: bool,
    pub filter_query: String,
    pub mgmt: SettingsMgmtState,

    // 全 14 入力欄
    pub filter_input: Entity<TextInput>,
    pub custom_format_input: Entity<TextInput>,
    pub wheel_delta_input: Entity<TextInput>,
    pub initial_speed_input: Entity<TextInput>,
    pub initial_volume_input: Entity<TextInput>,
    pub pip_geometry_input: Entity<TextInput>,
    pub mpv_extra_args_input: Entity<TextInput>,
    pub mpv_network_timeout_input: Entity<TextInput>,
    pub feed_auto_read_days_input: Entity<TextInput>,
    pub chat_font_size_input: Entity<TextInput>,
    pub chat_opacity_input: Entity<TextInput>,
    pub ytdlp_path_input: Entity<TextInput>,
    pub po_token_input: Entity<TextInput>,
    pub youtube_api_key_input: Entity<TextInput>,
}

impl SettingsPageState {
    pub fn new(theme: Theme, lang: Language, cx: &mut App) -> Self {
        let form = default_settings_form_state();
        let saved_snapshot = form.clone();

        let filter_input = cx.new(|cx| {
            TextInput::new(
                cx,
                t(lang, "settings.filter.placeholder").to_string(),
                theme,
            )
        });
        let custom_format_input = cx.new(|cx| TextInput::new(cx, "bv*[height<=1080]+ba/b", theme));
        let wheel_delta_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "2", theme);
            input.set_text(form.wheel_delta.clone(), cx);
            input
        });
        let initial_speed_input = cx.new(|cx| TextInput::new(cx, "1.0", theme));
        let initial_volume_input = cx.new(|cx| TextInput::new(cx, "100", theme));
        let pip_geometry_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, DEFAULT_PIP_GEOMETRY, theme);
            input.set_text(form.pip_geometry.clone(), cx);
            input
        });
        let mpv_extra_args_input = cx.new(|cx| TextInput::new(cx, "--demuxer-lavf-o=...", theme));
        let mpv_network_timeout_input = cx.new(|cx| TextInput::new(cx, "30000", theme));
        let feed_auto_read_days_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "0", theme);
            input.set_text(form.feed_auto_read_days.clone(), cx);
            input
        });
        let chat_font_size_input = cx.new(|cx| TextInput::new(cx, "14", theme));
        let chat_opacity_input = cx.new(|cx| TextInput::new(cx, "1.0", theme));
        let ytdlp_path_input = cx.new(|cx| {
            TextInput::new(
                cx,
                t(lang, "settings.deps.ytdlpPath.placeholder").to_string(),
                theme,
            )
        });
        let po_token_input = cx.new(|cx| {
            let mut input = TextInput::new(
                cx,
                t(lang, "settings.deps.poToken.placeholder").to_string(),
                theme,
            );
            input.set_masked(true, cx);
            input
        });
        let youtube_api_key_input = cx.new(|cx| {
            let mut input = TextInput::new(
                cx,
                t(lang, "settings.deps.youtubeApiKeyPlaceholder").to_string(),
                theme,
            );
            input.set_masked(true, cx);
            input
        });

        let mgmt = SettingsMgmtState::new(theme, lang, cx);

        let state = Self {
            initialized: false,
            loading: false,
            load_req: RequestGeneration::new(),
            load_error: None,
            saving: false,
            pending_quality_apply: None,
            form,
            saved_snapshot,
            monitors: Vec::new(),
            ytapi_status: None,
            ytapi_testing: false,
            ytapi_test_req: RequestGeneration::new(),
            ytapi_test_result: None,
            show_po_token: false,
            show_api_key: false,
            filter_query: String::new(),
            mgmt,
            filter_input,
            custom_format_input,
            wheel_delta_input,
            initial_speed_input,
            initial_volume_input,
            pip_geometry_input,
            mpv_extra_args_input,
            mpv_network_timeout_input,
            feed_auto_read_days_input,
            chat_font_size_input,
            chat_opacity_input,
            ytdlp_path_input,
            po_token_input,
            youtube_api_key_input,
        };
        // 初回 DB 読込が完了するまで既定値フォームからの誤編集・誤保存を防止する
        state.set_form_inputs_disabled(true, cx);
        state
    }

    /// 進行中の YouTube Data API 接続テストを失効させ、旧キーの結果を破棄する。
    pub fn invalidate_ytapi_test(&mut self) {
        self.ytapi_test_req.invalidate();
        self.ytapi_testing = false;
        self.ytapi_test_result = None;
    }

    /// スロット識別子から対応する `Entity<TextInput>` を網羅的 `match` で引く。
    pub fn text_input(&self, slot: SettingsTextInputSlot) -> &Entity<TextInput> {
        match slot {
            SettingsTextInputSlot::Filter => &self.filter_input,
            SettingsTextInputSlot::CustomFormat => &self.custom_format_input,
            SettingsTextInputSlot::WheelDelta => &self.wheel_delta_input,
            SettingsTextInputSlot::InitialSpeed => &self.initial_speed_input,
            SettingsTextInputSlot::InitialVolume => &self.initial_volume_input,
            SettingsTextInputSlot::PipGeometry => &self.pip_geometry_input,
            SettingsTextInputSlot::MpvExtraArgs => &self.mpv_extra_args_input,
            SettingsTextInputSlot::MpvNetworkTimeout => &self.mpv_network_timeout_input,
            SettingsTextInputSlot::FeedAutoReadDays => &self.feed_auto_read_days_input,
            SettingsTextInputSlot::ChatFontSize => &self.chat_font_size_input,
            SettingsTextInputSlot::ChatOpacity => &self.chat_opacity_input,
            SettingsTextInputSlot::YtDlpPath => &self.ytdlp_path_input,
            SettingsTextInputSlot::PoToken => &self.po_token_input,
            SettingsTextInputSlot::YoutubeApiKey => &self.youtube_api_key_input,
            SettingsTextInputSlot::MgmtFilterPattern => &self.mgmt.filter_pattern_input,
            SettingsTextInputSlot::MgmtNgUserPattern => &self.mgmt.nguser_pattern_input,
        }
    }

    /// スロット識別子に対応する実マウント可視条件を網羅的 `match` で判定する。
    pub fn is_text_input_visible(
        &self,
        slot: SettingsTextInputSlot,
        on_settings_tab: bool,
        visible_sections: Option<&BTreeSet<SettingsSectionId>>,
    ) -> bool {
        let vis = |sec: SettingsSectionId| {
            is_settings_section_input_visible(
                on_settings_tab,
                visible_sections.is_some_and(|s| s.contains(&sec)),
            )
        };
        match slot {
            SettingsTextInputSlot::Filter => on_settings_tab,
            SettingsTextInputSlot::CustomFormat => is_settings_custom_quality_input_visible(
                on_settings_tab,
                visible_sections.is_some_and(|s| s.contains(&SettingsSectionId::Quality)),
                self.form.selected == CUSTOM_QUALITY,
            ),
            SettingsTextInputSlot::WheelDelta => vis(SettingsSectionId::Wheel),
            SettingsTextInputSlot::InitialSpeed | SettingsTextInputSlot::InitialVolume => {
                vis(SettingsSectionId::Player)
            }
            SettingsTextInputSlot::PipGeometry => vis(SettingsSectionId::Window),
            SettingsTextInputSlot::MpvExtraArgs | SettingsTextInputSlot::MpvNetworkTimeout => {
                vis(SettingsSectionId::Hdr)
            }
            SettingsTextInputSlot::FeedAutoReadDays => vis(SettingsSectionId::Feed),
            SettingsTextInputSlot::ChatFontSize | SettingsTextInputSlot::ChatOpacity => {
                vis(SettingsSectionId::ChatPopup)
            }
            SettingsTextInputSlot::YtDlpPath
            | SettingsTextInputSlot::PoToken
            | SettingsTextInputSlot::YoutubeApiKey => vis(SettingsSectionId::Deps),
            SettingsTextInputSlot::MgmtFilterPattern => vis(SettingsSectionId::Filters),
            SettingsTextInputSlot::MgmtNgUserPattern => vis(SettingsSectionId::NgUsers),
        }
    }

    /// 全 16 個の `TextInput` と可視条件の組を単一レジストリとして返す。
    pub fn registered_text_inputs(
        &self,
        on_settings_tab: bool,
        lang: Language,
    ) -> [(&Entity<TextInput>, bool); 16] {
        let visible_sections = if on_settings_tab {
            Some(filter_section_ids(&self.filter_query, lang))
        } else {
            None
        };
        SettingsTextInputSlot::ALL.map(|slot| {
            (
                self.text_input(slot),
                self.is_text_input_visible(slot, on_settings_tab, visible_sections.as_ref()),
            )
        })
    }

    /// 全 16 個の `TextInput` への参照一覧（購読登録・テーマ同期・IME 解除用）。
    pub fn all_inputs(&self) -> [&Entity<TextInput>; 16] {
        SettingsTextInputSlot::ALL.map(|slot| self.text_input(slot))
    }

    /// フォーム入力 13 個（節検索入力を除く）の有効/無効状態を一括切替する（保存中相互排他用）。
    pub fn set_form_inputs_disabled(&self, disabled: bool, cx: &mut App) {
        for input in [
            &self.custom_format_input,
            &self.wheel_delta_input,
            &self.initial_speed_input,
            &self.initial_volume_input,
            &self.pip_geometry_input,
            &self.mpv_extra_args_input,
            &self.mpv_network_timeout_input,
            &self.feed_auto_read_days_input,
            &self.chat_font_size_input,
            &self.chat_opacity_input,
            &self.ytdlp_path_input,
            &self.po_token_input,
            &self.youtube_api_key_input,
        ] {
            input.update(cx, |i, cx| i.set_disabled(disabled, cx));
        }
    }

    /// 全 16 個の `TextInput` の可視条件（実マウント条件と完全一致）とフォーカス状態を返す。
    pub fn text_input_focus_states(
        &self,
        on_settings_tab: bool,
        lang: Language,
        window: &Window,
        cx: &App,
    ) -> [TextInputFocusState; 16] {
        self.registered_text_inputs(on_settings_tab, lang)
            .map(|(input, visible)| TextInputFocusState {
                visible,
                handle_focused: input.read(cx).focus_handle(cx).is_focused(window),
            })
    }

    /// 全 16 入力欄の MS-IME 未確定変換範囲のみを解除する。
    pub fn clear_marked_text(&self, cx: &mut App) {
        for input in self.all_inputs() {
            if input.read(cx).has_marked_text() {
                input.update(cx, |i, cx| i.clear_marked_text(cx));
            }
        }
    }

    /// いずれかの入力欄が MS-IME 未確定変換中か返す。
    pub fn has_marked_text(&self, cx: &App) -> bool {
        self.all_inputs()
            .iter()
            .any(|i| i.read(cx).has_marked_text())
    }

    /// 全 15 入力欄へテーマを反映する。
    pub fn sync_theme(&self, theme: Theme, cx: &mut App) {
        for input in self.all_inputs() {
            input.update(cx, |i, cx| i.set_theme(theme, cx));
        }
    }

    /// 全 15 入力欄へテーマと言語別プレースホルダを反映する。
    pub fn sync_theme_and_lang(&self, theme: Theme, lang: Language, cx: &mut App) {
        self.sync_theme(theme, cx);
        let filter_ph = t(lang, "settings.filter.placeholder").to_string();
        self.filter_input
            .update(cx, |i, cx| i.set_placeholder(filter_ph, cx));
        let ytdlp_ph = t(lang, "settings.deps.ytdlpPath.placeholder").to_string();
        self.ytdlp_path_input
            .update(cx, |i, cx| i.set_placeholder(ytdlp_ph, cx));
        let po_ph = t(lang, "settings.deps.poToken.placeholder").to_string();
        self.po_token_input
            .update(cx, |i, cx| i.set_placeholder(po_ph, cx));
        let api_ph = t(lang, "settings.deps.youtubeApiKeyPlaceholder").to_string();
        self.youtube_api_key_input
            .update(cx, |i, cx| i.set_placeholder(api_ph, cx));
        self.mgmt.sync_placeholders(lang, cx);
    }

    /// `self.form` の各フィールド値を 13 フォーム `TextInput` へ反映する。
    pub fn sync_inputs_from_form(&self, cx: &mut App) {
        let pairs: [(&Entity<TextInput>, &str); 13] = [
            (&self.custom_format_input, &self.form.custom_format),
            (&self.wheel_delta_input, &self.form.wheel_delta),
            (&self.initial_speed_input, &self.form.initial_speed),
            (&self.initial_volume_input, &self.form.initial_volume),
            (&self.pip_geometry_input, &self.form.pip_geometry),
            (&self.mpv_extra_args_input, &self.form.mpv_extra_args),
            (
                &self.mpv_network_timeout_input,
                &self.form.mpv_network_timeout,
            ),
            (
                &self.feed_auto_read_days_input,
                &self.form.feed_auto_read_days,
            ),
            (&self.chat_font_size_input, &self.form.chat_font_size),
            (&self.chat_opacity_input, &self.form.chat_opacity),
            (&self.ytdlp_path_input, &self.form.ytdlp_path),
            (&self.po_token_input, &self.form.po_token),
            (&self.youtube_api_key_input, &self.form.youtube_api_key),
        ];
        for (entity, val) in pairs {
            if entity.read(cx).text() != val {
                let text = val.to_string();
                entity.update(cx, |i, cx| i.set_text(text, cx));
            }
        }
    }

    /// 現在の未保存差分一覧を算出する。
    pub fn changes(&self, lang: Language) -> Vec<SettingsChangeItem> {
        diff_settings_form_state(&self.saved_snapshot, &self.form, lang, &self.monitors)
    }
}

pub type UnitCb = Rc<dyn Fn(&mut Window, &mut App)>;
pub type StrCb = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type PairStrCb = Rc<dyn Fn(String, String, &mut Window, &mut App)>;

/// `/settings` 画面のユーザー操作コールバック束。
pub struct SettingsCallbacks {
    pub on_clear_filter: UnitCb,
    pub on_reload: UnitCb,
    pub on_save: UnitCb,
    pub on_reset: UnitCb,
    pub on_select_quality: StrCb,
    pub on_select_player_backend: StrCb,
    pub on_toggle_navigate_on_play: UnitCb,
    pub on_select_window_screen: StrCb,
    pub on_toggle_close_on_eof: UnitCb,
    pub on_select_tone_mapping: StrCb,
    pub on_select_compute_peak: StrCb,
    pub on_select_hwdec: StrCb,
    pub on_select_demuxer_max_bytes: StrCb,
    pub on_select_demuxer_max_back_bytes: StrCb,
    pub on_toggle_sponsor_show_segments: UnitCb,
    pub on_select_sponsor_action: PairStrCb,
    pub on_toggle_feed_show_shorts: UnitCb,
    pub on_toggle_feed_notify_new: UnitCb,
    pub on_toggle_feed_auto_read_played: UnitCb,
    pub on_select_live_wait_action: StrCb,
    pub on_toggle_shortcuts: UnitCb,
    pub on_toggle_chat_show_author: UnitCb,
    pub on_toggle_chat_close_on_end: UnitCb,
    pub on_select_ui_theme: StrCb,
    pub on_select_ui_density: StrCb,
    pub on_select_ui_font_family: StrCb,
    pub on_select_ui_language: StrCb,
    pub on_toggle_confirm_unsaved: UnitCb,
    pub on_toggle_show_po_token: UnitCb,
    pub on_clear_po_token: UnitCb,
    pub on_toggle_show_api_key: UnitCb,
    pub on_clear_api_key: UnitCb,
    pub on_test_ytapi: UnitCb,
    pub on_refresh_deps: UnitCb,
    pub on_check_update: UnitCb,
}

/// 折返し可能なチップ型選択肢グループ。
#[allow(clippy::too_many_arguments)]
fn chip_select(
    id_prefix: &'static str,
    options: &[(String, String)],
    selected: &str,
    disabled: bool,
    theme: Theme,
    on_select: StrCb,
) -> AnyElement {
    let mut row = div().flex().flex_wrap().items_center().gap_1();
    for (idx, (val, label)) in options.iter().enumerate() {
        let active = val == selected;
        let v = val.clone();
        let cb = on_select.clone();
        let el = div()
            .id((id_prefix, idx))
            .px_2p5()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(if active { theme.accent } else { theme.border })
            .bg(if active {
                theme.bg_highlight
            } else {
                theme.bg_deep
            })
            .text_xs()
            .text_color(if active {
                theme.nav_active_fg
            } else if disabled {
                theme.fg_muted
            } else {
                theme.fg_dim
            })
            .child(SharedString::from(label.clone()));

        let el = if disabled {
            el.opacity(0.5)
        } else {
            el.cursor_pointer()
                .hover(move |s| s.bg(theme.bg_hover))
                .on_click(move |_, win, cx| cb(v.clone(), win, cx))
        };
        row = row.child(el);
    }
    row.into_any_element()
}

fn section_card(
    title: impl Into<SharedString>,
    desc: Option<SharedString>,
    theme: Theme,
    pad: f32,
) -> gpui::Div {
    let mut card = div()
        .p(px(pad))
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(title.into()),
        );
    if let Some(d) = desc {
        card = card.child(div().text_xs().text_color(theme.fg_muted).child(d));
    }
    card
}

fn field_block(
    label: impl Into<SharedString>,
    desc: Option<SharedString>,
    control: AnyElement,
    theme: Theme,
) -> AnyElement {
    let mut block = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().text_color(theme.fg).child(label.into()))
        .child(control);
    if let Some(d) = desc {
        block = block.child(div().text_xs().text_color(theme.fg_muted).child(d));
    }
    block.into_any_element()
}

fn ytapi_status_label_key(status: Option<&YtApiStatus>) -> &'static str {
    match status.map(|s| s.state) {
        Some(YtApiAvailability::Active) => "settings.deps.youtubeApiKeyStatusActive",
        Some(YtApiAvailability::KeyInvalid) => "settings.deps.youtubeApiKeyStatusKeyInvalid",
        Some(YtApiAvailability::SharedQuota) => "settings.deps.youtubeApiKeyStatusSharedQuota",
        Some(YtApiAvailability::SearchQuota) => "settings.deps.youtubeApiKeyStatusSearchQuota",
        _ => "settings.deps.youtubeApiKeyStatusUnset",
    }
}

/// `/settings` 画面全体を描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_settings_page(
    state: &SettingsPageState,
    deps_list: &[DepStatus],
    deps_loading: bool,
    notice_history: &NoticeHistoryStore,
    tz_offset_minutes: i32,
    update_checking: bool,
    update_installing: bool,
    theme: Theme,
    density: Density,
    lang: Language,
    cb: SettingsCallbacks,
    mgmt_cb: SettingsMgmtCallbacks,
) -> AnyElement {
    let metrics = density.metrics();
    let pad = metrics.row_pad_y + 6.0;
    let busy = !can_edit_or_save_settings(state.initialized, state.loading, state.saving)
        || state.mgmt.ops_busy.is_active()
        || state.mgmt.ops_dialog_open;
    let changes = if state.initialized {
        state.changes(lang)
    } else {
        Vec::new()
    };
    let has_changes = !changes.is_empty();
    let has_pending_apply = state.pending_quality_apply.is_some();
    let visible = filter_section_ids(&state.filter_query, lang);

    let mut header = div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(metrics.row_gap));

    // ---- 節検索バー ----
    let filter_clear_disabled = state.filter_query.is_empty();
    let on_clear_filter = cb.on_clear_filter.clone();
    header = header.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_1().min_w_0().child(state.filter_input.clone()))
            .child(button(
                "settings-filter-clear",
                t(lang, "settings.filter.clear"),
                ButtonVariant::Default,
                filter_clear_disabled,
                theme,
                move |_, win, cx| on_clear_filter(win, cx),
            )),
    );

    // ---- 読込エラーバナー（未初期化時のみ表示・再読込導線付き） ----
    if let Some(err_msg) = &state.load_error {
        let on_reload = cb.on_reload.clone();
        header = header.child(
            div()
                .p(px(pad))
                .rounded_md()
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.danger)
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().text_xs().text_color(theme.danger).child(t_fmt(
                    lang,
                    "settings.loadFailed",
                    &[("message", err_msg)],
                )))
                .child(button(
                    "settings-reload-btn",
                    t(lang, "settings.reload"),
                    ButtonVariant::Primary,
                    state.loading
                        || state.saving
                        || state.mgmt.ops_busy.is_active()
                        || state.mgmt.ops_dialog_open,
                    theme,
                    move |_, win, cx| on_reload(win, cx),
                )),
        );
    }

    // ---- 未保存変更バー ----
    let count_str = changes.len().to_string();
    let changes_heading = if has_changes {
        t_fmt(lang, "settings.changes.count", &[("count", &count_str)])
    } else {
        t(lang, "settings.changes.empty").to_string()
    };
    let save_label = if state.saving {
        t(lang, "settings.saving")
    } else {
        t(lang, "settings.saveAll")
    };
    let on_save = cb.on_save.clone();
    let on_reset = cb.on_reset.clone();

    let mut unsaved_bar = div()
        .p(px(pad))
        .rounded_md()
        .bg(if has_changes {
            theme.bg_highlight
        } else {
            theme.bg_panel
        })
        .border_1()
        .border_color(if has_changes {
            theme.accent
        } else {
            theme.border
        })
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if has_changes {
                            theme.fg_strong
                        } else {
                            theme.fg_muted
                        })
                        .child(changes_heading),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(button(
                            "settings-reset-btn",
                            t(lang, "settings.reset"),
                            ButtonVariant::Default,
                            busy || !has_changes,
                            theme,
                            move |_, win, cx| on_reset(win, cx),
                        ))
                        .child(button(
                            "settings-save-btn",
                            save_label,
                            ButtonVariant::Primary,
                            busy || (!has_changes && !has_pending_apply),
                            theme,
                            move |_, win, cx| on_save(win, cx),
                        )),
                ),
        );

    if has_changes {
        let mut diff_list = div()
            .id("settings-changes-diff")
            .max_h(px(140.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        for item in &changes {
            let mut line = div()
                .text_xs()
                .text_color(theme.fg)
                .flex()
                .flex_wrap()
                .gap_1()
                .child(
                    div()
                        .text_color(theme.fg_muted)
                        .child(format!("[{}] {}", item.section_label, item.field_label)),
                )
                .child(
                    div()
                        .text_color(theme.fg_dim)
                        .child(item.before_text.clone()),
                )
                .child(div().text_color(theme.fg_muted).child("→"))
                .child(
                    div()
                        .text_color(theme.fg_strong)
                        .child(item.after_text.clone()),
                );
            if let Some(note) = &item.note {
                line = line.child(div().text_color(theme.warn).child(format!("({note})")));
            }
            diff_list = diff_list.child(line);
        }
        unsaved_bar = unsaved_bar.child(diff_list);
    }
    header = header.child(unsaved_bar);

    let mut page = div()
        .id("settings-sections-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pr_1()
        .flex()
        .flex_col()
        .gap(px(metrics.row_gap + 6.0))
        .pb_6();

    // ---- 検索 0 件時 ----
    if visible.is_empty() {
        page = page.child(
            div()
                .p(px(pad))
                .rounded_md()
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.border)
                .text_sm()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.filter.noMatch").to_string()),
        );
        return div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap))
            .child(header)
            .child(page)
            .into_any_element();
    }

    // ---- 1. quality（画質） ----
    if visible.contains(&SettingsSectionId::Quality) {
        let mut opts: Vec<(String, String)> = QUALITY_PRESETS
            .iter()
            .map(|p| (p.format.to_string(), t(lang, p.label_key).to_string()))
            .collect();
        opts.push((
            CUSTOM_QUALITY.to_string(),
            t(lang, "settings.quality.custom").to_string(),
        ));
        let mut card = section_card(
            t(lang, "settings.quality.title"),
            Some(t(lang, "settings.quality.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.quality.format.label"),
            None,
            chip_select(
                "set-quality",
                &opts,
                &state.form.selected,
                busy,
                theme,
                cb.on_select_quality.clone(),
            ),
            theme,
        ));
        if state.form.selected == CUSTOM_QUALITY {
            card = card.child(field_block(
                t(lang, "settings.quality.custom"),
                None,
                state.custom_format_input.clone().into_any_element(),
                theme,
            ));
        }
        page = page.child(card);
    }

    // ---- 2. wheel（ホイール割り当て） ----
    if visible.contains(&SettingsSectionId::Wheel) {
        let card = section_card(
            t(lang, "settings.wheel.title"),
            Some(t(lang, "settings.wheel.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.wheel.volumeDelta"),
            None,
            div()
                .w(px(160.0))
                .child(state.wheel_delta_input.clone())
                .into_any_element(),
            theme,
        ));
        page = page.child(card);
    }

    // ---- 3. player（再生） ----
    if visible.contains(&SettingsSectionId::Player) {
        let on_nav = cb.on_toggle_navigate_on_play.clone();
        let backend_opts: Vec<(String, String)> = crate::logic::settings::PLAYER_BACKEND_OPTIONS
            .iter()
            .map(|&v| {
                let label_key = if v == "ytb-player" {
                    "settings.player.backend.ytbPlayer"
                } else {
                    "settings.player.backend.mpv"
                };
                (v.to_string(), t(lang, label_key).to_string())
            })
            .collect();
        let card = section_card(
            t(lang, "settings.player.title"),
            Some(t(lang, "settings.player.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.player.backend"),
            Some(t(lang, "settings.player.backend.desc").to_string().into()),
            chip_select(
                "set-player-backend",
                &backend_opts,
                &state.form.player_backend,
                busy,
                theme,
                cb.on_select_player_backend.clone(),
            ),
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_4()
                .child(field_block(
                    t(lang, "settings.player.initialSpeed"),
                    Some(
                        t(lang, "settings.player.initialSpeed.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(160.0))
                        .child(state.initial_speed_input.clone())
                        .into_any_element(),
                    theme,
                ))
                .child(field_block(
                    t(lang, "settings.player.initialVolume"),
                    Some(
                        t(lang, "settings.player.initialVolume.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(160.0))
                        .child(state.initial_volume_input.clone())
                        .into_any_element(),
                    theme,
                )),
        )
        .child(toggle(
            "set-navigate-on-play",
            t(lang, "settings.player.navigateOnPlay"),
            state.form.navigate_on_play,
            busy,
            theme,
            move |_, win, cx| on_nav(win, cx),
        ));
        page = page.child(card);
    }

    // ---- 4. window（再生窓） ----
    if visible.contains(&SettingsSectionId::Window) {
        let mut screen_opts = vec![(
            String::new(),
            t(lang, "settings.window.screen.auto").to_string(),
        )];
        for m in &state.monitors {
            if let Some(name) = &m.name {
                screen_opts.push((
                    name.clone(),
                    format_screen_label(name, &state.monitors, lang),
                ));
            }
        }
        if !state.form.window_screen.is_empty()
            && !screen_opts
                .iter()
                .any(|(v, _)| v == &state.form.window_screen)
        {
            screen_opts.push((
                state.form.window_screen.clone(),
                format_screen_label(&state.form.window_screen, &state.monitors, lang),
            ));
        }
        let screen_desc = if state.monitors.is_empty() {
            t(lang, "settings.window.screen.none").to_string()
        } else {
            t(lang, "settings.window.screen.desc").to_string()
        };
        let on_eof = cb.on_toggle_close_on_eof.clone();
        let card = section_card(
            t(lang, "settings.window.title"),
            Some(t(lang, "settings.window.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.window.screen"),
            Some(screen_desc.into()),
            chip_select(
                "set-window-screen",
                &screen_opts,
                &state.form.window_screen,
                busy,
                theme,
                cb.on_select_window_screen.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.window.geometry"),
            Some(t(lang, "settings.window.geometry.desc").to_string().into()),
            div()
                .w(px(260.0))
                .child(state.pip_geometry_input.clone())
                .into_any_element(),
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-close-on-eof",
                    t(lang, "settings.window.closeOnEof"),
                    state.form.close_on_eof,
                    busy,
                    theme,
                    move |_, win, cx| on_eof(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.window.closeOnEof.desc").to_string()),
                ),
        );
        page = page.child(card);
    }

    // ---- 6. hdr（HDR・mpv 引数） ----
    if visible.contains(&SettingsSectionId::Hdr) {
        let tone_opts: Vec<(String, String)> = TONE_MAPPINGS
            .iter()
            .map(|&id| {
                let label = if id == "auto" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    tone_mapping_to_mpv(id).to_string()
                };
                (id.to_string(), label)
            })
            .collect();
        let peak_opts: Vec<(String, String)> = COMPUTE_PEAK_OPTIONS
            .iter()
            .map(|&v| {
                (
                    v.to_string(),
                    t(lang, compute_peak_label_key(v)).to_string(),
                )
            })
            .collect();
        let hwdec_opts: Vec<(String, String)> = HWDEC_MODES
            .iter()
            .map(|&v| (v.to_string(), v.to_string()))
            .collect();
        let demux_max_opts: Vec<(String, String)> = DEMUXER_MAX_BYTES_OPTIONS
            .iter()
            .map(|&v| {
                let label = if v == "mpv" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    v.to_string()
                };
                (v.to_string(), label)
            })
            .collect();
        let demux_back_opts: Vec<(String, String)> = DEMUXER_MAX_BACK_BYTES_OPTIONS
            .iter()
            .map(|&v| {
                let label = if v == "mpv" {
                    t(lang, "settings.hdr.auto").to_string()
                } else {
                    v.to_string()
                };
                (v.to_string(), label)
            })
            .collect();

        let card = section_card(
            t(lang, "settings.hdr.title"),
            Some(t(lang, "settings.hdr.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.hdr.toneMapping"),
            None,
            chip_select(
                "set-hdr-tone",
                &tone_opts,
                &state.form.tone_mapping,
                busy,
                theme,
                cb.on_select_tone_mapping.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.computePeak"),
            None,
            chip_select(
                "set-hdr-peak",
                &peak_opts,
                &state.form.compute_peak,
                busy,
                theme,
                cb.on_select_compute_peak.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.extraArgs"),
            Some(t(lang, "settings.hdr.extraArgs.desc").to_string().into()),
            state.mpv_extra_args_input.clone().into_any_element(),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.networkTimeout"),
            Some(
                t(lang, "settings.hdr.networkTimeout.desc")
                    .to_string()
                    .into(),
            ),
            div()
                .w(px(180.0))
                .child(state.mpv_network_timeout_input.clone())
                .into_any_element(),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.hwdec"),
            Some(t(lang, "settings.hdr.hwdec.desc").to_string().into()),
            chip_select(
                "set-hdr-hwdec",
                &hwdec_opts,
                &state.form.mpv_hwdec,
                busy,
                theme,
                cb.on_select_hwdec.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.demuxerMaxBytes"),
            None,
            chip_select(
                "set-hdr-demux-max",
                &demux_max_opts,
                &state.form.mpv_demuxer_max_bytes,
                busy,
                theme,
                cb.on_select_demuxer_max_bytes.clone(),
            ),
            theme,
        ))
        .child(field_block(
            t(lang, "settings.hdr.demuxerMaxBackBytes"),
            None,
            chip_select(
                "set-hdr-demux-back",
                &demux_back_opts,
                &state.form.mpv_demuxer_max_back_bytes,
                busy,
                theme,
                cb.on_select_demuxer_max_back_bytes.clone(),
            ),
            theme,
        ));
        page = page.child(card);
    }

    // ---- 7. sponsor（SponsorBlock） ----
    if visible.contains(&SettingsSectionId::Sponsor) {
        let on_show_seg = cb.on_toggle_sponsor_show_segments.clone();
        let mut card = section_card(
            t(lang, "settings.sponsor.title"),
            Some(t(lang, "settings.sponsor.desc").to_string().into()),
            theme,
            pad,
        )
        .child(toggle(
            "set-sponsor-show-seg",
            t(lang, "settings.sponsor.showSegments"),
            state.form.sponsor_show_segments,
            busy,
            theme,
            move |_, win, cx| on_show_seg(win, cx),
        ));

        let mut rows = div().flex().flex_col().gap_1p5();
        for (cat_idx, &cat) in SPONSOR_CATEGORIES.iter().enumerate() {
            let current_act = state
                .form
                .sponsor_actions
                .get(cat)
                .map(String::as_str)
                .unwrap_or("off");
            let mut action_btns = div().flex().items_center().gap_1();
            for (act_idx, &act) in SPONSOR_ACTIONS.iter().enumerate() {
                let active = current_act == act;
                let cat_s = cat.to_string();
                let act_s = act.to_string();
                let on_act = cb.on_select_sponsor_action.clone();
                let btn = div()
                    .id(("set-sponsor-act", cat_idx * 4 + act_idx))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .bg(if active {
                        theme.bg_highlight
                    } else {
                        theme.bg_deep
                    })
                    .text_xs()
                    .text_color(if active {
                        theme.nav_active_fg
                    } else {
                        theme.fg_dim
                    })
                    .child(t(lang, sponsor_action_label_key(act)).to_string());
                let btn = if busy {
                    btn.opacity(0.5)
                } else {
                    btn.cursor_pointer()
                        .hover(move |s| s.bg(theme.bg_hover))
                        .on_click(move |_, win, cx| on_act(cat_s.clone(), act_s.clone(), win, cx))
                };
                action_btns = action_btns.child(btn);
            }
            rows = rows.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .py_0p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.fg)
                            .child(t(lang, sponsor_category_label_key(cat)).to_string()),
                    )
                    .child(action_btns),
            );
        }
        card = card.child(rows);
        page = page.child(card);
    }

    // ---- 8. feed（フィード） ----
    if visible.contains(&SettingsSectionId::Feed) {
        let on_shorts = cb.on_toggle_feed_show_shorts.clone();
        let on_notify = cb.on_toggle_feed_notify_new.clone();
        let on_played = cb.on_toggle_feed_auto_read_played.clone();
        let card = section_card(
            t(lang, "settings.feed.title"),
            Some(t(lang, "settings.feed.desc").to_string().into()),
            theme,
            pad,
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-feed-shorts",
                    t(lang, "settings.feed.showShorts"),
                    state.form.feed_show_shorts,
                    busy,
                    theme,
                    move |_, win, cx| on_shorts(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.feed.showShorts.desc").to_string()),
                ),
        )
        .child(toggle(
            "set-feed-notify",
            t(lang, "settings.feed.notifyNew"),
            state.form.feed_notify_new,
            busy,
            theme,
            move |_, win, cx| on_notify(win, cx),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-feed-auto-read-played",
                    t(lang, "settings.feed.autoReadPlayed"),
                    state.form.feed_auto_read_played,
                    busy,
                    theme,
                    move |_, win, cx| on_played(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.feed.autoReadPlayed.desc").to_string()),
                ),
        )
        .child(field_block(
            t(lang, "settings.feed.autoReadDays"),
            Some(
                t(lang, "settings.feed.autoReadDays.desc")
                    .to_string()
                    .into(),
            ),
            div()
                .w(px(140.0))
                .child(state.feed_auto_read_days_input.clone())
                .into_any_element(),
            theme,
        ));
        page = page.child(card);
    }

    // ---- 9. categories（カテゴリ並べ替え: 即時保存） ----
    if visible.contains(&SettingsSectionId::Categories) {
        page = page.child(render_categories_section(
            &state.mgmt,
            theme,
            pad,
            lang,
            mgmt_cb.on_move_category,
        ));
    }

    // ---- 10. livewait（ライブ待機） ----
    if visible.contains(&SettingsSectionId::LiveWait) {
        let lw_opts: Vec<(String, String)> = LIVE_WAIT_ACTIONS
            .iter()
            .map(|&v| {
                (
                    v.to_string(),
                    t(lang, live_wait_action_label_key(v)).to_string(),
                )
            })
            .collect();
        let card = section_card(
            t(lang, "settings.livewait.title"),
            Some(t(lang, "settings.livewait.desc").to_string().into()),
            theme,
            pad,
        )
        .child(field_block(
            t(lang, "settings.livewait.action"),
            None,
            chip_select(
                "set-livewait-action",
                &lw_opts,
                &state.form.live_wait_action,
                busy,
                theme,
                cb.on_select_live_wait_action.clone(),
            ),
            theme,
        ));
        page = page.child(card);
    }

    // ---- 10. shortcuts（ショートカット） ----
    if visible.contains(&SettingsSectionId::Shortcuts) {
        let on_sc = cb.on_toggle_shortcuts.clone();
        let card = section_card(t(lang, "settings.shortcuts.title"), None, theme, pad)
            .child(toggle(
                "set-shortcuts-on",
                t(lang, "settings.shortcuts.enabled"),
                state.form.shortcuts_on,
                busy,
                theme,
                move |_, win, cx| on_sc(win, cx),
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "settings.shortcuts.enabled.desc").to_string()),
            );
        page = page.child(card);
    }

    // ---- 11. chatpopup（チャットポップアップ） ----
    if visible.contains(&SettingsSectionId::ChatPopup) {
        let on_author = cb.on_toggle_chat_show_author.clone();
        let on_close_end = cb.on_toggle_chat_close_on_end.clone();
        let card = section_card(
            t(lang, "settings.chatpopup.title"),
            Some(t(lang, "settings.chatpopup.desc").to_string().into()),
            theme,
            pad,
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-chat-show-author",
                    t(lang, "settings.chatpopup.showAuthor"),
                    state.form.chat_show_author,
                    busy,
                    theme,
                    move |_, win, cx| on_author(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.chatpopup.showAuthor.desc").to_string()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_4()
                .child(field_block(
                    t(lang, "settings.chatpopup.fontSize"),
                    Some(
                        t(lang, "settings.chatpopup.fontSize.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(140.0))
                        .child(state.chat_font_size_input.clone())
                        .into_any_element(),
                    theme,
                ))
                .child(field_block(
                    t(lang, "settings.chatpopup.opacity"),
                    Some(
                        t(lang, "settings.chatpopup.opacity.desc")
                            .to_string()
                            .into(),
                    ),
                    div()
                        .w(px(140.0))
                        .child(state.chat_opacity_input.clone())
                        .into_any_element(),
                    theme,
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(toggle(
                    "set-chat-close-on-end",
                    t(lang, "settings.chatpopup.closeOnEnd"),
                    state.form.chat_close_on_end,
                    busy,
                    theme,
                    move |_, win, cx| on_close_end(win, cx),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "settings.chatpopup.closeOnEnd.desc").to_string()),
                ),
        );
        page = page.child(card);
    }

    // ---- 12. ui（表示） ----
    if visible.contains(&SettingsSectionId::Ui) {
        let theme_opts = ["dark", "light", "system"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, theme_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let density_opts = ["comfortable", "compact"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, density_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let font_opts = ["meiryo_ui", "biz_udp_gothic", "system"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, font_family_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let lang_opts = ["ja", "en"]
            .iter()
            .map(|&v| (v.to_string(), t(lang, language_label_key(v)).to_string()))
            .collect::<Vec<_>>();
        let on_confirm = cb.on_toggle_confirm_unsaved.clone();

        let card = section_card(t(lang, "settings.ui.title"), None, theme, pad)
            .child(field_block(
                t(lang, "settings.ui.theme"),
                None,
                chip_select(
                    "set-ui-theme",
                    &theme_opts,
                    &state.form.ui_theme,
                    busy,
                    theme,
                    cb.on_select_ui_theme.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.density"),
                None,
                chip_select(
                    "set-ui-density",
                    &density_opts,
                    &state.form.ui_density,
                    busy,
                    theme,
                    cb.on_select_ui_density.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.fontFamily"),
                None,
                chip_select(
                    "set-ui-font-family",
                    &font_opts,
                    &state.form.ui_font_family,
                    busy,
                    theme,
                    cb.on_select_ui_font_family.clone(),
                ),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.ui.language"),
                None,
                chip_select(
                    "set-ui-language",
                    &lang_opts,
                    &state.form.ui_language,
                    busy,
                    theme,
                    cb.on_select_ui_language.clone(),
                ),
                theme,
            ))
            .child(toggle(
                "set-ui-confirm-unsaved",
                t(lang, "settings.ui.confirmUnsaved"),
                state.form.confirm_unsaved,
                busy,
                theme,
                move |_, win, cx| on_confirm(win, cx),
            ));
        page = page.child(card);
    }

    // ---- 14. blocked（ブロック中チャンネル） ----
    if visible.contains(&SettingsSectionId::Blocked) {
        page = page.child(render_blocked_section(
            &state.mgmt,
            theme,
            pad,
            lang,
            mgmt_cb.on_unblock_channel,
        ));
    }

    // ---- 15. filters（NG フィルタ） ----
    if visible.contains(&SettingsSectionId::Filters) {
        page = page.child(render_filters_section(
            &state.mgmt,
            theme,
            pad,
            lang,
            mgmt_cb.on_select_filter_target,
            mgmt_cb.on_select_filter_kind,
            mgmt_cb.on_add_filter,
            mgmt_cb.on_remove_filter.clone(),
        ));
    }

    // ---- 16. ngusers（NG ユーザー） ----
    if visible.contains(&SettingsSectionId::NgUsers) {
        page = page.child(render_ngusers_section(
            &state.mgmt,
            theme,
            pad,
            lang,
            mgmt_cb.on_add_nguser,
            mgmt_cb.on_remove_filter,
        ));
    }

    // ---- 17. deps（依存コマンド・PO Token・YouTube Data API キー） ----
    if visible.contains(&SettingsSectionId::Deps) {
        let on_toggle_po = cb.on_toggle_show_po_token.clone();
        let on_clear_po = cb.on_clear_po_token.clone();
        let on_toggle_api = cb.on_toggle_show_api_key.clone();
        let on_clear_api = cb.on_clear_api_key.clone();
        let on_test_api = cb.on_test_ytapi.clone();

        let badge_key = ytapi_status_label_key(state.ytapi_status.as_ref());
        let badge_color = match state.ytapi_status.as_ref().map(|s| s.state) {
            Some(YtApiAvailability::Active) => theme.success,
            Some(YtApiAvailability::KeyInvalid) => theme.danger,
            Some(YtApiAvailability::SharedQuota | YtApiAvailability::SearchQuota) => theme.warn,
            _ => theme.fg_muted,
        };
        let reset_ms = state.ytapi_status.as_ref().and_then(|s| match s.state {
            YtApiAvailability::SharedQuota => s.shared_reset_ms,
            YtApiAvailability::SearchQuota => s.search_reset_ms,
            _ => s.shared_reset_ms.or(s.search_reset_ms),
        });
        let reset_text = reset_ms
            .map(|ms| fmt_broadcast_datetime(ms, tz_offset_minutes))
            .filter(|s| !s.is_empty());

        let mut ytapi_status_row = div().flex().flex_wrap().items_center().gap_2().child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(theme.bg_subtle)
                .border_1()
                .border_color(badge_color)
                .text_xs()
                .text_color(badge_color)
                .child(t(lang, badge_key).to_string()),
        );
        if let Some(rt) = reset_text {
            ytapi_status_row =
                ytapi_status_row.child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "settings.deps.youtubeApiKeyResetAt",
                    &[("time", &rt)],
                )));
        }
        let test_label = if state.ytapi_testing {
            t(lang, "settings.deps.youtubeApiKeyTesting")
        } else {
            t(lang, "settings.deps.youtubeApiKeyTest")
        };
        ytapi_status_row = ytapi_status_row.child(button(
            "set-ytapi-test-btn",
            test_label,
            ButtonVariant::Default,
            busy || state.ytapi_testing || state.form.youtube_api_key.trim().is_empty(),
            theme,
            move |_, win, cx| on_test_api(win, cx),
        ));

        let mut card = section_card(t(lang, "settings.deps.title"), None, theme, pad)
            .child(field_block(
                t(lang, "settings.deps.ytdlpPath"),
                Some(t(lang, "settings.deps.ytdlpPath.desc").to_string().into()),
                state.ytdlp_path_input.clone().into_any_element(),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.deps.poToken"),
                Some(t(lang, "settings.deps.poToken.desc").to_string().into()),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(state.po_token_input.clone()))
                    .child(button(
                        "set-po-toggle-vis",
                        if state.show_po_token {
                            t(lang, "settings.deps.youtubeApiKeyHide")
                        } else {
                            t(lang, "settings.deps.youtubeApiKeyShow")
                        },
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, win, cx| on_toggle_po(win, cx),
                    ))
                    .child(button(
                        "set-po-clear",
                        t(lang, "settings.deps.clear"),
                        ButtonVariant::Default,
                        busy || state.form.po_token.is_empty(),
                        theme,
                        move |_, win, cx| on_clear_po(win, cx),
                    ))
                    .into_any_element(),
                theme,
            ))
            .child(field_block(
                t(lang, "settings.deps.youtubeApiKey"),
                Some(
                    t(lang, "settings.deps.youtubeApiKeyDesc")
                        .to_string()
                        .into(),
                ),
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(state.youtube_api_key_input.clone()),
                            )
                            .child(button(
                                "set-ytapi-toggle-vis",
                                if state.show_api_key {
                                    t(lang, "settings.deps.youtubeApiKeyHide")
                                } else {
                                    t(lang, "settings.deps.youtubeApiKeyShow")
                                },
                                ButtonVariant::Default,
                                false,
                                theme,
                                move |_, win, cx| on_toggle_api(win, cx),
                            ))
                            .child(button(
                                "set-ytapi-clear",
                                t(lang, "settings.deps.clear"),
                                ButtonVariant::Default,
                                busy || state.form.youtube_api_key.is_empty(),
                                theme,
                                move |_, win, cx| on_clear_api(win, cx),
                            )),
                    )
                    .child(ytapi_status_row)
                    .into_any_element(),
                theme,
            ));

        if let Some((tested_key, res)) = &state.ytapi_test_result {
            if should_show_ytapi_test_result(tested_key, &state.form.youtube_api_key) {
                let (msg, color) = if res.ok {
                    (
                        t(lang, "settings.deps.youtubeApiKeyTestOk").to_string(),
                        theme.success,
                    )
                } else {
                    let reason = res.reason.as_deref().unwrap_or("unknown");
                    (
                        t_fmt(
                            lang,
                            "settings.deps.youtubeApiKeyTestFailed",
                            &[("reason", reason)],
                        ),
                        theme.danger,
                    )
                };
                card = card.child(div().text_xs().text_color(color).child(msg));
            }
        }

        page = page.child(card);
    }

    // ---- 14. diag（依存診断） ----
    if visible.contains(&SettingsSectionId::Diag) {
        let on_refresh_deps = cb.on_refresh_deps.clone();
        let mut list = div().flex().flex_col().gap_1p5();
        if deps_loading && deps_list.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "deps.loading").to_string()),
            );
        } else {
            for dep in deps_list {
                let (status_text, status_color) = if dep.detected {
                    (t(lang, "deps.ok"), theme.success)
                } else {
                    (t(lang, "deps.missing"), theme.danger)
                };
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .py_1()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .text_xs()
                        .child(
                            div()
                                .w(px(72.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.fg)
                                .child(dep.name.clone()),
                        )
                        .child(
                            div()
                                .w(px(72.0))
                                .text_color(status_color)
                                .child(status_text.to_string()),
                        )
                        .child(
                            div()
                                .w(px(150.0))
                                .text_color(theme.fg_muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(dep.version.clone().unwrap_or_else(|| "—".to_string())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(theme.fg_muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(dep.path.clone().unwrap_or_else(|| "—".to_string())),
                        ),
                );
            }
        }
        let refresh_label = if deps_loading {
            t(lang, "deps.loading")
        } else {
            t(lang, "deps.recheck")
        };
        let card = section_card(t(lang, "settings.diag.title"), None, theme, pad)
            .child(list)
            .child(div().pt_1().child(button(
                "set-deps-refresh",
                refresh_label,
                ButtonVariant::Default,
                deps_loading,
                theme,
                move |_, win, cx| on_refresh_deps(win, cx),
            )));
        page = page.child(card);
    }

    // ---- 19. ops（データ入出力・診断 zip・DB 保守） ----
    if visible.contains(&SettingsSectionId::Ops) {
        page = page.child(render_ops_section(
            &state.mgmt,
            state.saving,
            theme,
            pad,
            lang,
            mgmt_cb.on_ops_export,
            mgmt_cb.on_ops_import,
            mgmt_cb.on_ops_diag,
            mgmt_cb.on_ops_vacuum,
            mgmt_cb.on_ops_cleanup,
        ));
    }

    // ---- 20. notices（通知履歴） ----
    if visible.contains(&SettingsSectionId::Notices) {
        page = page.child(render_notices_section(
            notice_history,
            tz_offset_minutes,
            theme,
            pad,
            lang,
            mgmt_cb.on_clear_notices,
        ));
    }

    // ---- 21. update（アプリの更新） ----
    if visible.contains(&SettingsSectionId::Update) {
        let on_check_update = cb.on_check_update.clone();
        let update_label = if update_checking {
            t(lang, "settings.update.checking")
        } else {
            t(lang, "settings.update.check")
        };
        let card = section_card(
            t(lang, "settings.update.title"),
            Some(t(lang, "settings.update.desc").to_string().into()),
            theme,
            pad,
        )
        .child(div().pt_1().child(button(
            "set-update-check",
            update_label,
            ButtonVariant::Default,
            update_checking || update_installing,
            theme,
            move |_, win, cx| on_check_update(win, cx),
        )));
        page = page.child(card);
    }

    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(metrics.row_gap))
        .child(header)
        .child(page)
        .into_any_element()
}

/// 未保存離脱確認モーダルを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_unsaved_leave_modal(
    focus_handle: &FocusHandle,
    changes: &[SettingsChangeItem],
    saving: bool,
    theme: Theme,
    lang: Language,
    on_cancel: UnitCb,
    on_discard: UnitCb,
    on_save_and_leave: UnitCb,
) -> AnyElement {
    let count_str = changes.len().to_string();
    let mut summary = div()
        .id("unsaved-leave-summary")
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(180.0))
        .overflow_y_scroll();
    for item in changes {
        summary = summary.child(div().text_xs().text_color(theme.fg).child(format!(
            "[{}] {}: {} → {}",
            item.section_label, item.field_label, item.before_text, item.after_text
        )));
    }

    let on_cancel_btn = on_cancel.clone();
    let on_cancel_dismiss = on_cancel.clone();
    let on_cancel_close = on_cancel;

    let body = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.unsavedDialog.body").to_string()),
        )
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.fg)
                .child(t_fmt(
                    lang,
                    "settings.changes.count",
                    &[("count", &count_str)],
                )),
        )
        .child(summary)
        .child(
            div()
                .flex()
                .flex_wrap()
                .justify_end()
                .gap_2()
                .pt_2()
                .child(button(
                    "unsaved-leave-cancel",
                    t(lang, "settings.unsavedDialog.cancel"),
                    ButtonVariant::Default,
                    saving,
                    theme,
                    move |_, win, cx| on_cancel_btn(win, cx),
                ))
                .child(button(
                    "unsaved-leave-discard",
                    t(lang, "settings.unsavedDialog.discard"),
                    ButtonVariant::Danger,
                    saving,
                    theme,
                    move |_, win, cx| on_discard(win, cx),
                ))
                .child(button(
                    "unsaved-leave-save",
                    if saving {
                        t(lang, "settings.saving")
                    } else {
                        t(lang, "settings.unsavedDialog.save")
                    },
                    ButtonVariant::Primary,
                    saving,
                    theme,
                    move |_, win, cx| on_save_and_leave(win, cx),
                )),
        )
        .into_any_element();

    modal_overlay_closable(
        focus_handle,
        t(lang, "settings.unsavedDialog.title"),
        t(lang, "common.close"),
        !saving,
        body,
        theme,
        move |_: &DismissModal, win, cx| on_cancel_dismiss(win, cx),
        move |_, win, cx| on_cancel_close(win, cx),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// TIR-01: `SettingsTextInputSlot::ALL` に重複がなく全 16 バリアントを網羅していることを検証する。
    #[test]
    fn tir_01_settings_text_input_slot_all_is_unique_and_exhaustive() {
        let unique: HashSet<SettingsTextInputSlot> =
            SettingsTextInputSlot::ALL.into_iter().collect();
        assert_eq!(unique.len(), SettingsTextInputSlot::ALL.len());
        assert_eq!(SettingsTextInputSlot::ALL.len(), 16);

        // 網羅的 match により新規バリアント追加時の ALL 漏れを検出する
        for slot in SettingsTextInputSlot::ALL {
            let covered = match slot {
                SettingsTextInputSlot::Filter
                | SettingsTextInputSlot::CustomFormat
                | SettingsTextInputSlot::WheelDelta
                | SettingsTextInputSlot::InitialSpeed
                | SettingsTextInputSlot::InitialVolume
                | SettingsTextInputSlot::PipGeometry
                | SettingsTextInputSlot::MpvExtraArgs
                | SettingsTextInputSlot::MpvNetworkTimeout
                | SettingsTextInputSlot::FeedAutoReadDays
                | SettingsTextInputSlot::ChatFontSize
                | SettingsTextInputSlot::ChatOpacity
                | SettingsTextInputSlot::YtDlpPath
                | SettingsTextInputSlot::PoToken
                | SettingsTextInputSlot::YoutubeApiKey
                | SettingsTextInputSlot::MgmtFilterPattern
                | SettingsTextInputSlot::MgmtNgUserPattern => true,
            };
            assert!(covered);
        }
    }
}
