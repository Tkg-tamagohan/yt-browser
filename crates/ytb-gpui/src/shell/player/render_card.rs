//! 個別プレイヤーカードの描画（ヘッダ・操作列・シーク・A-B・関連動画・チャット枠）。

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, Context, IntoElement, SharedString, StyleRefinement};
use ytb_core::model::{PlayStatus, PlayerAction, PlayerBackend};

use crate::components::button::{button, ButtonVariant};
use crate::components::dropdown::dropdown_trigger_button;
use crate::components::related_panel::{
    related_panel_list_height, related_panel_row_height, render_related_panel, render_related_row,
    RelatedPanelCallbacks, RELATED_PREFETCH_BUCKET_SIZE, RELATED_THUMB_PREFETCH_WINDOW,
};
use crate::components::scrollbar::{wrap_scroll_size_full, ScrollTargetKey, ScrollbarSource};
use crate::components::seek_bar::SEEK_BAR_TOTAL_HEIGHT_PX;
use crate::components::select::{select_group, SelectOption};
use crate::components::tooltip::text_tooltip;
use crate::components::video_context_menu::{ContextMenuSource, ContextMenuTrigger};
use crate::components::virtual_list::virtual_list;
use crate::i18n::t;
use crate::logic::ab::AbState;
use crate::logic::feed::prefetch_window_for_visible;
use crate::logic::format::{
    quality_label, sanitize_media_title_for_video, selected_audio_device_label,
    selected_speed_preset, selected_sub_label, SPEED_PRESETS,
};
use crate::logic::player::{
    is_chat_button_disabled, player_dropdown_max_widths, player_is_narrow_layout,
    resolve_bookmark_position_for_card, should_show_jump_to_live_button,
};
use crate::logic::queue::LoopMode;

use super::super::overlays::PlayDropdownKind;
use super::super::{PlayerCardEntry, ShellView};

/// 再生状態バッジの i18n キーを返す。
pub(super) fn play_status_label_key(status: PlayStatus) -> &'static str {
    match status {
        PlayStatus::Idle => "player.status.idle",
        PlayStatus::Playing => "player.status.playing",
        PlayStatus::Paused => "player.status.paused",
        PlayStatus::Buffering => "player.status.buffering",
        PlayStatus::Ended => "player.status.ended",
    }
}

impl ShellView {
    pub(super) fn render_player_card(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let st = &entry.state;

        let display_title = {
            let clean = sanitize_media_title_for_video(&st.video_id, &st.media_title);
            if clean.is_empty() {
                st.video_id.clone()
            } else {
                clean.to_string()
            }
        };
        let status_label = t(lang, play_status_label_key(st.state));

        // チャンネル名＋購読ボタン
        let channel_title = entry
            .channel
            .as_ref()
            .and_then(|c| c.title.clone())
            .unwrap_or_default();
        let can_subscribe = entry
            .channel
            .as_ref()
            .is_some_and(|c| c.input.is_some() && !c.subscribed);
        let is_subscribed = entry.channel.as_ref().is_some_and(|c| c.subscribed);

        let is_mpv = st.backend == PlayerBackend::Mpv;

        // 速度切替（セグメント選択）: ytb-player では再生窓側で操作するため mpv のみ表示する。
        let speed_row = is_mpv.then(|| {
            let speed_options: Vec<SelectOption> = SPEED_PRESETS
                .iter()
                .map(|&spd| SelectOption::new(format!("{spd}"), format!("{spd}x")))
                .collect();
            let selected_speed = selected_speed_preset(st.speed);
            let e_speed = cx.entity().clone();
            select_group(
                format!("p-{instance_id}-spd"),
                format!("{}:", t(lang, "player.speed")),
                &speed_options,
                &selected_speed,
                theme,
                move |val, _, _, cx| {
                    if let Ok(value) = val.parse::<f64>() {
                        e_speed.update(cx, |this, cx| {
                            this.send_player_action(instance_id, PlayerAction::Speed { value }, cx);
                        });
                    }
                },
            )
        });

        // 画質・字幕・音声出力先 プルダウン群
        let open_dd = self
            .play_dropdown
            .filter(|d| d.instance_id == instance_id)
            .map(|d| d.kind);

        let (std_dd_max_w, audio_dd_max_w) =
            player_dropdown_max_widths(viewport_width, self.queue_store.panel_open);

        let quality_group = is_mpv.then(|| {
            let e_q_dd = cx.entity().clone();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(format!("{}:", t(lang, "player.quality"))),
                )
                .child(dropdown_trigger_button(
                    SharedString::from(format!("p-{instance_id}-q-dd")),
                    quality_label(lang, &st.format),
                    open_dd == Some(PlayDropdownKind::Quality),
                    Some(std_dd_max_w),
                    theme,
                    move |x, y, win, cx| {
                        e_q_dd.update(cx, |this, cx| {
                            this.toggle_play_dropdown(
                                instance_id,
                                PlayDropdownKind::Quality,
                                x,
                                y,
                                win,
                                cx,
                            );
                        });
                    },
                ))
        });

        let sub_group = is_mpv.then(|| {
            let e_sub_dd = cx.entity().clone();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(format!("{}:", t(lang, "player.subtitle"))),
                )
                .child(dropdown_trigger_button(
                    SharedString::from(format!("p-{instance_id}-sub-dd")),
                    selected_sub_label(lang, &st.sid, &st.sub_tracks),
                    open_dd == Some(PlayDropdownKind::Subtitle),
                    Some(std_dd_max_w),
                    theme,
                    move |x, y, win, cx| {
                        e_sub_dd.update(cx, |this, cx| {
                            this.toggle_play_dropdown(
                                instance_id,
                                PlayDropdownKind::Subtitle,
                                x,
                                y,
                                win,
                                cx,
                            );
                        });
                    },
                ))
        });

        let audio_group = is_mpv.then(|| {
            let current_audio = if st.audio_device.is_empty() {
                "auto"
            } else {
                st.audio_device.as_str()
            };
            let e_audio_dd = cx.entity().clone();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(format!("{}:", t(lang, "player.audioDevice"))),
                )
                .child(dropdown_trigger_button(
                    SharedString::from(format!("p-{instance_id}-adev-dd")),
                    selected_audio_device_label(lang, current_audio, &self.audio_devices),
                    open_dd == Some(PlayDropdownKind::AudioDevice),
                    Some(audio_dd_max_w),
                    theme,
                    move |x, y, win, cx| {
                        e_audio_dd.update(cx, |this, cx| {
                            this.toggle_play_dropdown(
                                instance_id,
                                PlayDropdownKind::AudioDevice,
                                x,
                                y,
                                win,
                                cx,
                            );
                        });
                    },
                ))
                .child(
                    button(
                        SharedString::from(format!("p-{instance_id}-adev-refresh")),
                        if self.audio_devices_loading {
                            t(lang, "player.audioDevice.loading")
                        } else {
                            t(lang, "player.audioDevice.refresh")
                        },
                        ButtonVariant::Ghost,
                        self.audio_devices_loading,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.refresh_audio_devices(cx);
                        }),
                    )
                    .tooltip(text_tooltip(
                        t(lang, "player.audioDevice.refresh.tooltip"),
                        theme,
                    )),
                )
        });

        let selectors_row = is_mpv.then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .min_w_0()
                .when_some(quality_group, |el, q| el.child(q))
                .when_some(sub_group, |el, sub| el.child(sub))
                .when_some(audio_group, |el, audio| el.child(audio))
        });

        // プレイヤーカード拡張ボタン群（キュー・ループ・A-B・ブックマーク・関連動画・ライブチャット）
        let carrying_queue = self.queue_store.queue_key_of_instance(instance_id);
        let vid_for_chat = st.video_id.clone();
        let chat_open = self.is_chat_panel_open(instance_id, &st.video_id);
        let chat_btn_disabled = is_chat_button_disabled(&st.video_id, chat_open);
        let chat_tooltip_key = if chat_btn_disabled {
            "chat.unsupportedService"
        } else {
            "player.chat.tooltip"
        };

        let extra_actions_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-queue")),
                    t(lang, "queue.show"),
                    if carrying_queue.is_some() {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let target_key = this
                            .queue_store
                            .queue_key_of_instance(instance_id)
                            .unwrap_or(None);
                        this.open_queue_panel_for_key(target_key, cx);
                        cx.notify();
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.queue.tooltip"), theme)),
            )
            .when(is_mpv, |el| {
                let ab_state = self.ab_store.state_for(instance_id, &st.video_id);
                let ab_busy = self.ab_in_flight.contains(&instance_id);
                let vid_for_ab = st.video_id.clone();
                el.child(
                    button(
                        SharedString::from(format!("p-{instance_id}-ab")),
                        t(lang, ab_state.label_key()),
                        if ab_state != AbState::Off {
                            ButtonVariant::Selected
                        } else {
                            ButtonVariant::Default
                        },
                        ab_busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.cycle_player_ab(instance_id, vid_for_ab.clone(), cx);
                        }),
                    )
                    .tooltip(text_tooltip(t(lang, "player.ab.tooltip"), theme)),
                )
            })
            .when(is_mpv, |el| {
                let vid_for_bm = st.video_id.clone();
                el.child(button(
                    SharedString::from(format!("p-{instance_id}-bookmark")),
                    t(lang, "bookmark.add"),
                    ButtonVariant::Default,
                    crate::logic::player::is_bookmark_blocked_for_player(&st.video_id, st.is_live),
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let state = this.cards.get(&instance_id).map(|entry| &entry.state);
                        if let Some(position) =
                            resolve_bookmark_position_for_card(state, &vid_for_bm)
                        {
                            this.add_bookmark(vid_for_bm.clone(), position, cx);
                        }
                    }),
                ))
            })
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-related")),
                    if entry.related.open {
                        t(lang, "related.hide")
                    } else {
                        t(lang, "related.show")
                    },
                    if entry.related.open {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_related_panel(instance_id, cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.related.tooltip"), theme)),
            )
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-chat")),
                    if chat_open {
                        t(lang, "chat.hide")
                    } else {
                        t(lang, "chat.show")
                    },
                    if chat_open {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    chat_btn_disabled,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_chat_panel(instance_id, vid_for_chat.clone(), cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, chat_tooltip_key), theme)),
            );

        let narrow_card = player_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let card_title_col = div()
            .when(narrow_card, |el| el.w_full())
            .when(!narrow_card, |el| el.flex_1())
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(theme.fg)
                    .child(format!("#{instance_id} {display_title}")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .when_some(
                        crate::components::video_row::service_badge_for_video_id(
                            &st.video_id,
                            lang,
                        ),
                        |el, (service, label)| {
                            el.child(crate::components::video_row::render_service_badge(
                                service, label, theme,
                            ))
                        },
                    )
                    .child(status_label)
                    .when(st.fps.is_finite() && st.fps > 0.0, |el| {
                        el.child(format!("{:.0} fps", st.fps))
                    })
                    .when(!channel_title.is_empty(), |el| {
                        el.child(div().min_w_0().truncate().child(channel_title))
                    }),
            );
        let card_header_actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .min_w_0()
            .when(is_mpv, |el| {
                let loop_mode = self.queue_store.loop_mode(instance_id);
                el.child(
                    button(
                        SharedString::from(format!("p-{instance_id}-loop")),
                        t(lang, loop_mode.label_key()),
                        if loop_mode != LoopMode::None {
                            ButtonVariant::Selected
                        } else {
                            ButtonVariant::Default
                        },
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.cycle_player_loop(instance_id, cx);
                        }),
                    )
                    .tooltip(text_tooltip(t(lang, "player.loop.tooltip"), theme)),
                )
            })
            .when(can_subscribe || is_subscribed || entry.subscribing, |el| {
                let label = if entry.subscribing {
                    t(lang, "player.channel.subscribing")
                } else if is_subscribed {
                    t(lang, "player.channel.subscribed")
                } else {
                    t(lang, "player.channel.subscribe")
                };
                el.child(button(
                    SharedString::from(format!("p-{instance_id}-subch")),
                    label,
                    ButtonVariant::Default,
                    is_subscribed || entry.subscribing,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.subscribe_card_channel(instance_id, cx);
                    }),
                ))
            })
            .child(button(
                SharedString::from(format!("p-{instance_id}-close")),
                t(lang, "player.close"),
                ButtonVariant::Danger,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.close_player(instance_id, cx);
                }),
            ));
        let card_header = if narrow_card {
            div()
                .flex()
                .flex_col()
                .items_stretch()
                .gap_2()
                .min_w_0()
                .child(card_title_col)
                .child(card_header_actions)
        } else {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .min_w_0()
                .child(card_title_col)
                .child(card_header_actions)
        };

        let mpv_transport_block = is_mpv.then(|| {
            let pause_next = !st.pause;
            let vid_for_popout = st.video_id.clone();
            let chat_popup_open = self.has_open_chat_popup(&st.video_id);
            let chat_popout_disabled = is_chat_button_disabled(&st.video_id, chat_popup_open);
            let chat_popout_tooltip_key = if chat_popout_disabled {
                "chat.unsupportedService"
            } else {
                "player.chatPopout.tooltip"
            };
            let vol_down = (st.volume - 10.0).clamp(0.0, 130.0);
            let vol_up = (st.volume + 10.0).clamp(0.0, 130.0);
            let vol_pct = st.volume.round() as i64;
            div()
                .flex()
                .flex_col()
                .gap_2()
                // 自前シークバー（固定高境界でキャッシュし、カード再描画時のサブツリー再生成を抑止する）
                .when_some(entry.seek_bar.clone(), |el, sb| {
                    el.child(
                        sb.cached(
                            StyleRefinement::default()
                                .w_full()
                                .h(px(SEEK_BAR_TOTAL_HEIGHT_PX))
                                .flex_shrink_0(),
                        ),
                    )
                })
                // トランスポート・音量・コマ送り
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(button(
                            SharedString::from(format!("p-{instance_id}-pause")),
                            if st.pause {
                                t(lang, "player.resume")
                            } else {
                                t(lang, "player.pause")
                            },
                            ButtonVariant::Primary,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(
                                    instance_id,
                                    PlayerAction::Pause { value: pause_next },
                                    cx,
                                );
                            }),
                        ))
                        .when(should_show_jump_to_live_button(st), |el| {
                            el.child(button(
                                SharedString::from(format!("p-{instance_id}-live")),
                                t(lang, "player.jumpToLive"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::JumpToLive,
                                        cx,
                                    );
                                }),
                            ))
                        })
                        .child(
                            button(
                                SharedString::from(format!("p-{instance_id}-chat-popout")),
                                t(lang, "player.chatPopout"),
                                if chat_popup_open {
                                    ButtonVariant::Selected
                                } else {
                                    ButtonVariant::Default
                                },
                                chat_popout_disabled,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.open_chat_popup(instance_id, vid_for_popout.clone(), cx);
                                }),
                            )
                            .tooltip(text_tooltip(t(lang, chat_popout_tooltip_key), theme)),
                        )
                        .child(
                            button(
                                SharedString::from(format!("p-{instance_id}-fb")),
                                t(lang, "player.frameBack"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::FrameBackStep,
                                        cx,
                                    );
                                }),
                            )
                            .tooltip(text_tooltip(t(lang, "player.frameBack.tooltip"), theme)),
                        )
                        .child(
                            button(
                                SharedString::from(format!("p-{instance_id}-ff")),
                                t(lang, "player.frameForward"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::FrameStep,
                                        cx,
                                    );
                                }),
                            )
                            .tooltip(text_tooltip(t(lang, "player.frameForward.tooltip"), theme)),
                        )
                        .child(
                            button(
                                SharedString::from(format!("p-{instance_id}-vdown")),
                                format!("{} -10", t(lang, "player.volume")),
                                ButtonVariant::Ghost,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::Volume { value: vol_down },
                                        cx,
                                    );
                                }),
                            )
                            .tooltip(text_tooltip(t(lang, "player.volumeDown.tooltip"), theme)),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .text_xs()
                                .text_color(theme.fg)
                                .child(format!("{vol_pct}%")),
                        )
                        .child(
                            button(
                                SharedString::from(format!("p-{instance_id}-vup")),
                                "+10",
                                ButtonVariant::Ghost,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::Volume { value: vol_up },
                                        cx,
                                    );
                                }),
                            )
                            .tooltip(text_tooltip(t(lang, "player.volumeUp.tooltip"), theme)),
                        ),
                )
        });

        let mut card = div()
            .id(("ytb-player-card", instance_id as usize))
            .min_w_0()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            // タイトル + 状態バッジ + チャンネル購読
            .child(card_header)
            // 自前シークバーと旧トランスポート行（ytb-player では再生窓側へ集約するため mpv のみ表示）
            .when_some(mpv_transport_block, |el, block| el.child(block))
            // 再生設定とセレクタ（ytb-player では再生窓側へ集約するため mpv のみ表示）
            .when(is_mpv, |el| {
                el.child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when_some(speed_row, |el, row| el.child(row))
                        .when_some(selectors_row, |el, row| el.child(row)),
                )
            })
            // ウィンドウと補助操作（前面化・スクショ・リンクコピー・概要欄・拡張アクション）
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(button(
                                SharedString::from(format!("p-{instance_id}-focus")),
                                t(lang, "player.focus"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::FocusWindow,
                                        cx,
                                    );
                                }),
                            ))
                            .when(is_mpv, |el| {
                                el.child(button(
                                    SharedString::from(format!("p-{instance_id}-shot")),
                                    t(lang, "player.screenshot"),
                                    ButtonVariant::Default,
                                    false,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.take_screenshot(instance_id, cx);
                                    }),
                                ))
                            })
                            .when(is_mpv, |el| {
                                el.child(button(
                                    SharedString::from(format!("p-{instance_id}-copy")),
                                    t(lang, "player.copyLink"),
                                    ButtonVariant::Default,
                                    false,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.copy_player_link(instance_id, cx);
                                    }),
                                ))
                            })
                            .child(
                                button(
                                    SharedString::from(format!("p-{instance_id}-desc")),
                                    if entry.desc_open {
                                        t(lang, "player.desc.close")
                                    } else {
                                        t(lang, "player.desc.open")
                                    },
                                    if entry.desc_open {
                                        ButtonVariant::Selected
                                    } else {
                                        ButtonVariant::Default
                                    },
                                    false,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_description(instance_id, cx);
                                    }),
                                )
                                .tooltip(text_tooltip(t(lang, "player.desc.tooltip"), theme)),
                            ),
                    )
                    .child(extra_actions_row),
            );

        if entry.desc_open {
            card = card.child(self.render_desc_panel(instance_id, entry, cx));
        }

        if entry.related.open {
            let source = ContextMenuSource::RelatedPanel { instance_id };

            let e_play = cx.entity().clone();
            let e_block = cx.entity().clone();
            let e_fav = cx.entity().clone();
            let e_pl_menu = cx.entity().clone();
            let e_ctx = cx.entity().clone();
            let e_wl = cx.entity().clone();
            let e_qadd = cx.entity().clone();
            let e_qnext = cx.entity().clone();
            let e_lw = cx.entity().clone();
            let e_hover = cx.entity().clone();

            let related_actions_placement = if narrow_card {
                crate::components::video_row::ActionsPlacement::FullWidthBelow
            } else {
                crate::components::video_row::ActionsPlacement::Below
            };
            let callbacks = RelatedPanelCallbacks {
                on_play: Rc::new(move |vid, _, cx| {
                    e_play.update(cx, |this, cx| this.play_related_video(vid, cx));
                }),
                on_block: Rc::new(move |ch_id, ch_title, _, cx| {
                    e_block.update(cx, |this, cx| {
                        this.block_related_channel(instance_id, ch_id, ch_title, cx);
                    });
                }),
                on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                    e_fav.update(cx, |this, cx| {
                        this.toggle_favorite_for_source(source, video, faved, cx);
                    });
                }),
                on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                    e_pl_menu.update(cx, |this, cx| {
                        this.toggle_video_context_menu_from_button(
                            trigger_key,
                            video,
                            (x, y),
                            source,
                            win,
                            cx,
                        );
                    });
                }),
                on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                    e_ctx.update(cx, |this, cx| {
                        this.open_video_context_menu(video, x, y, source, win, cx);
                    });
                }),
                on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                    e_wl.update(cx, |this, cx| {
                        this.toggle_watch_later_for_source(source, video, wl, cx);
                    });
                }),
                on_queue_add: Rc::new(move |video, _, cx| {
                    e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
                }),
                on_queue_play_next: Rc::new(move |video, _, cx| {
                    e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
                }),
                on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                    e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
                }),
                on_hover: Rc::new(move |vid, hovered, _, cx| {
                    e_hover.update(cx, |this, _| this.handle_video_row_hover(&vid, hovered));
                }),
            };

            let list_el = if !entry.related.loading && !entry.related.items.is_empty() {
                let item_count = entry.related.items.len();
                let scroll_handle = entry.related.scroll_handle.clone();
                let row_height = related_panel_row_height(related_actions_placement, self.density);
                let list_height = related_panel_list_height(item_count, row_height);
                let vlist = virtual_list(
                    ("ytb-related-virtual-list", instance_id as usize),
                    item_count,
                    row_height,
                    &scroll_handle,
                    cx,
                    move |this, range, window, cx| {
                        let (total, visible_end, should_fetch) = {
                            let Some(entry) = this.cards.get(&instance_id) else {
                                return Vec::new();
                            };
                            let total = entry.related.items.len();
                            let visible_end = range.end.min(total);
                            let should_fetch = if range.start < visible_end {
                                entry.related.prefetch_guard.should_prefetch(
                                    range.start..visible_end,
                                    RELATED_PREFETCH_BUCKET_SIZE,
                                )
                            } else {
                                false
                            };
                            (total, visible_end, should_fetch)
                        };
                        if range.start < visible_end && should_fetch {
                            let visible_range = range.start..visible_end;
                            let covered = prefetch_window_for_visible(
                                total,
                                visible_range.start,
                                visible_range.len(),
                                RELATED_THUMB_PREFETCH_WINDOW,
                            );
                            if let Some(entry_mut) = this.cards.get_mut(&instance_id) {
                                entry_mut.related.prefetch_guard.record(
                                    visible_range.clone(),
                                    RELATED_PREFETCH_BUCKET_SIZE,
                                    covered,
                                );
                            }
                            let anchor = visible_range.start;
                            let visible_count = visible_range.len();
                            let entity = cx.entity().clone();
                            window.defer(cx, move |_, cx| {
                                entity.update(cx, |view, cx| {
                                    view.ensure_related_thumbnails_around(
                                        instance_id,
                                        anchor,
                                        visible_count,
                                        cx,
                                    );
                                });
                            });
                        }

                        let Some(entry) = this.cards.get(&instance_id) else {
                            return Vec::new();
                        };
                        let active_trigger = match this.context_menu.target().map(|t| &t.trigger) {
                            Some(ContextMenuTrigger::ActionButton(k)) => Some(k.as_str()),
                            _ => None,
                        };
                        let selected_row = this.selected_related_row_for_instance(instance_id);
                        let cur_metrics = this.density.metrics();
                        let cur_theme = this.theme;
                        let cur_lang = this.lang;
                        let mut out = Vec::with_capacity(visible_end.saturating_sub(range.start));
                        for idx in range.start..visible_end {
                            if let Some(item) = entry.related.items.get(idx) {
                                out.push(render_related_row(
                                    instance_id,
                                    idx,
                                    item,
                                    &entry.related,
                                    &this.image_cache,
                                    &this.thumbs,
                                    &this.live_wait_ids,
                                    active_trigger,
                                    selected_row == Some(idx),
                                    related_actions_placement,
                                    row_height,
                                    cur_metrics,
                                    cur_theme,
                                    cur_lang,
                                    &callbacks,
                                ));
                            }
                        }
                        out
                    },
                )
                .size_full();

                let content_el: AnyElement = if let (Some(sb), Some(pane)) =
                    (entry.related.scrollbar.clone(), entry.related.pane.clone())
                {
                    let source = ScrollbarSource::Uniform(scroll_handle);
                    wrap_scroll_size_full(
                        vlist,
                        ("ytb-related-list-scrollbar", instance_id as usize),
                        source,
                        sb,
                        pane,
                        theme,
                        Some(self.autoscroll_bind(
                            ScrollTargetKey::RelatedPanel(u64::from(instance_id)),
                            cx,
                        )),
                        cx,
                    )
                    .into_any_element()
                } else {
                    vlist.into_any_element()
                };

                Some(
                    div()
                        .w_full()
                        .h(px(list_height))
                        .child(content_el)
                        .into_any_element(),
                )
            } else {
                None
            };

            card = card.child(render_related_panel(
                instance_id,
                &entry.related,
                list_el,
                theme,
                lang,
            ));
        }

        if chat_open {
            card = card.child(self.render_chat_panel(instance_id, &st.video_id, cx));
        }

        card
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Language;

    /// PL-I18N-01: プレイヤー状態バッジ 5 種が JA/EN 双方で定義済み・非空・相互に異なる。
    #[test]
    fn pl_i18n_01_play_status_badges_localized() {
        let statuses = [
            PlayStatus::Idle,
            PlayStatus::Playing,
            PlayStatus::Paused,
            PlayStatus::Buffering,
            PlayStatus::Ended,
        ];
        let mut ja_labels = std::collections::HashSet::new();
        let mut en_labels = std::collections::HashSet::new();
        for status in statuses {
            let key = play_status_label_key(status);
            let ja = t(Language::Ja, key);
            let en = t(Language::En, key);
            assert!(!ja.is_empty() && ja != key, "missing ja key {key}");
            assert!(!en.is_empty() && en != key, "missing en key {key}");
            assert_ne!(ja, en, "ja and en label should differ for {key}");
            assert!(ja_labels.insert(ja), "duplicate ja label for {key}");
            assert!(en_labels.insert(en), "duplicate en label for {key}");
        }
    }
}
