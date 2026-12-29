//! 再生画面 `/` の入力カード・一覧枠および動画概要欄パネル描画。

use gpui::{div, prelude::*, px, Context, IntoElement, SharedString};

use crate::components::button::{button, ButtonVariant};
use crate::components::toast::ToastKind;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, t_fmt};
use crate::logic::format::fmt_duration;
use crate::logic::player::{is_ytdlp_ready, player_is_narrow_layout, should_expand_play_diag};
use crate::platform;
use ytb_core::model::PlayerAction;

use super::super::{CachedDescLine, CachedDescSegment, PlayerCardEntry, ShellView};

/// 概要欄のクリック可能セグメント（URL / シーク）の要素 ID を生成する。
///
/// 100 件超の行・セグメントでも基数パッキングによる衝突が起きないよう区切り付き文字列で識別する。
fn desc_segment_element_id(
    prefix: &str,
    instance_id: u32,
    line_idx: usize,
    seg_idx: usize,
) -> SharedString {
    SharedString::from(format!("{prefix}-{instance_id}-{line_idx}-{seg_idx}"))
}

impl ShellView {
    pub(in crate::shell) fn render_play_tab(
        &self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(button(
                "play-btn-start",
                t(lang, "play.btn.play"),
                ButtonVariant::Primary,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(false, cx);
                }),
            ));

        if let Some(hint) = &self.resume_hint {
            let pos = fmt_duration(hint.position_sec as f64);
            action_row = action_row.child(button(
                "play-btn-resume",
                t_fmt(lang, "play.btn.resume", &[("position", &pos)]),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(true, cx);
                }),
            ));
        }

        action_row = action_row.child(button(
            "play-btn-queue-add",
            t(lang, "queue.add"),
            ButtonVariant::Default,
            false,
            theme,
            cx.listener(|this, _, _, cx| {
                this.trigger_queue_add_from_input(cx);
            }),
        ));

        // ステータス行（DB + yt-dlp + 更新ボタン）
        let db_text = match (self.db_schema_version, &self.db_error) {
            (Some(v), _) => {
                let vs = v.to_string();
                t_fmt(lang, "play.dbStatus", &[("version", &vs)])
            }
            (None, Some(err)) => t_fmt(lang, "play.dbError", &[("message", err)]),
            (None, None) => "...".to_string(),
        };

        let ytdlp_text = if self.ytdlp_checking {
            t(lang, "play.ytdlp.checking").to_string()
        } else if let Some(st) = &self.ytdlp_status {
            match (&st.path, &st.version) {
                (Some(p), Some(v)) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", v), ("path", p)])
                }
                (Some(p), None) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", "?"), ("path", p)])
                }
                (None, _) => t(lang, "play.ytdlp.missing").to_string(),
            }
        } else {
            t(lang, "play.ytdlp.missing").to_string()
        };

        let ytdlp_ready = self
            .ytdlp_status
            .as_ref()
            .is_some_and(|st| is_ytdlp_ready(st.path.as_deref(), st.version.as_deref()));
        let ytdlp_version = self
            .ytdlp_status
            .as_ref()
            .and_then(|st| st.version.as_deref())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("?");
        let ytdlp_busy = self.ytdlp_updating
            || self
                .deps_install
                .is_running(ytb_core::deps::managed::ManagedTool::YtDlp);
        let expand_diag = should_expand_play_diag(
            self.db_schema_version,
            self.db_error.as_deref(),
            self.ytdlp_checking,
            ytdlp_busy,
            ytdlp_ready,
        );
        let narrow_play = player_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let diag_status_el = if expand_diag {
            let db_color = if self.db_error.is_some() {
                theme.danger
            } else {
                theme.fg_muted
            };
            let ytdlp_color = if !self.ytdlp_checking && !ytdlp_busy && !ytdlp_ready {
                theme.warn
            } else {
                theme.fg_muted
            };
            div()
                .when(narrow_play, |el| el.w_full().min_w_0())
                .when(!narrow_play, |el| el.flex_1().min_w(px(140.0)))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_3()
                .gap_y_1()
                .text_xs()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .text_color(db_color)
                        .child(db_text),
                )
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .text_color(ytdlp_color)
                        .child(ytdlp_text),
                )
                .into_any_element()
        } else {
            let ready_label = t_fmt(lang, "play.diag.ready", &[("version", ytdlp_version)]);
            let detail_tooltip = format!(
                "{db_text}\n{ytdlp_text}\n{}",
                t(lang, "play.diag.tooltipHint")
            );
            div()
                .id("play-diag-status")
                .min_w_0()
                .max_w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .text_xs()
                .text_color(theme.fg_muted)
                .tooltip(text_tooltip(detail_tooltip, theme))
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(theme.success),
                )
                .child(div().min_w_0().truncate().child(ready_label))
                .into_any_element()
        };

        let play_form = div()
            .min_w_0()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg)
                    .child(t(lang, "play.title").to_string()),
            )
            .child(self.play_input.clone())
            .when_some(self.resume_hint.as_ref(), |el, hint| {
                let pos = fmt_duration(hint.position_sec as f64);
                let title = if hint.title.trim().is_empty() {
                    hint.video_id.as_str()
                } else {
                    hint.title.as_str()
                };
                el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.accent)
                        .child(t_fmt(
                            lang,
                            "play.resumeHint",
                            &[("position", &pos), ("title", title)],
                        )),
                )
            })
            .child(action_row)
            .child(
                div()
                    .min_w_0()
                    .pt_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(diag_status_el)
                    .child(
                        button(
                            "play-ytdlp-update",
                            if ytdlp_busy {
                                t(lang, "play.ytdlp.updating")
                            } else {
                                t(lang, "play.ytdlp.update")
                            },
                            ButtonVariant::Ghost,
                            ytdlp_busy || self.deps_install.is_any_running(),
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.run_ytdlp_update(cx);
                            }),
                        )
                        .flex_shrink_0(),
                    ),
            );

        // プレイヤーカードセクション
        let window_count = self.cards.len();
        let window_count_s = window_count.to_string();

        let mut cards_section = div().flex().flex_col().gap_3().child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(t(lang, "player.section.title").to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "player.pipTile.count",
                            &[("count", &window_count_s)],
                        )))
                        .child(button(
                            "player-pip-tile",
                            t(lang, "player.pipTile"),
                            ButtonVariant::Default,
                            self.pip_tile_busy || window_count == 0,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.tile_pip_windows(cx);
                            }),
                        )),
                ),
        );

        if self.cards.is_empty() {
            cards_section = cards_section.child(
                div()
                    .p(px(metrics.row_pad_y + 4.0))
                    .rounded_md()
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.empty").to_string()),
            );
        } else {
            for (&instance_id, entry) in &self.cards {
                cards_section = cards_section.child(self.render_player_card(
                    instance_id,
                    entry,
                    viewport_width,
                    cx,
                ));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap + 4.0))
            .child(play_form)
            .child(cards_section)
    }

    pub(super) fn render_desc_panel(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut panel = div()
            .p_3()
            .rounded_md()
            .bg(theme.bg_inset)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_1();

        if entry.desc_loading {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.loading").to_string()),
            );
        }

        if let Some(err) = &entry.desc_error {
            return panel.child(div().text_xs().text_color(theme.danger).child(t_fmt(
                lang,
                "player.desc.failed",
                &[("message", err)],
            )));
        }

        let Some(text) = &entry.desc_text else {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        };

        if text.trim().is_empty() {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        }

        let lines = entry.desc_parsed.as_deref().unwrap_or(&[]);
        for (line_idx, cached_line) in lines.iter().enumerate() {
            let segs = match cached_line {
                CachedDescLine::Blank => {
                    panel = panel.child(div().h(px(6.0)));
                    continue;
                }
                CachedDescLine::Segments(segs) => segs,
            };
            let mut row = div().flex().flex_wrap().items_center().gap_1().text_xs();
            for (seg_idx, seg) in segs.iter().enumerate() {
                match seg {
                    CachedDescSegment::Text(s) => {
                        row = row.child(div().text_color(theme.fg).child(s.clone()));
                    }
                    CachedDescSegment::Url { text: label, url } => {
                        let url = url.clone();
                        row = row.child(
                            div()
                                .id(desc_segment_element_id(
                                    "ytb-desc-url",
                                    instance_id,
                                    line_idx,
                                    seg_idx,
                                ))
                                .text_color(theme.accent)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.bg_hover))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let fut = platform::open_url_async(&url);
                                    cx.spawn(async move |this, cx| {
                                        if let Err(e) = fut.await {
                                            tracing::warn!(error = %e, "概要欄 URL を開けませんでした");
                                            let _ = this.update(cx, |this, cx| {
                                                this.push_toast(e, ToastKind::Danger, cx);
                                            });
                                        }
                                    })
                                    .detach();
                                }))
                                .child(label.clone()),
                        );
                    }
                    CachedDescSegment::Seek {
                        text: label,
                        seconds,
                    } => {
                        let seconds = *seconds;
                        row = row.child(
                            div()
                                .id(desc_segment_element_id(
                                    "ytb-desc-seek",
                                    instance_id,
                                    line_idx,
                                    seg_idx,
                                ))
                                .px_1()
                                .rounded_sm()
                                .bg(theme.bg_highlight)
                                .text_color(theme.fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.accent).text_color(theme.on_accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::Seek { seconds },
                                        cx,
                                    );
                                }))
                                .child(label.clone()),
                        );
                    }
                }
            }
            panel = panel.child(row);
        }

        panel
    }
}

#[cfg(test)]
mod tests {
    use super::desc_segment_element_id;

    /// GU-01: 行・セグメント数が 100 以上でも基数パッキング由来の要素 ID 衝突が起きないことを確認する。
    #[test]
    fn desc_segment_element_id_avoids_radix_collisions() {
        let seg_overflow_a = desc_segment_element_id("ytb-desc-url", 0, 0, 100);
        let seg_overflow_b = desc_segment_element_id("ytb-desc-url", 0, 1, 0);
        assert_ne!(seg_overflow_a, seg_overflow_b);
        assert_eq!(seg_overflow_a.as_ref(), "ytb-desc-url-0-0-100");
        assert_eq!(seg_overflow_b.as_ref(), "ytb-desc-url-0-1-0");

        let line_overflow_a = desc_segment_element_id("ytb-desc-seek", 0, 100, 0);
        let line_overflow_b = desc_segment_element_id("ytb-desc-seek", 1, 0, 0);
        assert_ne!(line_overflow_a, line_overflow_b);
        assert_eq!(line_overflow_a.as_ref(), "ytb-desc-seek-0-100-0");
        assert_eq!(line_overflow_b.as_ref(), "ytb-desc-seek-1-0-0");

        let mixed_a = desc_segment_element_id("ytb-desc-url", 1, 2, 105);
        let mixed_b = desc_segment_element_id("ytb-desc-url", 1, 3, 5);
        assert_ne!(mixed_a, mixed_b);

        let seek_same_pos = desc_segment_element_id("ytb-desc-seek", 1, 2, 105);
        assert_ne!(mixed_a, seek_same_pos);
    }
}
