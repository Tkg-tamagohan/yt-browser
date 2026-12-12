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
    Library,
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

/// `ShellView` の調停ヘルパ（`shell/overlays.rs`）のみが生成して渡す状態変更ガード。
///
/// `pages/*` や他モジュールから `VideoContextMenuState` の開閉メソッドを直接呼ぶことを防ぐ。
#[derive(Debug)]
pub struct OverlayMutationGuard {
    _private: (),
}

impl OverlayMutationGuard {
    #[doc(hidden)]
    pub const fn new_for_shell_overlay() -> Self {
        Self { _private: () }
    }
}

/// シェル全体で 1 つだけ保持する共有コンテキストメニュー状態。
pub struct VideoContextMenuState {
    target: Option<VideoContextMenuTarget>,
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

    pub fn target(&self) -> Option<&VideoContextMenuTarget> {
        self.target.as_ref()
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
        _guard: &OverlayMutationGuard,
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
        guard: &OverlayMutationGuard,
        trigger_key: String,
        video: VideoRef,
        anchor_x: f32,
        anchor_y: f32,
        source: ContextMenuSource,
    ) -> bool {
        if self.is_triggered_by(&trigger_key) {
            self.close(guard);
            return false;
        }
        self.open_at(
            guard,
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
    pub fn close(&mut self, _guard: &OverlayMutationGuard) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.target = None;
    }
}

/// 検索結果全体が新クエリへ置換された際にコンテキストメニューを閉じるべきかを判定する。
pub fn should_close_context_menu_on_search_reset(target: Option<&VideoContextMenuTarget>) -> bool {
    matches!(target.map(|t| t.source), Some(ContextMenuSource::Search))
}

/// 指定チャンネルのブロック完了時にコンテキストメニューを閉じるべきかを判定する。
///
/// チャンネルブロックは `/`・`/feed`・`/search` の一覧から該当チャンネル動画を除外する一方、
/// `/library`（ローカル履歴・お気に入り・あとで見る・横断検索）の行は除外しないため、
/// `ContextMenuSource::Library` 起点のメニューは維持する。
pub fn should_close_context_menu_on_channel_block(
    target: Option<&VideoContextMenuTarget>,
    blocked_channel_id: &str,
) -> bool {
    target.is_some_and(|t| {
        t.source != ContextMenuSource::Library
            && t.video.channel_id.as_deref() == Some(blocked_channel_id)
    })
}

/// `/feed` の先頭ページ再取得（`apply_reload`）完了時にコンテキストメニューを閉じるべきかを判定する。
///
/// フィルタ条件が変化した（`!same_filter`）場合は `ContextMenuSource::Feed` 起点のメニューを無条件に閉じる。
/// 同一フィルタの差分マージ更新（`same_filter == true`）では、対象動画が更新後一覧に現存する場合のみ
/// 編集継続（MS-IME 入力含む）のため維持し、対象動画が消滅している場合（全件既読化やフィルタ除外など）は閉じる。
/// `ContextMenuSource::Feed` 以外の他画面起点メニューは維持する。
pub fn should_close_context_menu_on_feed_reload(
    target: Option<&VideoContextMenuTarget>,
    same_filter: bool,
    is_video_present: impl FnOnce(&str) -> bool,
) -> bool {
    let Some(target) = target else {
        return false;
    };
    if target.source != ContextMenuSource::Feed {
        return false;
    }
    if !same_filter {
        return true;
    }
    !is_video_present(&target.video.video_id)
}

/// `/feed` で購読解除やカテゴリ変更により特定チャンネルの動画が一覧から即時除外された際に、
/// コンテキストメニューを閉じるべきかを判定する。
///
/// `ContextMenuSource::Feed` 起点かつ除外チャンネルに属する動画を対象としている場合のみ閉じる。
/// 他画面（`Search`・`RelatedPanel`）起点、別チャンネル、またはチャンネル未設定の対象は維持する。
pub fn should_close_context_menu_on_feed_channel_removal(
    target: Option<&VideoContextMenuTarget>,
    removed_channel_id: &str,
) -> bool {
    matches!(
        target,
        Some(t)
            if t.source == ContextMenuSource::Feed
                && t.video.channel_id.as_deref() == Some(removed_channel_id)
    )
}

/// `/feed` で個別既読化（`feed_mark_read`・`feed_play_item`）が適用された際に、
/// コンテキストメニューを閉じるべきかを判定する。
///
/// 未読のみ表示（`unread_only == true`）では既読化した動画行が一覧から即時除去されるため、
/// `ContextMenuSource::Feed` 起点かつ対象 `video_id` が一致するメニューを閉じる。
/// `unread_only == false` のときは動画行が一覧に残るため維持し、他画面起点や別動画のメニューも維持する。
pub fn should_close_context_menu_on_feed_read(
    target: Option<&VideoContextMenuTarget>,
    video_id: &str,
    unread_only: bool,
) -> bool {
    unread_only
        && matches!(
            target,
            Some(t) if t.source == ContextMenuSource::Feed && t.video.video_id == video_id
        )
}

/// `/library` のバックグラウンド再読込（`apply_history_initial`・`apply_favorites`・`apply_watch_later`・
/// `apply_search`）完了時にコンテキストメニューを閉じるべきかを判定する。
///
/// - 対象サブタブが表示中でない（`!active_sub_tab_matches`）、または他画面起点（`!= Library`）なら維持する。
/// - 検索条件が変化した（`!same_filter`）場合は無条件に閉じる。
/// - 同一条件の再読込（`same_filter == true`）では更新後一覧に対象 `video_id` が現存すれば維持し、
///   消滅している場合のみ閉じる。
pub fn should_close_context_menu_on_library_reload(
    target: Option<&VideoContextMenuTarget>,
    active_sub_tab_matches: bool,
    same_filter: bool,
    is_video_present: impl FnOnce(&str) -> bool,
) -> bool {
    if !active_sub_tab_matches {
        return false;
    }
    let Some(target) = target else {
        return false;
    };
    if target.source != ContextMenuSource::Library {
        return false;
    }
    if !same_filter {
        return true;
    }
    !is_video_present(&target.video.video_id)
}

/// `/library` でサブタブ切替または表示中タブの全件クリア（横断検索エラー・空クエリ化等）が
/// 行われた際にコンテキストメニューを閉じるべきかを判定する。
///
/// `ContextMenuSource::Library` 起点のメニューのみ閉じ、他画面起点メニューは維持する。
pub fn should_close_context_menu_on_library_reset(target: Option<&VideoContextMenuTarget>) -> bool {
    matches!(target.map(|t| t.source), Some(ContextMenuSource::Library))
}

/// `/library` で個別項目削除（履歴削除・お気に入り解除・あとで見る解除）が行われた際に、
/// コンテキストメニューを閉じるべきかを判定する。
///
/// `ContextMenuSource::Library` 起点かつ削除対象 `video_id` に一致するメニューのみ閉じ、
/// 他画面起点や別動画のメニューは維持する。
pub fn should_close_context_menu_on_library_item_removal(
    target: Option<&VideoContextMenuTarget>,
    removed_video_id: &str,
) -> bool {
    matches!(
        target,
        Some(t) if t.source == ContextMenuSource::Library && t.video.video_id == removed_video_id
    )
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

    /// VCM-02: チャンネルブロック時は影響を受ける画面（`/`・`/feed`・`/search`）の一致チャンネルのみ閉じ、
    /// ブロック除外対象外の `/library` 起点メニューは維持する。
    #[test]
    fn vcm_02_channel_block_closes_only_matching_channel() {
        let matched = sample_target(ContextMenuSource::Search, Some("UC_BLOCK"));
        let lib_matched = sample_target(ContextMenuSource::Library, Some("UC_BLOCK"));
        let other = sample_target(ContextMenuSource::Search, Some("UC_OTHER"));
        let no_ch = sample_target(ContextMenuSource::Search, None);

        assert!(should_close_context_menu_on_channel_block(
            Some(&matched),
            "UC_BLOCK"
        ));
        assert!(!should_close_context_menu_on_channel_block(
            Some(&lib_matched),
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

    /// VCM-03: `/feed` の先頭再取得時はフィルタ変更で Feed 起点メニューを無条件に閉じ、
    /// 同一フィルタ更新時は対象動画が一覧から消滅した場合のみ閉じ、他ソース起点は常に維持する。
    #[test]
    fn vcm_03_feed_reload_closes_on_filter_change_or_missing_video() {
        let feed_t = sample_target(ContextMenuSource::Feed, Some("UC1"));
        let search_t = sample_target(ContextMenuSource::Search, Some("UC1"));
        let related_t = sample_target(
            ContextMenuSource::RelatedPanel { instance_id: 2 },
            Some("UC1"),
        );

        // フィルタ切替（same_filter == false）: Feed 起点は動画残存有無を問わず閉じる
        let mut probed = false;
        assert!(should_close_context_menu_on_feed_reload(
            Some(&feed_t),
            false,
            |_| {
                probed = true;
                true
            }
        ));
        assert!(!probed, "フィルタ切替時は一覧走査を不要に実行しないこと");

        // フィルタ切替でも他画面起点・未開は維持する
        assert!(!should_close_context_menu_on_feed_reload(
            Some(&search_t),
            false,
            |_| false
        ));
        assert!(!should_close_context_menu_on_feed_reload(
            Some(&related_t),
            false,
            |_| false
        ));
        assert!(!should_close_context_menu_on_feed_reload(
            None,
            false,
            |_| { false }
        ));

        // 同一フィルタ更新（same_filter == true）: 対象動画が残存すれば維持、消滅すれば閉じる
        let present_ids = ["otherVideo01", "dQw4w9WgXcQ", "otherVideo02"];
        assert!(!should_close_context_menu_on_feed_reload(
            Some(&feed_t),
            true,
            |vid| present_ids.contains(&vid)
        ));
        let other_only_ids = ["otherVideo01", "otherVideo02"];
        assert!(should_close_context_menu_on_feed_reload(
            Some(&feed_t),
            true,
            |vid| other_only_ids.contains(&vid)
        ));
        assert!(should_close_context_menu_on_feed_reload(
            Some(&feed_t),
            true,
            |_| false
        ));

        // 同一フィルタ更新で対象が一覧に無くても他画面起点・未開は維持する
        assert!(!should_close_context_menu_on_feed_reload(
            Some(&search_t),
            true,
            |_| false
        ));
        assert!(!should_close_context_menu_on_feed_reload(
            Some(&related_t),
            true,
            |_| false
        ));
        assert!(!should_close_context_menu_on_feed_reload(
            None,
            true,
            |_| { false }
        ));
    }

    /// VCM-04: `/feed` でのチャンネル除外時は Feed 起点かつ一致チャンネルのメニューのみ閉じる。
    #[test]
    fn vcm_04_feed_channel_removal_closes_only_feed_matching_channel() {
        let feed_match = sample_target(ContextMenuSource::Feed, Some("UC_RM"));
        let feed_other = sample_target(ContextMenuSource::Feed, Some("UC_KEEP"));
        let feed_none = sample_target(ContextMenuSource::Feed, None);
        let search_match = sample_target(ContextMenuSource::Search, Some("UC_RM"));
        let related_match = sample_target(
            ContextMenuSource::RelatedPanel { instance_id: 3 },
            Some("UC_RM"),
        );

        assert!(should_close_context_menu_on_feed_channel_removal(
            Some(&feed_match),
            "UC_RM"
        ));
        assert!(!should_close_context_menu_on_feed_channel_removal(
            Some(&feed_other),
            "UC_RM"
        ));
        assert!(!should_close_context_menu_on_feed_channel_removal(
            Some(&feed_none),
            "UC_RM"
        ));
        assert!(!should_close_context_menu_on_feed_channel_removal(
            Some(&search_match),
            "UC_RM"
        ));
        assert!(!should_close_context_menu_on_feed_channel_removal(
            Some(&related_match),
            "UC_RM"
        ));
        assert!(!should_close_context_menu_on_feed_channel_removal(
            None, "UC_RM"
        ));
    }

    /// VCM-05: `/feed` の個別既読化は `unread_only == true` かつ Feed 起点かつ一致 video_id のみ閉じる。
    #[test]
    fn vcm_05_feed_read_closes_only_feed_matching_video_when_unread_only() {
        let feed_t = sample_target(ContextMenuSource::Feed, Some("UC1"));
        let search_t = sample_target(ContextMenuSource::Search, Some("UC1"));
        let related_t = sample_target(
            ContextMenuSource::RelatedPanel { instance_id: 4 },
            Some("UC1"),
        );

        // unread_only == true: Feed 起点かつ一致 video_id のみ閉じる
        assert!(should_close_context_menu_on_feed_read(
            Some(&feed_t),
            "dQw4w9WgXcQ",
            true
        ));
        assert!(!should_close_context_menu_on_feed_read(
            Some(&feed_t),
            "otherVideo01",
            true
        ));
        assert!(!should_close_context_menu_on_feed_read(
            Some(&search_t),
            "dQw4w9WgXcQ",
            true
        ));
        assert!(!should_close_context_menu_on_feed_read(
            Some(&related_t),
            "dQw4w9WgXcQ",
            true
        ));
        assert!(!should_close_context_menu_on_feed_read(
            None,
            "dQw4w9WgXcQ",
            true
        ));

        // unread_only == false: 動画行が一覧に残るため維持する
        assert!(!should_close_context_menu_on_feed_read(
            Some(&feed_t),
            "dQw4w9WgXcQ",
            false
        ));
    }

    /// VCM-06: `/library` の一覧置換・サブタブ切替・個別削除は `ContextMenuSource::Library` のみ閉じる。
    #[test]
    fn vcm_06_library_reset_and_item_removal_close_only_library_target() {
        let lib_t = sample_target(ContextMenuSource::Library, Some("UC1"));
        let feed_t = sample_target(ContextMenuSource::Feed, Some("UC1"));
        let search_t = sample_target(ContextMenuSource::Search, Some("UC1"));
        let related_t = sample_target(
            ContextMenuSource::RelatedPanel { instance_id: 5 },
            Some("UC1"),
        );

        assert!(should_close_context_menu_on_library_reset(Some(&lib_t)));
        assert!(!should_close_context_menu_on_library_reset(Some(&feed_t)));
        assert!(!should_close_context_menu_on_library_reset(Some(&search_t)));
        assert!(!should_close_context_menu_on_library_reset(Some(
            &related_t
        )));
        assert!(!should_close_context_menu_on_library_reset(None));

        assert!(should_close_context_menu_on_library_item_removal(
            Some(&lib_t),
            "dQw4w9WgXcQ"
        ));
        assert!(!should_close_context_menu_on_library_item_removal(
            Some(&lib_t),
            "otherVideo01"
        ));
        assert!(!should_close_context_menu_on_library_item_removal(
            Some(&feed_t),
            "dQw4w9WgXcQ"
        ));
        assert!(!should_close_context_menu_on_library_item_removal(
            Some(&search_t),
            "dQw4w9WgXcQ"
        ));
        assert!(!should_close_context_menu_on_library_item_removal(
            Some(&related_t),
            "dQw4w9WgXcQ"
        ));
        assert!(!should_close_context_menu_on_library_item_removal(
            None,
            "dQw4w9WgXcQ"
        ));

        // バックグラウンド再読込: 非表示サブタブ更新時は維持、表示中サブタブは条件変化または対象消滅時のみ閉じる
        assert!(!should_close_context_menu_on_library_reload(
            Some(&lib_t),
            false,
            false,
            |_| false
        ));
        assert!(should_close_context_menu_on_library_reload(
            Some(&lib_t),
            true,
            false,
            |_| true
        ));
        assert!(!should_close_context_menu_on_library_reload(
            Some(&lib_t),
            true,
            true,
            |vid| vid == "dQw4w9WgXcQ"
        ));
        assert!(should_close_context_menu_on_library_reload(
            Some(&lib_t),
            true,
            true,
            |_| false
        ));
        assert!(!should_close_context_menu_on_library_reload(
            Some(&feed_t),
            true,
            false,
            |_| false
        ));
    }
}
