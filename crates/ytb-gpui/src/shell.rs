//! Phase 4-2 最小 GPUI シェル画面。
//!
//! テーマ・表示密度・i18n の即時切替と DB 永続化、最小自社 UI コンポーネント基盤、
//! 有界 LRU 画像キャッシュ、Windows OS 連携代替、および初回フレーム計測（`first_frame`）を提供する。

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    div, img, prelude::*, px, Context, Entity, FocusHandle, IntoElement, Render, RenderImage,
    SharedString, UniformListScrollHandle, Window,
};
use tokio::sync::broadcast;
use ytb_core::db::Db;
use ytb_core::deep_link::PendingOpenUrls;
use ytb_core::ports::{MonitorProvider, NotifierPort};

use crate::components::button::{button, ButtonVariant};
use crate::components::modal::{modal_overlay, DismissModal};
use crate::components::select::{select_group, SelectOption};
use crate::components::text_input::{TextInput, TextInputEvent};
use crate::components::toast::{toast_stack, ToastKind, ToastQueue};
use crate::components::toggle::toggle as toggle_switch;
use crate::components::virtual_list::virtual_list;
use crate::i18n::{t, t_fmt, Language, SETTING_UI_LANGUAGE};
use crate::image_cache::{generate_solid_bmp, make_decoder, ImageCache, ImageCacheConfig};
use crate::platform;
use crate::platform::paths::AppPaths;
use crate::theme::{Density, Theme, ThemeMode, SETTING_UI_DENSITY, SETTING_UI_THEME};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellTab {
    Shell,
    Components,
    VirtualList,
    ImageCache,
    OsBridge,
}

/// シェル構築時に渡す依存一式。
pub struct ShellInit {
    pub db: Db,
    pub paths: AppPaths,
    pub event_rx: broadcast::Receiver<(String, serde_json::Value)>,
    pub pending_urls: Arc<PendingOpenUrls>,
    pub notifier: Arc<dyn NotifierPort>,
    pub monitor_provider: Arc<dyn MonitorProvider>,
    pub image_cache: ImageCache,
    pub initial_theme: ThemeMode,
    pub initial_density: Density,
    pub initial_lang: Language,
}

pub struct ShellView {
    db: Db,
    paths: AppPaths,
    notifier: Arc<dyn NotifierPort>,
    monitor_provider: Arc<dyn MonitorProvider>,
    image_cache: ImageCache,
    demo_image_cache: ImageCache,
    active_tab: ShellTab,
    theme_mode: ThemeMode,
    theme: Theme,
    density: Density,
    lang: Language,
    first_frame_logged: bool,
    last_deep_link: Option<String>,
    text_input: Entity<TextInput>,
    submitted_text: Option<String>,
    modal_open: bool,
    modal_focus: FocusHandle,
    toasts: ToastQueue,
    toast_counter: u64,
    vlist_scroll: UniformListScrollHandle,
    demo_image_seq: u32,
    demo_image_keys: Vec<String>,
    clipboard_preview: Option<String>,
    dialog_result: Option<String>,
}

impl ShellView {
    pub fn new(init: ShellInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::from_mode(init.initial_theme);
        let placeholder = t(init.initial_lang, "shell.input.placeholder");
        let text_input = cx.new(|cx| TextInput::new(cx, placeholder, theme));

        cx.subscribe(&text_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submit(text) = event {
                this.submitted_text = Some(text.clone());
                cx.notify();
            }
        })
        .detach();

        // 起動時に保留されていた deep link をドレインする
        let drained = init.pending_urls.drain();
        let last_deep_link = drained.into_iter().last().map(|item| item.url);

        // イベントバス購読（イベント到着時のみ起床するためアイドル起床 M5 == 0.0）。
        // バースト時に `RecvError::Lagged` が発生しても購読ループを停止せず継続する。
        let mut rx = init.event_rx;
        cx.spawn_in(window, async move |this, cx| loop {
            match rx.recv().await {
                Ok((event, payload)) => {
                    if event == "app://open_url" {
                        if let Some(url) = payload.get("url").and_then(|v| v.as_str()) {
                            let url_owned = url.to_string();
                            let _ = this.update(cx, |view, cx| {
                                view.last_deep_link = Some(url_owned.clone());
                                view.push_toast_internal(
                                    t_fmt(
                                        view.lang,
                                        "shell.status.deep_link",
                                        &[("url", &url_owned)],
                                    ),
                                    ToastKind::Info,
                                    cx,
                                );
                                cx.notify();
                            });
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "UI イベント購読が遅延したため一部イベントをスキップしました"
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        })
        .detach();

        let demo_image_cache = ImageCache::new(
            init.image_cache.http_client(),
            ImageCacheConfig {
                max_bytes: 256 * 1024,
                max_items: 6,
                ..ImageCacheConfig::default()
            },
        );

        Self {
            db: init.db,
            paths: init.paths,
            notifier: init.notifier,
            monitor_provider: init.monitor_provider,
            image_cache: init.image_cache,
            demo_image_cache,
            active_tab: ShellTab::Shell,
            theme_mode: init.initial_theme,
            theme,
            density: init.initial_density,
            lang: init.initial_lang,
            first_frame_logged: false,
            last_deep_link,
            text_input,
            submitted_text: None,
            modal_open: false,
            modal_focus: cx.focus_handle(),
            toasts: ToastQueue::new(4),
            toast_counter: 0,
            vlist_scroll: UniformListScrollHandle::new(),
            demo_image_seq: 0,
            demo_image_keys: Vec::new(),
            clipboard_preview: None,
            dialog_result: None,
        }
    }

    fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        self.theme = Theme::from_mode(mode);
        let theme = self.theme;
        self.text_input.update(cx, |input, cx| {
            input.set_theme(theme, cx);
        });
        if let Err(e) = self.db.setting_set(SETTING_UI_THEME, mode.as_str()) {
            tracing::warn!(error = %e, "ui.theme の保存に失敗");
        }
        cx.notify();
    }

    fn set_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.density = density;
        if let Err(e) = self.db.setting_set(SETTING_UI_DENSITY, density.as_str()) {
            tracing::warn!(error = %e, "ui.density の保存に失敗");
        }
        cx.notify();
    }

    fn set_language(&mut self, lang: Language, cx: &mut Context<Self>) {
        self.lang = lang;
        let placeholder = t(lang, "shell.input.placeholder");
        self.text_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
        });
        if let Err(e) = self.db.setting_set(SETTING_UI_LANGUAGE, lang.as_str()) {
            tracing::warn!(error = %e, "ui.language の保存に失敗");
        }
        cx.notify();
    }

    fn push_toast_internal(
        &mut self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        let id = self.toasts.push(message, kind);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |view, cx| {
                if view.toasts.dismiss(id) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn insert_demo_images(&mut self, cx: &mut Context<Self>) {
        let palette = [
            (0x38, 0xbd, 0xf8),
            (0xf9, 0xab, 0x00),
            (0x7e, 0xe7, 0x87),
            (0xff, 0x7b, 0x72),
            (0xa7, 0x8b, 0xfa),
            (0xf4, 0x72, 0xb6),
        ];
        let decoder = make_decoder(cx);
        for _ in 0..4 {
            self.demo_image_seq = self.demo_image_seq.saturating_add(1);
            let idx = (self.demo_image_seq as usize) % palette.len();
            let (r, g, b) = palette[idx];
            let bmp = generate_solid_bmp(120, 68, r, g, b);
            let key = format!("demo://thumb-{}", self.demo_image_seq);
            if self
                .demo_image_cache
                .insert_encoded_bytes(key.clone(), bmp, &decoder)
                .is_ok()
            {
                self.demo_image_keys.push(key);
                if self.demo_image_keys.len() > 12 {
                    self.demo_image_keys.remove(0);
                }
            }
        }
        cx.notify();
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let tabs = [
            (ShellTab::Shell, "nav.shell"),
            (ShellTab::Components, "nav.components"),
            (ShellTab::VirtualList, "nav.virtual_list"),
            (ShellTab::ImageCache, "nav.image_cache"),
            (ShellTab::OsBridge, "nav.os_bridge"),
        ];

        let mut nav = div()
            .h(px(metrics.nav_height))
            .px_4()
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap_3();

        for (tab, key) in tabs {
            let active = self.active_tab == tab;
            nav = nav.child(
                div()
                    .id(SharedString::from(key))
                    .px_2p5()
                    .py_1()
                    .rounded_sm()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active {
                        theme.nav_active_fg
                    } else {
                        theme.fg_muted
                    })
                    .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_tab = tab;
                        cx.notify();
                    }))
                    .child(t(lang, key)),
            );
        }

        nav
    }

    fn render_prefs_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let theme_opts = [
            SelectOption::new("dark", t(lang, "settings.ui.theme.dark")),
            SelectOption::new("light", t(lang, "settings.ui.theme.light")),
            SelectOption::new("system", t(lang, "settings.ui.theme.system")),
        ];
        let density_opts = [
            SelectOption::new("comfortable", t(lang, "settings.ui.density.comfortable")),
            SelectOption::new("compact", t(lang, "settings.ui.density.compact")),
        ];
        let lang_opts = [
            SelectOption::new("ja", t(lang, "settings.ui.language.ja")),
            SelectOption::new("en", t(lang, "settings.ui.language.en")),
        ];

        let entity_theme = cx.entity().clone();
        let entity_density = cx.entity().clone();
        let entity_lang = cx.entity().clone();

        div()
            .px_4()
            .py_2()
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.border_row)
            .flex()
            .flex_wrap()
            .items_center()
            .gap_4()
            .child(select_group(
                "pref-theme",
                t(lang, "settings.ui.theme"),
                &theme_opts,
                self.theme_mode.as_str(),
                theme,
                move |val, _, _, cx| {
                    entity_theme.update(cx, |this, cx| {
                        this.set_theme_mode(ThemeMode::from_setting(Some(val.as_ref())), cx);
                    });
                },
            ))
            .child(select_group(
                "pref-density",
                t(lang, "settings.ui.density"),
                &density_opts,
                self.density.as_str(),
                theme,
                move |val, _, _, cx| {
                    entity_density.update(cx, |this, cx| {
                        this.set_density(Density::from_setting(Some(val.as_ref())), cx);
                    });
                },
            ))
            .child(select_group(
                "pref-lang",
                t(lang, "settings.ui.language"),
                &lang_opts,
                self.lang.as_str(),
                theme,
                move |val, _, _, cx| {
                    entity_lang.update(cx, |this, cx| {
                        this.set_language(Language::from_setting(Some(val.as_ref())), cx);
                    });
                },
            ))
    }

    fn render_shell_tab(&self) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mode_key = if self.paths.isolated_perf {
            "shell.status.mode.isolated"
        } else if self.paths.custom_data_dir {
            "shell.status.mode.custom"
        } else {
            "shell.status.mode.default"
        };
        let data_dir_str = self.paths.data_dir.display().to_string();
        let deep_link_line = match &self.last_deep_link {
            Some(url) => t_fmt(lang, "shell.status.deep_link", &[("url", url)]),
            None => t(lang, "shell.status.deep_link_none").to_string(),
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.fg_strong)
                    .child(t(lang, "app.title")),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg_dim)
                    .child(t(lang, "app.subtitle")),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme.bg_inset)
                    .border_1()
                    .border_color(theme.border_row)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .text_sm()
                    .child(
                        div()
                            .text_color(theme.success)
                            .child(t(lang, "shell.status.db_ok")),
                    )
                    .child(div().text_color(theme.accent).child(t(lang, mode_key)))
                    .child(div().text_color(theme.fg_dim).child(t_fmt(
                        lang,
                        "shell.status.data_dir",
                        &[("path", &data_dir_str)],
                    )))
                    .child(div().text_color(theme.fg).child(deep_link_line)),
            )
    }

    fn render_components_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let input_disabled = self.text_input.read(cx).is_disabled();
        let submitted_line = self
            .submitted_text
            .as_deref()
            .map(|text| t_fmt(lang, "shell.input.submitted", &[("text", text)]));

        let entity_toggle = cx.entity().clone();
        let entity_modal = cx.entity().clone();
        let entity_toast = cx.entity().clone();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.text_input.clone())
            .when_some(submitted_line, |d, line| {
                d.child(div().text_xs().text_color(theme.accent).child(line))
            })
            .child(toggle_switch(
                "toggle-disable-input",
                t(lang, "shell.toggle.disable_input"),
                input_disabled,
                false,
                theme,
                move |_, _, cx| {
                    entity_toggle.update(cx, |this, cx| {
                        let next = !this.text_input.read(cx).is_disabled();
                        this.text_input
                            .update(cx, |inp, cx| inp.set_disabled(next, cx));
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(button(
                        "btn-open-modal",
                        t(lang, "shell.modal.open"),
                        ButtonVariant::Primary,
                        false,
                        theme,
                        move |_, window, cx| {
                            entity_modal.update(cx, |this, cx| {
                                this.modal_open = true;
                                window.focus(&this.modal_focus);
                                cx.notify();
                            });
                        },
                    ))
                    .child(button(
                        "btn-show-toast",
                        t(lang, "shell.toast.show"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, _, cx| {
                            entity_toast.update(cx, |this, cx| {
                                this.toast_counter = this.toast_counter.saturating_add(1);
                                let count = this.toast_counter.to_string();
                                let msg =
                                    t_fmt(this.lang, "shell.toast.sample", &[("count", &count)]);
                                this.push_toast_internal(msg, ToastKind::Success, cx);
                            });
                        },
                    ))
                    .child(button(
                        "btn-disabled-sample",
                        t(lang, "common.disabled"),
                        ButtonVariant::Danger,
                        true,
                        theme,
                        |_, _, _| {},
                    )),
            )
    }

    fn render_virtual_list_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        const TOTAL_ROWS: usize = 5_000;
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let total_s = TOTAL_ROWS.to_string();
        let summary = t_fmt(
            lang,
            "shell.vlist.summary",
            &[("total", &total_s), ("density", self.density.as_str())],
        );

        let list = virtual_list(
            "demo-virtual-list",
            TOTAL_ROWS,
            &self.vlist_scroll,
            cx,
            move |view, range, _window, _cx| {
                let t_cur = view.theme;
                let l_cur = view.lang;
                let m_cur = view.density.metrics();
                range
                    .map(|idx| {
                        let idx_s = (idx + 1).to_string();
                        let label = t_fmt(l_cur, "shell.vlist.row", &[("index", &idx_s)]);
                        div()
                            .h(px(m_cur.list_row_height))
                            .px_3()
                            .py(px(m_cur.row_pad_y))
                            .border_b_1()
                            .border_color(t_cur.border_row)
                            .flex()
                            .items_center()
                            .text_sm()
                            .text_color(t_cur.fg)
                            .child(label)
                    })
                    .collect()
            },
        )
        .h(px(280.0))
        .w_full()
        .rounded_md()
        .bg(theme.bg_inset)
        .border_1()
        .border_color(theme.border);

        div()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap))
            .child(div().text_xs().text_color(theme.fg_muted).child(summary))
            .child(list)
    }

    fn render_image_cache_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let stats = self.demo_image_cache.stats();
        let items_s = stats.items.to_string();
        let max_items_s = stats.max_items.to_string();
        let bytes_s = stats.bytes.to_string();
        let max_bytes_s = stats.max_bytes.to_string();
        let evictions_s = stats.evictions.to_string();
        let summary = t_fmt(
            lang,
            "shell.cache.summary",
            &[
                ("items", &items_s),
                ("max_items", &max_items_s),
                ("bytes", &bytes_s),
                ("max_bytes", &max_bytes_s),
                ("evictions", &evictions_s),
            ],
        );

        let entity_load = cx.entity().clone();
        let entity_clear = cx.entity().clone();

        let mut thumbs = div().flex().flex_wrap().gap_2();
        for key in &self.demo_image_keys {
            if let Some(render_img) = self.demo_image_cache.get(key) {
                let render_img: Arc<RenderImage> = render_img;
                thumbs = thumbs.child(
                    div()
                        .rounded_sm()
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            img(render_img)
                                .w(px(metrics.thumb_md))
                                .h(px(metrics.thumb_md * 9.0 / 16.0)),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().text_color(theme.fg_dim).child(summary))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(button(
                        "btn-cache-load",
                        t(lang, "shell.cache.load_demo"),
                        ButtonVariant::Primary,
                        false,
                        theme,
                        move |_, _, cx| {
                            entity_load.update(cx, |this, cx| {
                                this.insert_demo_images(cx);
                            });
                        },
                    ))
                    .child(button(
                        "btn-cache-clear",
                        t(lang, "shell.cache.clear"),
                        ButtonVariant::Danger,
                        false,
                        theme,
                        move |_, _, cx| {
                            entity_clear.update(cx, |this, cx| {
                                this.demo_image_cache.clear();
                                this.demo_image_keys.clear();
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(thumbs)
    }

    fn render_os_bridge_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let monitor_count = self
            .monitor_provider
            .monitor_names()
            .map(|v| v.len())
            .unwrap_or(0)
            .to_string();

        let entity_copy = cx.entity().clone();
        let entity_read = cx.entity().clone();
        let entity_open_dlg = cx.entity().clone();
        let entity_save_dlg = cx.entity().clone();
        let entity_notify = cx.entity().clone();
        let data_dir = self.paths.data_dir.clone();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().text_color(theme.fg_dim).child(t_fmt(
                lang,
                "shell.os.monitors",
                &[("count", &monitor_count)],
            )))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(button(
                        "btn-os-copy",
                        t(lang, "shell.os.copy_clip"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, _, cx| {
                            platform::write_clipboard_text(cx, "yt-browser GPUI clipboard test");
                            entity_copy.update(cx, |this, cx| {
                                let msg = t(this.lang, "shell.os.copied");
                                this.push_toast_internal(msg, ToastKind::Success, cx);
                            });
                        },
                    ))
                    .child(button(
                        "btn-os-read",
                        t(lang, "shell.os.read_clip"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, _, cx| {
                            let val = platform::read_clipboard_text(cx).unwrap_or_default();
                            entity_read.update(cx, |this, cx| {
                                this.clipboard_preview = Some(val);
                                cx.notify();
                            });
                        },
                    ))
                    .child(button(
                        "btn-os-open-dlg",
                        t(lang, "shell.os.open_dialog"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, _, cx| {
                            let fut = platform::open_file_dialog(cx, false);
                            let ent = entity_open_dlg.clone();
                            cx.spawn(async move |cx| {
                                if let Some(paths) = fut.await {
                                    if let Some(first) = paths.first() {
                                        let s = first.display().to_string();
                                        let _ = ent.update(cx, |this, cx| {
                                            this.dialog_result = Some(s);
                                            cx.notify();
                                        });
                                    }
                                }
                            })
                            .detach();
                        },
                    ))
                    .child(button(
                        "btn-os-save-dlg",
                        t(lang, "shell.os.save_dialog"),
                        ButtonVariant::Default,
                        false,
                        theme,
                        move |_, _, cx| {
                            let dir = entity_save_dlg.read(cx).paths.data_dir.clone();
                            let fut = platform::save_file_dialog(cx, &dir, Some("export.json"));
                            let ent = entity_save_dlg.clone();
                            cx.spawn(async move |cx| {
                                if let Some(path) = fut.await {
                                    let s = path.display().to_string();
                                    let _ = ent.update(cx, |this, cx| {
                                        this.dialog_result = Some(s);
                                        cx.notify();
                                    });
                                }
                            })
                            .detach();
                        },
                    ))
                    .child(button(
                        "btn-os-notify",
                        t(lang, "shell.os.notify"),
                        ButtonVariant::Primary,
                        false,
                        theme,
                        move |_, _, cx| {
                            entity_notify.update(cx, |this, _cx| {
                                this.notifier.notify(
                                    t(this.lang, "shell.os.notify_title"),
                                    t(this.lang, "shell.os.notify_body"),
                                );
                            });
                        },
                    ))
                    .child(button(
                        "btn-os-open-dir",
                        t(lang, "shell.os.open_data_dir"),
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        move |_, _, _| {
                            let _ = platform::reveal_path(&data_dir);
                        },
                    )),
            )
            .when_some(self.clipboard_preview.as_deref(), |d, text| {
                d.child(div().text_xs().text_color(theme.accent).child(t_fmt(
                    lang,
                    "shell.os.clip_value",
                    &[("text", text)],
                )))
            })
            .when_some(self.dialog_result.as_deref(), |d, path| {
                d.child(div().text_xs().text_color(theme.success).child(t_fmt(
                    lang,
                    "shell.os.dialog_result",
                    &[("path", path)],
                )))
            })
    }
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            ytb_core::util::perf::log_startup_phase(
                "first_frame",
                ytb_core::util::perf::elapsed_ms(),
                None,
            );
        }

        // エビクト・クリアされた画像の GPU テクスチャを解放する
        let _ = self.image_cache.flush_evicted_gpu(window, cx);
        let _ = self.demo_image_cache.flush_evicted_gpu(window, cx);

        let theme = self.theme;
        let lang = self.lang;

        let body = match self.active_tab {
            ShellTab::Shell => self.render_shell_tab().into_any_element(),
            ShellTab::Components => self.render_components_tab(cx).into_any_element(),
            ShellTab::VirtualList => self.render_virtual_list_tab(cx).into_any_element(),
            ShellTab::ImageCache => self.render_image_cache_tab(cx).into_any_element(),
            ShellTab::OsBridge => self.render_os_bridge_tab(cx).into_any_element(),
        };

        let entity_toast_dismiss = cx.entity().clone();
        let entity_modal_dismiss = cx.entity().clone();
        let entity_modal_close = cx.entity().clone();

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.bg)
            .text_color(theme.fg)
            .child(self.render_nav(cx))
            .child(self.render_prefs_bar(cx))
            .child(div().flex_1().p_4().overflow_hidden().child(body))
            .when(!self.toasts.items().is_empty(), |d| {
                d.child(toast_stack(
                    self.toasts.items(),
                    theme,
                    move |id, _, _, cx| {
                        entity_toast_dismiss.update(cx, |this, cx| {
                            if this.toasts.dismiss(id) {
                                cx.notify();
                            }
                        });
                    },
                ))
            })
            .when(self.modal_open, |d| {
                d.child(modal_overlay(
                    &self.modal_focus,
                    t(lang, "shell.modal.title"),
                    t(lang, "common.close"),
                    div()
                        .text_sm()
                        .text_color(theme.fg_dim)
                        .child(t(lang, "shell.modal.body"))
                        .into_any_element(),
                    theme,
                    move |_: &DismissModal, _, cx| {
                        entity_modal_dismiss.update(cx, |this, cx| {
                            this.modal_open = false;
                            cx.notify();
                        });
                    },
                    move |_, _, cx| {
                        entity_modal_close.update(cx, |this, cx| {
                            this.modal_open = false;
                            cx.notify();
                        });
                    },
                ))
            })
    }
}
