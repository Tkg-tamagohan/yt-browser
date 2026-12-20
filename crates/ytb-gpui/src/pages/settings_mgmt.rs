//! `/settings` 管理・運用 6 節（カテゴリ・ブロック・NG フィルタ・NG ユーザー・運用・通知履歴）と
//! 運用確認モーダルの UI 状態・描画モジュール（Phase 4-8b）。
//!
//! 3 層一方向依存を維持するため、`shell` や兄弟ページへ逆参照せず全操作をコールバック経由で受け取る。

use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, FocusHandle, IntoElement, SharedString, Window,
};
use ytb_core::model::{BlockedChannel, Category, Filter};

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{
    modal_overlay_closable, DismissModal, ModalAction, ModalFocusIndexCb,
};
use crate::components::text_input::TextInput;
use crate::i18n::{t, t_fmt, Language};
use crate::logic::async_guard::{InFlightTracker, RequestGeneration};
use crate::logic::settings_mgmt::{
    can_start_settings_ops, filter_kind_label, filter_target_label, fmt_bytes, format_notice_at,
    ng_author_rows, CategoryReorderState, NoticeHistoryStore, OpsConfirmAction, FILTER_KINDS,
    FILTER_TARGETS, NOTICE_HISTORY_MAX,
};
use crate::theme::Theme;

pub type MgmtUnitCb = Rc<dyn Fn(&mut Window, &mut App)>;
pub type MgmtStrCb = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type MgmtPairStrCb = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
pub type MgmtMoveCatCb = Rc<dyn Fn(usize, isize, &mut Window, &mut App)>;
pub type MgmtFilterRemoveCb = Rc<dyn Fn(i64, bool, &mut Window, &mut App)>;

/// `/settings` 管理・運用 6 節が所有する状態と専用 `TextInput` 2 個。
pub struct SettingsMgmtState {
    // ---- categories ----
    pub categories: Vec<Category>,
    pub categories_req: RequestGeneration,
    pub category_reorder: CategoryReorderState,

    // ---- blocked ----
    pub blocked: Vec<BlockedChannel>,
    pub blocked_req: RequestGeneration,
    pub unblocking_ids: InFlightTracker<String>,

    // ---- filters & ngusers（共有バックエンド一覧で常に同期） ----
    pub filters: Vec<Filter>,
    pub filters_req: RequestGeneration,
    pub filter_target: String,
    pub filter_kind: String,
    pub filter_pattern: String,
    pub filter_pattern_input: Entity<TextInput>,
    pub filter_adding: InFlightTracker<()>,
    pub nguser_pattern: String,
    pub nguser_pattern_input: Entity<TextInput>,
    pub nguser_adding: InFlightTracker<()>,
    pub filter_removing_ids: InFlightTracker<i64>,

    // ---- ops ----
    pub db_bytes: Option<u64>,
    pub db_size_req: RequestGeneration,
    pub thumb_cache_bytes: Option<u64>,
    pub thumb_cache_size_req: RequestGeneration,
    pub ops_dialog_open: bool,
    pub ops_busy: InFlightTracker<()>,
    pub import_gen: RequestGeneration,
}

impl SettingsMgmtState {
    pub fn new(theme: Theme, lang: Language, cx: &mut App) -> Self {
        let filter_pattern_input = cx.new(|cx| {
            TextInput::new(
                cx,
                t(lang, "settings.filters.pattern.placeholder").to_string(),
                theme,
            )
        });
        let nguser_pattern_input = cx.new(|cx| {
            TextInput::new(
                cx,
                t(lang, "settings.ngusers.placeholder").to_string(),
                theme,
            )
        });
        Self {
            categories: Vec::new(),
            categories_req: RequestGeneration::new(),
            category_reorder: CategoryReorderState::default(),
            blocked: Vec::new(),
            blocked_req: RequestGeneration::new(),
            unblocking_ids: InFlightTracker::new(),
            filters: Vec::new(),
            filters_req: RequestGeneration::new(),
            filter_target: "chat_text".to_string(),
            filter_kind: "literal".to_string(),
            filter_pattern: String::new(),
            filter_pattern_input,
            filter_adding: InFlightTracker::new(),
            nguser_pattern: String::new(),
            nguser_pattern_input,
            nguser_adding: InFlightTracker::new(),
            filter_removing_ids: InFlightTracker::new(),
            db_bytes: None,
            db_size_req: RequestGeneration::new(),
            thumb_cache_bytes: None,
            thumb_cache_size_req: RequestGeneration::new(),
            ops_dialog_open: false,
            ops_busy: InFlightTracker::new(),
            import_gen: RequestGeneration::new(),
        }
    }

    /// 言語変更時に管理節の `TextInput` プレースホルダを更新する。
    pub fn sync_placeholders(&self, lang: Language, cx: &mut App) {
        let filter_ph = t(lang, "settings.filters.pattern.placeholder").to_string();
        self.filter_pattern_input
            .update(cx, |i, cx| i.set_placeholder(filter_ph, cx));
        let nguser_ph = t(lang, "settings.ngusers.placeholder").to_string();
        self.nguser_pattern_input
            .update(cx, |i, cx| i.set_placeholder(nguser_ph, cx));
    }
}

/// 管理・運用 6 節のユーザー操作コールバック束。
pub struct SettingsMgmtCallbacks {
    pub on_move_category: MgmtMoveCatCb,
    pub on_unblock_channel: MgmtPairStrCb,
    pub on_select_filter_target: MgmtStrCb,
    pub on_select_filter_kind: MgmtStrCb,
    pub on_add_filter: MgmtUnitCb,
    pub on_add_nguser: MgmtUnitCb,
    pub on_remove_filter: MgmtFilterRemoveCb,
    pub on_ops_export: MgmtUnitCb,
    pub on_ops_import: MgmtUnitCb,
    pub on_ops_diag: MgmtUnitCb,
    pub on_ops_vacuum: MgmtUnitCb,
    pub on_ops_cleanup: MgmtUnitCb,
    pub on_ops_clear_thumb_cache: MgmtUnitCb,
    pub on_clear_notices: MgmtUnitCb,
}

fn mgmt_card(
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

fn mgmt_chip_select(
    id_prefix: &'static str,
    options: &[(String, String)],
    selected: &str,
    disabled: bool,
    theme: Theme,
    on_select: MgmtStrCb,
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

/// `categories` 節（カテゴリ並べ替え: 上下ボタン即時保存）。
pub fn render_categories_section(
    state: &SettingsMgmtState,
    mgmt_busy: bool,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_move: MgmtMoveCatCb,
) -> AnyElement {
    let mut card = mgmt_card(
        t(lang, "settings.categories.title"),
        Some(t(lang, "settings.categories.desc").to_string().into()),
        theme,
        pad,
    );

    if state.categories.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.categories.empty").to_string()),
        );
    } else {
        let len = state.categories.len();
        let mut list = div().flex().flex_col();
        for (idx, cat) in state.categories.iter().enumerate() {
            let on_up = on_move.clone();
            let on_down = on_move.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(cat.name.clone()),
                    )
                    .child(button(
                        ("set-cat-up", idx),
                        t(lang, "settings.categories.moveUp"),
                        ButtonVariant::Default,
                        mgmt_busy || idx == 0,
                        theme,
                        move |_, win, cx| on_up(idx, -1, win, cx),
                    ))
                    .child(button(
                        ("set-cat-down", idx),
                        t(lang, "settings.categories.moveDown"),
                        ButtonVariant::Default,
                        mgmt_busy || idx + 1 >= len,
                        theme,
                        move |_, win, cx| on_down(idx, 1, win, cx),
                    )),
            );
        }
        card = card.child(list);
    }

    card.into_any_element()
}

/// `blocked` 節（ブロック中チャンネル一覧と解除）。
pub fn render_blocked_section(
    state: &SettingsMgmtState,
    mgmt_busy: bool,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_unblock: MgmtPairStrCb,
) -> AnyElement {
    let mut card = mgmt_card(
        t(lang, "blocked.title"),
        Some(t(lang, "blocked.desc").to_string().into()),
        theme,
        pad,
    );

    if state.blocked.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "blocked.empty").to_string()),
        );
    } else {
        let mut list = div().flex().flex_col();
        for (idx, b) in state.blocked.iter().enumerate() {
            let in_flight = state.unblocking_ids.contains(&b.channel_id);
            let cid = b.channel_id.clone();
            let title = b.title.clone();
            let cb = on_unblock.clone();
            let label = if b.title.trim().is_empty() {
                b.channel_id.clone()
            } else {
                format!("{} ({})", b.title, b.channel_id)
            };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .child(button(
                        ("set-blocked-unblock", idx),
                        t(lang, "blocked.unblock"),
                        ButtonVariant::Default,
                        mgmt_busy || in_flight,
                        theme,
                        move |_, win, cx| cb(cid.clone(), title.clone(), win, cx),
                    )),
            );
        }
        card = card.child(list);
    }

    card.into_any_element()
}

/// `filters` 節（NG フィルタ登録・一覧・削除）。
#[allow(clippy::too_many_arguments)]
pub fn render_filters_section(
    state: &SettingsMgmtState,
    mgmt_busy: bool,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_select_target: MgmtStrCb,
    on_select_kind: MgmtStrCb,
    on_add: MgmtUnitCb,
    on_remove: MgmtFilterRemoveCb,
) -> AnyElement {
    let target_opts: Vec<(String, String)> = FILTER_TARGETS
        .iter()
        .map(|&v| (v.to_string(), filter_target_label(lang, v)))
        .collect();
    let kind_opts: Vec<(String, String)> = FILTER_KINDS
        .iter()
        .map(|&v| (v.to_string(), filter_kind_label(lang, v)))
        .collect();

    let filter_adding = state.filter_adding.is_active();
    let controls_disabled = filter_adding || mgmt_busy;
    let add_disabled = controls_disabled || state.filter_pattern.trim().is_empty();
    let on_add_btn = on_add;

    let mut card = mgmt_card(
        t(lang, "settings.filters.title"),
        Some(t(lang, "settings.filters.desc").to_string().into()),
        theme,
        pad,
    )
    .child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg)
                    .child(t(lang, "settings.filters.target").to_string()),
            )
            .child(mgmt_chip_select(
                "set-filter-target",
                &target_opts,
                &state.filter_target,
                controls_disabled,
                theme,
                on_select_target,
            )),
    )
    .child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg)
                    .child(t(lang, "settings.filters.kind").to_string()),
            )
            .child(mgmt_chip_select(
                "set-filter-kind",
                &kind_opts,
                &state.filter_kind,
                controls_disabled,
                theme,
                on_select_kind,
            )),
    )
    .child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(state.filter_pattern_input.clone()),
            )
            .child(button(
                "set-filter-add",
                t(lang, "settings.filters.add"),
                ButtonVariant::Primary,
                add_disabled,
                theme,
                move |_, win, cx| on_add_btn(win, cx),
            )),
    );

    if state.filters.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.filters.empty").to_string()),
        );
    } else {
        let mut list = div().flex().flex_col();
        for (idx, f) in state.filters.iter().enumerate() {
            let removing = state.filter_removing_ids.contains(&f.id);
            let fid = f.id;
            let cb = on_remove.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .px_1p5()
                            .py(px(2.0))
                            .rounded_sm()
                            .bg(theme.bg_deep)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.fg_dim)
                            .child(filter_target_label(lang, &f.target)),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(2.0))
                            .rounded_sm()
                            .bg(theme.bg_deep)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(filter_kind_label(lang, &f.kind)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(f.pattern.clone()),
                    )
                    .child(button(
                        ("set-filter-rm", idx),
                        t(lang, "settings.filters.remove"),
                        ButtonVariant::Default,
                        mgmt_busy || removing,
                        theme,
                        move |_, win, cx| cb(fid, false, win, cx),
                    )),
            );
        }
        card = card.child(list);
    }

    card.into_any_element()
}

/// `ngusers` 節（`chat_author` の `literal` / `regex` 専用管理、`highlight` 除外）。
pub fn render_ngusers_section(
    state: &SettingsMgmtState,
    mgmt_busy: bool,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_add: MgmtUnitCb,
    on_remove: MgmtFilterRemoveCb,
) -> AnyElement {
    let rows = ng_author_rows(&state.filters);
    let add_disabled =
        mgmt_busy || state.nguser_adding.is_active() || state.nguser_pattern.trim().is_empty();

    let mut card = mgmt_card(
        t(lang, "settings.ngusers.title"),
        Some(t(lang, "settings.ngusers.desc").to_string().into()),
        theme,
        pad,
    )
    .child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(state.nguser_pattern_input.clone()),
            )
            .child(button(
                "set-nguser-add",
                t(lang, "settings.ngusers.add"),
                ButtonVariant::Primary,
                add_disabled,
                theme,
                move |_, win, cx| on_add(win, cx),
            )),
    );

    if rows.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.ngusers.empty").to_string()),
        );
    } else {
        let mut list = div().flex().flex_col();
        for (idx, f) in rows.iter().enumerate() {
            let removing = state.filter_removing_ids.contains(&f.id);
            let fid = f.id;
            let cb = on_remove.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(f.pattern.clone()),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(2.0))
                            .rounded_sm()
                            .bg(theme.bg_deep)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.fg_muted)
                            .child(filter_kind_label(lang, &f.kind)),
                    )
                    .child(button(
                        ("set-nguser-rm", idx),
                        t(lang, "settings.ngusers.remove"),
                        ButtonVariant::Default,
                        mgmt_busy || removing,
                        theme,
                        move |_, win, cx| cb(fid, true, win, cx),
                    )),
            );
        }
        card = card.child(list);
    }

    card.into_any_element()
}

fn ops_row(
    label: impl Into<SharedString>,
    desc: impl Into<SharedString>,
    extra_note: Option<SharedString>,
    right: AnyElement,
    theme: Theme,
) -> AnyElement {
    let mut left = div()
        .flex_1()
        .min_w(px(140.0))
        .max_w_full()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(div().text_xs().text_color(theme.fg).child(label.into()))
        .child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(desc.into()),
        );
    if let Some(note) = extra_note {
        left = left.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(note),
        );
    }
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_3()
        .py_1p5()
        .border_t_1()
        .border_color(theme.border_row)
        .child(left)
        .child(div().flex_shrink_0().child(right))
        .into_any_element()
}

/// `ops` 節（データ入出力・診断 zip・DB サイズ・VACUUM・孤児行整理）。
#[allow(clippy::too_many_arguments)]
pub fn render_ops_section(
    state: &SettingsMgmtState,
    settings_saving: bool,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_export: MgmtUnitCb,
    on_import: MgmtUnitCb,
    on_diag: MgmtUnitCb,
    on_vacuum: MgmtUnitCb,
    on_cleanup: MgmtUnitCb,
    on_clear_thumb_cache: MgmtUnitCb,
) -> AnyElement {
    let ops_busy = state.ops_busy.is_active();
    let busy = !can_start_settings_ops(ops_busy, state.ops_dialog_open, settings_saving);
    let size_text = state
        .db_bytes
        .map(fmt_bytes)
        .unwrap_or_else(|| "-".to_string());
    let thumb_cache_size_text = state
        .thumb_cache_bytes
        .map(fmt_bytes)
        .unwrap_or_else(|| "-".to_string());
    let vacuum_label = if ops_busy {
        t(lang, "settings.ops.busy")
    } else {
        t(lang, "settings.ops.vacuum")
    };
    let cleanup_label = if ops_busy {
        t(lang, "settings.ops.busy")
    } else {
        t(lang, "settings.ops.cleanup")
    };
    let clear_thumb_label = if ops_busy {
        t(lang, "settings.ops.busy")
    } else {
        t(lang, "settings.ops.thumbCache.clear")
    };

    mgmt_card(t(lang, "settings.ops.title"), None, theme, pad)
        .child(ops_row(
            t(lang, "settings.ops.export.label"),
            t(lang, "settings.ops.export.desc"),
            None,
            button(
                "ops-export-btn",
                t(lang, "settings.ops.export"),
                ButtonVariant::Default,
                busy,
                theme,
                move |_, win, cx| on_export(win, cx),
            )
            .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.import.label"),
            t(lang, "settings.ops.import.desc"),
            Some(t(lang, "settings.ops.protectedNote").to_string().into()),
            button(
                "ops-import-btn",
                t(lang, "settings.ops.import"),
                ButtonVariant::Default,
                busy,
                theme,
                move |_, win, cx| on_import(win, cx),
            )
            .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.diag"),
            t(lang, "settings.ops.diag.desc"),
            None,
            button(
                "ops-diag-btn",
                t(lang, "settings.ops.export"),
                ButtonVariant::Default,
                busy,
                theme,
                move |_, win, cx| on_diag(win, cx),
            )
            .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.dbSize"),
            t(lang, "settings.ops.dbSize.desc"),
            None,
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.fg)
                .child(size_text)
                .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.vacuum.label"),
            t(lang, "settings.ops.vacuum.desc"),
            None,
            button(
                "ops-vacuum-btn",
                vacuum_label,
                ButtonVariant::Default,
                busy,
                theme,
                move |_, win, cx| on_vacuum(win, cx),
            )
            .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.cleanup.label"),
            t(lang, "settings.ops.cleanup.desc"),
            None,
            button(
                "ops-cleanup-btn",
                cleanup_label,
                ButtonVariant::Danger,
                busy,
                theme,
                move |_, win, cx| on_cleanup(win, cx),
            )
            .into_any_element(),
            theme,
        ))
        .child(ops_row(
            t(lang, "settings.ops.thumbCache.label"),
            t(lang, "settings.ops.thumbCache.desc"),
            None,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.fg)
                        .child(thumb_cache_size_text),
                )
                .child(button(
                    "ops-thumb-cache-clear-btn",
                    clear_thumb_label,
                    ButtonVariant::Default,
                    busy,
                    theme,
                    move |_, win, cx| on_clear_thumb_cache(win, cx),
                ))
                .into_any_element(),
            theme,
        ))
        .into_any_element()
}

/// `notices` 節（セッション内通知履歴一覧と消去）。
pub fn render_notices_section(
    history: &NoticeHistoryStore,
    tz_offset_minutes: i32,
    theme: Theme,
    pad: f32,
    lang: Language,
    on_clear: MgmtUnitCb,
) -> AnyElement {
    let max_str = NOTICE_HISTORY_MAX.to_string();
    let mut card = mgmt_card(
        t(lang, "settings.notices.title"),
        Some(t_fmt(lang, "settings.notices.desc", &[("max", &max_str)]).into()),
        theme,
        pad,
    );

    if history.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "settings.notices.empty").to_string()),
        );
    } else {
        let mut list = div()
            .id("settings-notices-history")
            .flex()
            .flex_col()
            .max_h(px(320.0))
            .overflow_y_scroll();
        for entry in history.items_desc() {
            let mut row = div()
                .flex()
                .items_baseline()
                .gap_2p5()
                .py_1p5()
                .border_t_1()
                .border_color(theme.border_row)
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.accent)
                        .child(format_notice_at(entry.at_epoch_ms, tz_offset_minutes)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.fg)
                        .child(entry.msg.clone()),
                );
            if let Some(lbl) = &entry.action_label {
                row = row.child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "settings.notices.action",
                    &[("label", lbl)],
                )));
            }
            list = list.child(row);
        }
        card = card.child(list).child(div().pt_1().child(button(
            "set-notices-clear",
            t(lang, "settings.notices.clear"),
            ButtonVariant::Default,
            false,
            theme,
            move |_, win, cx| on_clear(win, cx),
        )));
    }

    card.into_any_element()
}

/// `/settings` 運用節（`data_import` / `db_cleanup_orphans`）の GPUI 確認モーダルを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_ops_confirm_modal(
    focus_handle: &FocusHandle,
    action: &OpsConfirmAction,
    busy: bool,
    focused_index: usize,
    theme: Theme,
    lang: Language,
    on_focus_index_change: ModalFocusIndexCb,
    on_cancel: MgmtUnitCb,
    on_confirm: MgmtUnitCb,
) -> AnyElement {
    let (title, message, confirm_label, path_note) = match action {
        OpsConfirmAction::DataImport { path } => (
            t(lang, "settings.ops.import.label"),
            t(lang, "settings.ops.importConfirm"),
            t(lang, "settings.ops.import"),
            Some(path.display().to_string()),
        ),
        OpsConfirmAction::DbCleanupOrphans => (
            t(lang, "settings.ops.cleanup"),
            t(lang, "settings.ops.cleanupConfirm"),
            t(lang, "settings.ops.cleanup"),
            None,
        ),
    };

    let on_cancel_btn = on_cancel.clone();
    let on_cancel_dismiss = on_cancel.clone();
    let on_cancel_close = on_cancel;

    let mut body = div().flex().flex_col().gap_3().child(
        div()
            .text_xs()
            .text_color(theme.fg)
            .child(message.to_string()),
    );
    if let Some(path_str) = path_note {
        body = body.child(
            div()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(theme.bg_deep)
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.fg_muted)
                .child(path_str),
        );
    }
    let actions = vec![
        ModalAction {
            id: "ops-confirm-cancel".into(),
            label: t(lang, "common.cancel").into(),
            variant: ButtonVariant::Default,
            disabled: busy,
            on_activate: on_cancel_btn,
        },
        ModalAction {
            id: "ops-confirm-ok".into(),
            label: if busy {
                t(lang, "settings.ops.busy")
            } else {
                confirm_label
            }
            .into(),
            variant: ButtonVariant::Danger,
            disabled: busy,
            on_activate: on_confirm,
        },
    ];

    modal_overlay_closable(
        focus_handle,
        title,
        t(lang, "common.close"),
        !busy,
        body.into_any_element(),
        actions,
        focused_index,
        theme,
        on_focus_index_change,
        move |_: &DismissModal, win, cx| on_cancel_dismiss(win, cx),
        on_cancel_close,
    )
    .into_any_element()
}
