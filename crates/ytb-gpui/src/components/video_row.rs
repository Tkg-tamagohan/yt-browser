//! 動画行の共有コンポーネント（`src/lib/VideoRow.svelte` 準拠）。
//!
//! 関連動画パネル・`/feed`・`/search`・`/library` の各画面で共用する。
//! サムネイルは `ImageCache` 経由で非同期取得し、失敗時は `mqdefault.jpg` へフォールバック、
//! 再失敗時は下地色のみを表示する。

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    div, img, prelude::*, px, AnyElement, App, ClickEvent, ElementId, FontWeight, IntoElement,
    MouseButton, MouseDownEvent, ObjectFit, RenderImage, SharedString, Window,
};

use crate::image_cache::ImageCache;
use crate::logic::video_actions::{fallback_thumbnail_url, initial_thumbnail_url};
use crate::theme::{DensityMetrics, Theme};

/// 失敗サムネイル URL キャッシュの最大件数（無制限増大を防ぐ有界上限）。
const MAX_FAILED_THUMB_URLS: usize = 2048;

/// サムネイル幅 3 系統（`comfortable` 時: 96 / 120 / 160px、`compact` 時: 72 / 90 / 120px）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThumbSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl ThumbSize {
    pub fn width_px(self, metrics: DensityMetrics) -> f32 {
        match self {
            Self::Sm => metrics.thumb_sm,
            Self::Md => metrics.thumb_md,
            Self::Lg => metrics.thumb_lg,
        }
    }

    /// 16:9 比率のサムネイル高さ（px）。
    pub fn height_px(self, metrics: DensityMetrics) -> f32 {
        (self.width_px(metrics) * 9.0 / 16.0).round()
    }
}

/// アクション群の配置位置。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionsPlacement {
    /// メタ情報の下段。
    #[default]
    Below,
    /// サムネイル＋メタ領域の下段（狭い幅向けに全幅折り返し）。
    FullWidthBelow,
    /// 行の右端（縦中央揃え）。
    Side,
}

/// サムネイル解決結果。
#[derive(Clone, Debug)]
pub enum ThumbResolve {
    /// キャッシュ済みで即時描画可能。
    Ready(Arc<RenderImage>),
    /// 未キャッシュのため非同期取得が必要。
    NeedsFetch {
        video_id: String,
        url: String,
        is_fallback: bool,
    },
    /// プライマリ・フォールバック双方が失敗済み（下地色のみ表示）。
    Failed,
}

/// 動画サムネイルの非同期取得状態（取得中重複抑止・失敗 URL 記録）を管理するトラッカー。
///
/// ポーリングを持たず、描画・一覧読込時のキャッシュミスでのみ取得タスクを起動するため
/// 待機時アイドル起床（`M5 == 0.0`）を阻害しない。
#[derive(Debug, Default)]
pub struct ThumbnailTracker {
    in_flight: HashSet<String>,
    failed: HashSet<String>,
}

impl ThumbnailTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// `ImageCache` と失敗履歴からサムネイルの描画・取得状態を解決する。
    pub fn resolve(
        &self,
        cache: &ImageCache,
        video_id: &str,
        thumbnail_url: Option<&str>,
    ) -> ThumbResolve {
        if !ytb_core::model::is_video_id(video_id) {
            return ThumbResolve::Failed;
        }
        let primary = initial_thumbnail_url(video_id, thumbnail_url);
        let fallback = fallback_thumbnail_url(video_id);

        if !self.failed.contains(&primary) {
            if let Some(img) = cache.get(&primary) {
                return ThumbResolve::Ready(img);
            }
            return ThumbResolve::NeedsFetch {
                video_id: video_id.to_string(),
                is_fallback: primary == fallback,
                url: primary,
            };
        }

        if primary != fallback && !self.failed.contains(&fallback) {
            if let Some(img) = cache.get(&fallback) {
                return ThumbResolve::Ready(img);
            }
            return ThumbResolve::NeedsFetch {
                video_id: video_id.to_string(),
                url: fallback,
                is_fallback: true,
            };
        }

        ThumbResolve::Failed
    }

    /// 指定 URL の取得開始を記録する。既に取得中なら `false` を返し二重起動を防ぐ。
    pub fn mark_in_flight(&mut self, url: &str) -> bool {
        if self.failed.contains(url) || self.in_flight.contains(url) {
            return false;
        }
        self.in_flight.insert(url.to_string());
        true
    }

    /// 取得成功時に in-flight 状態を解除する。
    pub fn finish_ok(&mut self, url: &str) {
        self.in_flight.remove(url);
    }

    /// 取得失敗時に in-flight を解除し、有界の失敗集合へ記録する。
    pub fn finish_err(&mut self, url: &str) {
        self.in_flight.remove(url);
        if self.failed.len() >= MAX_FAILED_THUMB_URLS && !self.failed.contains(url) {
            self.failed.clear();
        }
        self.failed.insert(url.to_string());
    }
}

/// `video_row` の描画プロパティ。
pub struct VideoRowProps {
    pub id: ElementId,
    pub title: SharedString,
    pub thumb: Option<Arc<RenderImage>>,
    pub thumb_size: ThumbSize,
    pub dimmed: bool,
    pub dense: bool,
    pub actions_placement: ActionsPlacement,
    pub selected: bool,
    /// 仮想リストの固定高行などでタイトルの最大行数をクランプする指定（`None` で無制限）。
    pub max_title_lines: Option<usize>,
    /// 外側ラッパで下罫線を描く場合に `video_row` 側の下罫線を抑止する。
    pub hide_bottom_border: bool,
    pub metrics: DensityMetrics,
    pub theme: Theme,
}

/// 行タイトルクリック時のコールバック型。
pub type RowClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
/// 行右クリック時のコールバック型。
pub type RowContextMenuCallback = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

/// `video_row` のスロット・コールバック群。
pub struct VideoRowSlots {
    pub leading: Option<AnyElement>,
    pub sub: AnyElement,
    pub actions: AnyElement,
    pub on_play: Option<RowClickCallback>,
    pub on_context_menu: Option<RowContextMenuCallback>,
}

/// 共有動画行要素を構築する。
pub fn video_row(props: VideoRowProps, slots: VideoRowSlots) -> impl IntoElement {
    let theme = props.theme;
    let thumb_w = props.thumb_size.width_px(props.metrics);
    let thumb_h = props.thumb_size.height_px(props.metrics);
    let gap = if props.dense {
        10.0
    } else {
        props.metrics.row_gap
    };
    let pad_y = if props.dense {
        6.0
    } else {
        props.metrics.row_pad_y
    };

    // 16:9 サムネイル（画像ありは Cover 描画、未取得・失敗時は下地色のみ）
    let mut thumb_box = div()
        .w(px(thumb_w))
        .h(px(thumb_h))
        .rounded(px(6.0))
        .bg(theme.bg_inset)
        .overflow_hidden()
        .flex_shrink_0();
    if let Some(render_img) = props.thumb {
        thumb_box = thumb_box.child(
            img(render_img)
                .w(px(thumb_w))
                .h(px(thumb_h))
                .rounded(px(6.0))
                .object_fit(ObjectFit::Cover),
        );
    }
    if props.dimmed {
        thumb_box = thumb_box.opacity(0.55);
    }

    // タイトル（on_play 指定時はクリック再生可能なボタン）
    let title_id = SharedString::from(format!("{}-title", props.id));
    let title_line_h = if props.dense { 16.0 } else { 19.0 };
    let title_el = if let Some(on_play) = slots.on_play {
        let mut btn = div()
            .id(title_id)
            .w_full()
            .text_color(theme.fg)
            .cursor_pointer()
            .hover(move |s| s.text_color(theme.accent_bright))
            .on_click(move |ev, win, cx| on_play(ev, win, cx))
            .child(props.title);
        if props.dense {
            btn = btn.text_xs().line_height(px(title_line_h));
        } else {
            btn = btn
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .line_height(px(title_line_h));
        }
        if let Some(lines) = props.max_title_lines {
            btn = btn
                .line_clamp(lines)
                .text_ellipsis()
                .max_h(px(title_line_h * lines as f32));
        }
        if props.dimmed {
            btn = btn.opacity(0.55);
        }
        btn.into_any_element()
    } else {
        let mut txt = div().w_full().text_color(theme.fg).child(props.title);
        if props.dense {
            txt = txt.text_xs().line_height(px(title_line_h));
        } else {
            txt = txt
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .line_height(px(title_line_h));
        }
        if let Some(lines) = props.max_title_lines {
            txt = txt
                .line_clamp(lines)
                .text_ellipsis()
                .max_h(px(title_line_h * lines as f32));
        }
        if props.dimmed {
            txt = txt.opacity(0.55);
        }
        txt.into_any_element()
    };

    // 補足行（チャンネル名・日時など）。dimmed 時はここだけ淡色化する
    let mut sub_box = div().text_color(theme.fg_muted).child(slots.sub);
    if props.dense {
        sub_box = sub_box.text_xs().mt(px(2.0)).mb(px(4.0));
    } else if props.actions_placement == ActionsPlacement::Side {
        sub_box = sub_box.text_xs();
    } else {
        sub_box = sub_box
            .text_xs()
            .mt(px(props.metrics.row_sub_margin_top))
            .mb(px(props.metrics.row_sub_margin_bottom));
    }
    if props.dimmed {
        sub_box = sub_box.opacity(0.55);
    }

    let mut actions = Some(slots.actions);

    // メタ領域（アクション群は dimmed の対象外）
    let mut meta = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(title_el)
        .child(sub_box);
    if props.actions_placement == ActionsPlacement::Below {
        if let Some(actions_el) = actions.take() {
            meta = meta.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(if props.dense { 6.0 } else { 8.0 }))
                    .child(actions_el),
            );
        }
    }

    let mut row = div()
        .id(props.id)
        .w_full()
        .py(px(pad_y))
        .px(px(6.0))
        .rounded_sm();

    if props.actions_placement == ActionsPlacement::FullWidthBelow {
        let mut top_row = div().w_full().flex().flex_row().items_start().gap(px(gap));
        if let Some(leading) = slots.leading {
            top_row = top_row.child(leading);
        }
        top_row = top_row.child(thumb_box).child(meta);
        row = row
            .flex()
            .flex_col()
            .gap(px(if props.dense { 4.0 } else { 6.0 }))
            .child(top_row);
        if let Some(actions_el) = actions.take() {
            row = row.child(div().w_full().min_w_0().child(actions_el));
        }
    } else {
        row = row.flex().flex_row().gap(px(gap));
        if props.actions_placement == ActionsPlacement::Side {
            row = row.items_center();
        } else {
            row = row.items_start();
        }
        if let Some(leading) = slots.leading {
            row = row.child(leading);
        }
        row = row.child(thumb_box).child(meta);
        if props.actions_placement == ActionsPlacement::Side {
            if let Some(actions_el) = actions.take() {
                // 右端スクロールバーの 10px ヒット帯と操作ボタンの物理干渉を防ぐため局所的に右余白を拡張する
                row = row.child(div().flex_shrink_0().pr(px(6.0)).child(actions_el));
            }
        }
    }

    if !props.dense && !props.hide_bottom_border {
        row = row.border_b_1().border_color(theme.border_row);
    }

    if props.selected {
        row = row
            .bg(theme.bg_highlight)
            .border_l_2()
            .border_color(theme.accent);
    }

    if let Some(on_ctx) = slots.on_context_menu {
        row = row.on_mouse_down(MouseButton::Right, move |ev, win, cx| {
            cx.stop_propagation();
            on_ctx(ev, win, cx);
        });
    }

    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_cache::ImageCacheConfig;
    use crate::theme::Density;

    /// VR-01: サムネイル 3 系統幅と 16:9 高さが comfortable / compact 密度に追従する。
    #[test]
    fn vr_01_thumb_size_dimensions_and_density() {
        let comf = Density::Comfortable.metrics();
        assert_eq!(ThumbSize::Sm.width_px(comf), 96.0);
        assert_eq!(ThumbSize::Sm.height_px(comf), 54.0);
        assert_eq!(ThumbSize::Md.width_px(comf), 120.0);
        assert_eq!(ThumbSize::Md.height_px(comf), 68.0);
        assert_eq!(ThumbSize::Lg.width_px(comf), 160.0);
        assert_eq!(ThumbSize::Lg.height_px(comf), 90.0);

        let comp = Density::Compact.metrics();
        assert_eq!(ThumbSize::Sm.width_px(comp), 72.0);
        assert_eq!(ThumbSize::Md.width_px(comp), 90.0);
        assert_eq!(ThumbSize::Lg.width_px(comp), 120.0);
    }

    /// VR-02: プライマリ失敗後に `mqdefault.jpg` へフォールバックし、再失敗時は `Failed` へ遷移する。
    #[test]
    fn vr_02_thumbnail_tracker_fallback_and_dedup() {
        let http = ytb_core::util::http::HttpClients::new().unwrap().standard;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let mut tracker = ThumbnailTracker::new();
        let primary = "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg";
        let fallback = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        match tracker.resolve(&cache, "jNQXAC9IVRw", Some(primary)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, primary);
                assert!(!is_fallback);
            }
            other => panic!("expected primary NeedsFetch, got {other:?}"),
        }

        // 同一 URL の二重起動を抑止する
        assert!(tracker.mark_in_flight(primary));
        assert!(!tracker.mark_in_flight(primary));

        // プライマリ失敗時は mqdefault.jpg へフォールバック
        tracker.finish_err(primary);
        match tracker.resolve(&cache, "jNQXAC9IVRw", Some(primary)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, fallback);
                assert!(is_fallback);
            }
            other => panic!("expected fallback NeedsFetch, got {other:?}"),
        }

        // フォールバックも失敗したら Failed（下地色のみ）
        assert!(tracker.mark_in_flight(fallback));
        tracker.finish_err(fallback);
        assert!(matches!(
            tracker.resolve(&cache, "jNQXAC9IVRw", Some(primary)),
            ThumbResolve::Failed
        ));
    }

    /// VR-03: 不正な `video_id` は `Failed` とし、非許可ホストの URL は `mqdefault.jpg` へ安全フォールバックする。
    #[test]
    fn vr_03_rejects_invalid_video_id_and_disallowed_thumbnail_host() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let tracker = ThumbnailTracker::new();

        assert!(matches!(
            tracker.resolve(
                &cache,
                "../../evil",
                Some("https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg")
            ),
            ThumbResolve::Failed
        ));

        match tracker.resolve(&cache, "jNQXAC9IVRw", Some("http://127.0.0.1:9999/ssrf")) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg");
                assert!(is_fallback);
            }
            other => panic!("expected mqdefault fallback, got {other:?}"),
        }
    }
}
