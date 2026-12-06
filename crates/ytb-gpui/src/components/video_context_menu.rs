//! 動画行のコンテキストメニューとプレイリスト追加メニューの共有部品
//! （`VideoContextMenu.svelte`・`VideoActionsMenu.svelte` 準拠）。
//!
//! シェルに単一インスタンスのみ保持し、行の右クリックと「＋」ボタンの双方で共用する。

use gpui::{div, prelude::*, px, App, Entity, IntoElement, MouseButton, SharedString, Window};
use ytb_core::model::{Playlist, VideoRef};

use crate::components::text_input::TextInput;
use crate::i18n::{t, Language};
use crate::logic::context_menu::{context_menu_max_height, context_menu_pos, CTX_MENU_WIDTH};
use crate::theme::Theme;

/// メニューを開いた起点種別（同一「＋」ボタン再クリックでのトグル閉鎖判定に使う）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuTrigger {
    RowRightClick,
    ActionButton(String),
}

/// メニューを開いた呼び出し元パネル（追加・新規作成後の再同期先を特定する）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMenuSource {
    RelatedPanel { instance_id: u32 },
    Feed,
    Search,
}

/// 現在開いているコンテキストメニューの対象情報。
#[derive(Clone, Debug)]
pub struct VideoContextMenuTarget {
    pub video: VideoRef,
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub trigger: ContextMenuTrigger,
    pub source: ContextMenuSource,
}

/// シェル全体で 1 つだけ保持する共有コンテキストメニュー状態。
pub struct VideoContextMenuState {
    pub target: Option<VideoContextMenuTarget>,
    pub input: Entity<TextInput>,
    pub submitting: bool,
    /// メニューを開く・閉じるたびに単調増加するセッション世代（進行中送信による別セッション閉鎖防止）。
    pub session_gen: u64,
}

impl VideoContextMenuState {
    pub fn new(input: Entity<TextInput>) -> Self {
        Self {
            target: None,
            input,
            submitting: false,
            session_gen: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    pub fn is_triggered_by(&self, trigger_key: &str) -> bool {
        matches!(
            self.target.as_ref().map(|t| &t.trigger),
            Some(ContextMenuTrigger::ActionButton(k)) if k == trigger_key
        )
    }

    /// 右クリックなどから指定位置へメニューを開く（既に開いていても対象を差し替える）。
    ///
    /// UI 層では内部 `TextInput` と MS-IME 未確定状態の初期化を漏らさないよう直接呼ばず、
    /// `ShellView::open_video_context_menu` 等の開閉ヘルパ経由で開くこと。
    pub fn open_at(
        &mut self,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        trigger: ContextMenuTrigger,
        source: ContextMenuSource,
    ) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.target = Some(VideoContextMenuTarget {
            video,
            anchor_x,
            anchor_y,
            trigger,
            source,
        });
    }

    /// 「＋」ボタンからのトグル開閉。同一トリガー再クリックなら閉じて `false`、
    /// 別トリガーまたは閉鎖中なら開いて `true` を返す。
    ///
    /// UI 層では内部 `TextInput` と MS-IME 未確定状態の初期化を漏らさないよう直接呼ばず、
    /// `ShellView::toggle_video_context_menu_from_button` 等の開閉ヘルパ経由で呼ぶこと。
    pub fn toggle_from_button(
        &mut self,
        trigger_key: String,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
    ) -> bool {
        if self.is_triggered_by(&trigger_key) {
            self.close();
            return false;
        }
        self.open_at(
            video,
            anchor_x,
            anchor_y,
            ContextMenuTrigger::ActionButton(trigger_key),
            source,
        );
        true
    }

    /// メニューを閉じる。
    ///
    /// UI 層では内部 `TextInput` と MS-IME 未確定状態の初期化を漏らさないよう直接呼ばず、
    /// `ShellView::close_video_context_menu` 等の閉鎖ヘルパ経由で閉じること。
    pub fn close(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.target = None;
    }
}

/// 検索結果全体が新クエリへ置換された際にコンテキストメニューを閉じるべきかを判定する。
pub fn should_close_context_menu_on_search_reset(target: Option<&VideoContextMenuTarget>) -> bool {
    matches!(target.map(|t| t.source), Some(ContextMenuSource::Search))
}

/// 指定チャンネルのブロック完了時にコンテキストメニューを閉じるべきかを判定する。
pub fn should_close_context_menu_on_channel_block(
    target: Option<&VideoContextMenuTarget>,
    blocked_channel_id: &str,
) -> bool {
    target.and_then(|t| t.video.channel_id.as_deref()) == Some(blocked_channel_id)
}

/// 引数なしコンテキストメニューコールバック型。
pub type MenuActionCallback = Box<dyn Fn(&mut Window, &mut App) + 'static>;
/// 既存プレイリスト選択コールバック型。
pub type MenuSelectPlaylistCallback = Box<dyn Fn(i64, String, &mut Window, &mut App) + 'static>;

/// コンテキストメニューの操作コールバック群。
pub struct VideoContextMenuCallbacks {
    pub on_select_playlist: MenuSelectPlaylistCallback,
    pub on_create_and_add: MenuActionCallback,
}

/// 共有 `VideoContextMenu` オーバーレイを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_video_context_menu(
    target: &VideoContextMenuTarget,
    playlists: &[Playlist],
    input: Entity<TextInput>,
    input_non_empty: bool,
    submitting: bool,
    viewport_w: f32,
    viewport_h: f32,
    theme: Theme,
    lang: Language,
    callbacks: VideoContextMenuCallbacks,
) -> impl IntoElement {
    let pos = context_menu_pos(target.anchor_x, target.anchor_y, viewport_w, viewport_h);
    let max_h = context_menu_max_height(pos.y, viewport_h).max(120.0);

    let on_select = std::rc::Rc::new(callbacks.on_select_playlist);
    let on_create = callbacks.on_create_and_add;

    // 既存プレイリスト一覧（内側スクロール）
    let mut list_box = div()
        .id("ytb-vctx-list")
        .flex()
        .flex_col()
        .gap_0p5()
        .max_h(px((max_h - 56.0).max(60.0)))
        .overflow_y_scroll();

    if playlists.is_empty() {
        list_box = list_box.child(
            div()
                .px_2()
                .py_1p5()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "library.playlist.none").to_string()),
        );
    } else {
        for pl in playlists {
            let pl_id = pl.id;
            let pl_name = pl.name.clone();
            let label = format!("{}（{}）", pl.name, pl.item_count);
            let mut item = div()
                .id(SharedString::from(format!("ytb-vctx-pl-{pl_id}")))
                .px_2()
                .py_1p5()
                .rounded_sm()
                .text_xs()
                .text_color(theme.fg)
                .overflow_hidden()
                .whitespace_nowrap()
                .child(label);
            if submitting {
                item = item.opacity(0.5);
            } else {
                let cb = std::rc::Rc::clone(&on_select);
                item = item
                    .cursor_pointer()
                    .hover(move |s| s.bg(theme.bg_subtle))
                    .on_click(move |_, win, cx| cb(pl_id, pl_name.clone(), win, cx));
            }
            list_box = list_box.child(item);
        }
    }

    // 下部新規作成行
    let create_disabled = !input_non_empty || submitting;
    let mut create_btn = div()
        .id("ytb-vctx-create-add")
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg_button)
        .text_xs()
        .whitespace_nowrap()
        .flex_shrink_0()
        .text_color(if create_disabled {
            theme.fg_muted
        } else {
            theme.fg
        })
        .child(t(lang, "library.playlist.createAdd").to_string());
    if create_disabled {
        create_btn = create_btn.opacity(0.5);
    } else {
        create_btn = create_btn
            .cursor_pointer()
            .hover(move |s| s.bg(theme.bg_hover))
            .on_click(move |_, win, cx| on_create(win, cx));
    }

    // パネル自体のみを絶対配置し、メニュー外クリック閉鎖はシェル側の root ハンドラへ委ねる
    // （別行の「＋」ボタンや右クリックへ 1 クリックで切り替えられ、同一「＋」再クリックでトグル閉鎖できる）
    div()
        .id("ytb-vctx-panel")
        .absolute()
        .left(px(pos.x))
        .top(px(pos.y))
        .w(px(CTX_MENU_WIDTH))
        .max_h(px(max_h))
        .p_1p5()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_1()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(list_box)
        .child(
            div()
                .pt_1p5()
                .border_t_1()
                .border_color(theme.border_row)
                .flex()
                .items_center()
                .gap_1()
                .child(div().flex_1().min_w_0().child(input))
                .child(create_btn),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target(
        source: ContextMenuSource,
        channel_id: Option<&str>,
    ) -> VideoContextMenuTarget {
        VideoContextMenuTarget {
            video: VideoRef {
                video_id: "dQw4w9WgXcQ".to_string(),
                title: "Sample".to_string(),
                channel_id: channel_id.map(str::to_string),
                channel_title: Some("Ch".to_string()),
                thumbnail_url: None,
            },
            anchor_x: 100.0,
            anchor_y: 200.0,
            trigger: ContextMenuTrigger::RowRightClick,
            source,
        }
    }

    /// VCM-01: 新規検索の適用時は Search 起点のメニューのみ閉じ、他ソース起点は維持する。
    #[test]
    fn vcm_01_search_reset_closes_only_search_source() {
        let search_t = sample_target(ContextMenuSource::Search, Some("UC1"));
        let feed_t = sample_target(ContextMenuSource::Feed, Some("UC1"));
        let related_t = sample_target(
            ContextMenuSource::RelatedPanel { instance_id: 1 },
            Some("UC1"),
        );

        assert!(should_close_context_menu_on_search_reset(Some(&search_t)));
        assert!(!should_close_context_menu_on_search_reset(Some(&feed_t)));
        assert!(!should_close_context_menu_on_search_reset(Some(&related_t)));
        assert!(!should_close_context_menu_on_search_reset(None));
    }

    /// VCM-02: チャンネルブロック時は一致チャンネルを対象とするメニューのみ閉じる。
    #[test]
    fn vcm_02_channel_block_closes_only_matching_channel() {
        let matched = sample_target(ContextMenuSource::Search, Some("UC_BLOCK"));
        let other = sample_target(ContextMenuSource::Search, Some("UC_OTHER"));
        let no_ch = sample_target(ContextMenuSource::Search, None);

        assert!(should_close_context_menu_on_channel_block(
            Some(&matched),
            "UC_BLOCK"
        ));
        assert!(!should_close_context_menu_on_channel_block(
            Some(&other),
            "UC_BLOCK"
        ));
        assert!(!should_close_context_menu_on_channel_block(
            Some(&no_ch),
            "UC_BLOCK"
        ));
        assert!(!should_close_context_menu_on_channel_block(
            None, "UC_BLOCK"
        ));
    }
}
