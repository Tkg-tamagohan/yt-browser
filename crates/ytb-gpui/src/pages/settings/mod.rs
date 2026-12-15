//! `/settings` 設定画面（骨格・節検索・未保存変更バー・離脱確認モーダル・設定フォーム 14 節＋管理・運用 6 節）。
//!
//! 3 層一方向依存を維持するため、`shell` へ逆参照せず全操作をコールバック経由で受け取る。

mod sections_feed_and_deps;
mod sections_playback;
mod sections_shortcuts_and_data;

use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, IntoElement, ScrollHandle, SharedString, Window,
};
use ytb_core::model::{DepStatus, MonitorInfo, YtApiStatus, YtApiTestOutcome};

use crate::components::button::{button, ButtonVariant};
use crate::components::scrollbar::{
    attach_middle_autoscroll, wrap_scroll_flex1, AutoScrollBind, ScrollbarSource, ScrollbarState,
};
use crate::components::text_input::TextInput;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::async_guard::RequestGeneration;
use crate::logic::settings::{
    can_edit_or_save_settings, default_settings_form_state, diff_settings_form_state,
    filter_section_ids_with_category, is_settings_custom_quality_input_visible,
    is_settings_section_input_visible, settings_use_sidebar_layout,
    should_show_search_all_categories_action, SettingsCategory, SettingsChangeItem,
    SettingsFormState, SettingsSectionId, CUSTOM_QUALITY, DEFAULT_PIP_GEOMETRY,
    SETTINGS_SIDEBAR_WIDTH_PX,
};
use crate::logic::settings_mgmt::NoticeHistoryStore;
use crate::pages::settings_mgmt::{SettingsMgmtCallbacks, SettingsMgmtState};
use crate::theme::{Density, Theme};

pub use sections_shortcuts_and_data::render_unsaved_leave_modal;

/// `/settings` ページが保持する全 16 個の `TextInput` スロット列挙と固定長テーブル `ALL` を単一リストから同時生成する。
///
/// 列挙バリアント追加時に `ALL` 配列への登録漏れが構文上起こらないことを保証し、
/// あわせて [`SettingsPageState::text_input`]・[`SettingsPageState::is_text_input_visible`] の
/// 網羅的 `match` によりフォーカス検査・IME 未確定文字列クリア・テーマ同期の登録漏れをコンパイル時に防ぐ。
macro_rules! define_settings_text_input_slots {
    ($count:literal; $($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum SettingsTextInputSlot {
            $($variant,)+
        }

        impl SettingsTextInputSlot {
            /// `/settings` 内の全 `TextInput` スロットの単一列挙テーブル。
            pub const ALL: [Self; $count] = [$(Self::$variant),+];
        }
    };
}

define_settings_text_input_slots!(
    16;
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
);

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
    pub active_category: Option<SettingsCategory>,
    pub diff_expanded: bool,
    pub sections_scroll_handle: ScrollHandle,
    pub sections_scrollbar: Entity<ScrollbarState>,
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
            active_category: None,
            diff_expanded: false,
            sections_scroll_handle: ScrollHandle::new(),
            sections_scrollbar: cx.new(|_| ScrollbarState::new()),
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

    /// 全 16 個の `TextInput` への参照一覧（購読登録・テーマ同期用）。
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

    /// 全 16 入力欄へテーマを反映する。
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
pub type CategoryCb = Rc<dyn Fn(Option<SettingsCategory>, &mut Window, &mut App)>;

/// `/settings` 画面のユーザー操作コールバック束。
pub struct SettingsCallbacks {
    pub on_clear_filter: UnitCb,
    pub on_select_category: CategoryCb,
    pub on_toggle_diff_expanded: UnitCb,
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
    pub sections_autoscroll: Option<AutoScrollBind>,
}

/// 折返し可能なチップ型選択肢グループ。
#[allow(clippy::too_many_arguments)]
pub(super) fn chip_select(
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
                theme.bg_selected
            } else {
                theme.bg_deep
            })
            .text_xs()
            .text_color(if active {
                theme.accent_bright
            } else if disabled {
                theme.fg_muted
            } else {
                theme.fg_dim
            })
            .child(SharedString::from(label.clone()));

        let el = if disabled {
            el.opacity(0.5)
        } else {
            el.hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |_, win, cx| cb(v.clone(), win, cx))
        };
        row = row.child(el);
    }
    row.into_any_element()
}

pub(super) fn section_card(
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

pub(super) fn field_block(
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

/// セクション別描画関数へ共有する読み取り専用コンテキスト。
pub(super) struct SettingsSectionRenderCtx<'a> {
    pub state: &'a SettingsPageState,
    pub visible: &'a BTreeSet<SettingsSectionId>,
    pub deps_list: &'a [DepStatus],
    pub deps_loading: bool,
    pub notice_history: &'a NoticeHistoryStore,
    pub tz_offset_minutes: i32,
    pub update_checking: bool,
    pub update_installing: bool,
    pub busy: bool,
    pub pad: f32,
    pub theme: Theme,
    pub lang: Language,
    pub cb: &'a SettingsCallbacks,
    pub mgmt_cb: &'a SettingsMgmtCallbacks,
}

fn render_category_nav_item(
    id: (&'static str, usize),
    label: &'static str,
    category: Option<SettingsCategory>,
    selected: bool,
    is_sidebar: bool,
    theme: Theme,
    on_select: CategoryCb,
) -> AnyElement {
    let bg = if selected {
        theme.bg_selected
    } else if is_sidebar {
        theme.bg_panel
    } else {
        theme.bg_deep
    };
    let border_color = if selected { theme.accent } else { theme.border };
    let text_color = if selected {
        theme.accent_bright
    } else {
        theme.fg_dim
    };
    let mut item = div()
        .id(id)
        .rounded_md()
        .border_1()
        .border_color(border_color)
        .bg(bg)
        .text_xs()
        .text_color(text_color)
        .hover(move |s| s.bg(theme.bg_hover))
        .active(move |s| s.bg(theme.bg_active))
        .on_click(move |_, win, cx| on_select(category, win, cx));
    if selected {
        item = item.font_weight(gpui::FontWeight::SEMIBOLD);
    }
    if is_sidebar {
        item.w_full()
            .px_2p5()
            .py_1p5()
            .child(div().min_w_0().truncate().child(label.to_string()))
            .into_any_element()
    } else {
        item.px_2p5()
            .py_1()
            .child(label.to_string())
            .into_any_element()
    }
}

fn render_category_sidebar(
    active_category: Option<SettingsCategory>,
    theme: Theme,
    lang: Language,
    on_select: CategoryCb,
) -> AnyElement {
    let mut sidebar = div()
        .id("settings-category-sidebar")
        .w(px(SETTINGS_SIDEBAR_WIDTH_PX))
        .flex_shrink_0()
        .min_h_0()
        .overflow_y_scroll()
        .pr_1()
        .flex()
        .flex_col()
        .gap_1()
        .child(render_category_nav_item(
            ("settings-cat-sidebar", 0),
            t(lang, "settings.category.all"),
            None,
            active_category.is_none(),
            true,
            theme,
            on_select.clone(),
        ));
    for (idx, cat) in SettingsCategory::ALL.into_iter().enumerate() {
        sidebar = sidebar.child(render_category_nav_item(
            ("settings-cat-sidebar", idx + 1),
            t(lang, cat.label_key()),
            Some(cat),
            active_category == Some(cat),
            true,
            theme,
            on_select.clone(),
        ));
    }
    sidebar.into_any_element()
}

fn render_category_pills(
    active_category: Option<SettingsCategory>,
    theme: Theme,
    lang: Language,
    on_select: CategoryCb,
) -> AnyElement {
    let mut pills =
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(render_category_nav_item(
                ("settings-cat-pill", 0),
                t(lang, "settings.category.all"),
                None,
                active_category.is_none(),
                false,
                theme,
                on_select.clone(),
            ));
    for (idx, cat) in SettingsCategory::ALL.into_iter().enumerate() {
        pills = pills.child(render_category_nav_item(
            ("settings-cat-pill", idx + 1),
            t(lang, cat.label_key()),
            Some(cat),
            active_category == Some(cat),
            false,
            theme,
            on_select.clone(),
        ));
    }
    pills.into_any_element()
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
    viewport_width: f32,
    queue_open: bool,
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
    let visible =
        filter_section_ids_with_category(state.active_category, &state.filter_query, lang);
    let use_sidebar = settings_use_sidebar_layout(viewport_width, queue_open);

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

    if !use_sidebar {
        header = header.child(render_category_pills(
            state.active_category,
            theme,
            lang,
            cb.on_select_category.clone(),
        ));
    }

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

    // ---- 固定 1 行高 未保存変更バー ----
    let bar_active = has_changes || has_pending_apply;
    let diff_open = has_changes && state.diff_expanded;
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
    let on_toggle_diff_expanded = cb.on_toggle_diff_expanded.clone();
    let on_save = cb.on_save.clone();
    let on_reset = cb.on_reset.clone();

    let mut unsaved_bar = div()
        .px_3()
        .py_1p5()
        .min_h(px(40.0))
        .rounded_md()
        .bg(if bar_active {
            theme.bg_selected
        } else {
            theme.bg_panel
        })
        .border_1()
        .border_color(if bar_active {
            theme.accent
        } else {
            theme.border
        })
        .flex()
        .flex_col()
        .justify_center()
        .gap_1p5()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if bar_active {
                            theme.fg_strong
                        } else {
                            theme.fg_muted
                        })
                        .child(changes_heading),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .max_w_full()
                        .child(button(
                            "settings-diff-toggle-btn",
                            if diff_open {
                                t(lang, "settings.changes.hideDiff")
                            } else {
                                t(lang, "settings.changes.showDiff")
                            },
                            if diff_open {
                                ButtonVariant::Selected
                            } else {
                                ButtonVariant::Ghost
                            },
                            !has_changes,
                            theme,
                            move |_, win, cx| on_toggle_diff_expanded(win, cx),
                        ))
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

    if diff_open {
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
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&state.sections_scroll_handle)
        // 右端スクロールバーの 10px ヒット帯と設定ボタンの物理干渉を避ける
        .pr_3()
        .flex()
        .flex_col()
        .gap(px(metrics.row_gap + 6.0))
        .pb_6();

    // ---- 検索 0 件時 ----
    if visible.is_empty() {
        let mut empty_card = div()
            .p(px(pad))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "settings.filter.noMatch").to_string()),
            );
        if should_show_search_all_categories_action(
            state.active_category,
            &state.filter_query,
            visible.len(),
        ) {
            let on_select_all = cb.on_select_category.clone();
            empty_card = empty_card.child(button(
                "settings-filter-search-all",
                t(lang, "settings.filter.searchAll"),
                ButtonVariant::Default,
                false,
                theme,
                move |_, win, cx| on_select_all(None, win, cx),
            ));
        }
        page = page.child(empty_card);
    } else {
        let ctx = SettingsSectionRenderCtx {
            state,
            visible: &visible,
            deps_list,
            deps_loading,
            notice_history,
            tz_offset_minutes,
            update_checking,
            update_installing,
            busy,
            pad,
            theme,
            lang,
            cb: &cb,
            mgmt_cb: &mgmt_cb,
        };
        let mut cards: Vec<AnyElement> = Vec::new();
        sections_playback::push_playback_sections(&ctx, &mut cards);
        sections_feed_and_deps::push_feed_sections(&ctx, &mut cards);
        sections_shortcuts_and_data::push_shortcuts_section(&ctx, &mut cards);
        sections_playback::push_ui_and_chat_sections(&ctx, &mut cards);
        sections_shortcuts_and_data::push_management_sections(&ctx, &mut cards);
        sections_feed_and_deps::push_deps_and_diag_sections(&ctx, &mut cards);
        sections_shortcuts_and_data::push_ops_notices_update_sections(&ctx, &mut cards);
        page = page.children(cards);
    }

    let page_source = ScrollbarSource::Scroll(state.sections_scroll_handle.clone());
    let page_wrapped = wrap_scroll_flex1(
        page,
        "settings-sections-scrollbar",
        page_source.clone(),
        state.sections_scrollbar.clone(),
        theme,
    );
    let page_wrapped = if let Some(bind) = cb.sections_autoscroll {
        attach_middle_autoscroll(page_wrapped, page_source, bind)
    } else {
        page_wrapped
    };

    let content: AnyElement = if use_sidebar {
        let sidebar = render_category_sidebar(
            state.active_category,
            theme,
            lang,
            cb.on_select_category.clone(),
        );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .gap(px(metrics.row_gap))
            .child(sidebar)
            .child(page_wrapped)
            .into_any_element()
    } else {
        page_wrapped.into_any_element()
    };

    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(metrics.row_gap))
        .child(header)
        .child(content)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// TIR-01: マクロ生成された `SettingsTextInputSlot::ALL` に重複がなく全 16 バリアントを網羅していることを検証する。
    #[test]
    fn tir_01_settings_text_input_slot_all_is_unique_and_exhaustive() {
        let unique: HashSet<SettingsTextInputSlot> =
            SettingsTextInputSlot::ALL.into_iter().collect();
        assert_eq!(unique.len(), SettingsTextInputSlot::ALL.len());
        assert_eq!(SettingsTextInputSlot::ALL.len(), 16);
    }
}
