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

use crate::i18n::{t, Language};
use crate::image_cache::ImageCache;
use crate::logic::video_actions::{fallback_thumbnail_url, is_allowed_thumbnail_url};
use crate::theme::{DensityMetrics, Theme};
use ytb_core::model::{service_kind_for_media_id, ServiceKind};

/// サービス種別に対応するバッジ表示名の i18n キーを返す。
pub const fn service_badge_label_key(service: ServiceKind) -> &'static str {
    match service {
        ServiceKind::YouTube => "service.badge.youtube",
        ServiceKind::Twitch => "service.badge.twitch",
    }
}

/// メディア ID からサービスバッジ表示用 `(ServiceKind, label)` を解決する。
pub fn service_badge_for_video_id(
    video_id: &str,
    lang: Language,
) -> Option<(ServiceKind, SharedString)> {
    let service = service_kind_for_media_id(video_id)?;
    Some((
        service,
        SharedString::new_static(t(lang, service_badge_label_key(service))),
    ))
}

/// サービス種別バッジ要素（YouTube / Twitch）を描画する。
pub fn render_service_badge(service: ServiceKind, label: SharedString, theme: Theme) -> gpui::Div {
    let (bg, fg) = match service {
        ServiceKind::YouTube => (theme.bg_inset, theme.fg_muted),
        ServiceKind::Twitch => (theme.bg_selected, theme.accent_bright),
    };
    div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .flex_shrink_0()
        .child(label)
}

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

/// 検証済みのサムネイル URL が `mqdefault.jpg` への優先正規化対象となる静的 URL かを判定する。
///
/// 対象は `ytimg.com` / `*.ytimg.com` のパスが厳密に
/// `/vi/<video_id>/(hqdefault|sddefault|maxresdefault|0).jpg` に一致し、
/// クエリ文字列（`?sqp=` 等）・フラグメント・`_live.jpg` を含まない URL のみに限定する。
fn is_static_normalizable_thumbnail_url(video_id: &str, url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !(host == "ytimg.com" || host.ends_with(".ytimg.com")) {
        return false;
    }
    let Some(rest) = parsed.path().strip_prefix("/vi/") else {
        return false;
    };
    let Some((path_video_id, file_name)) = rest.split_once('/') else {
        return false;
    };
    if path_video_id != video_id {
        return false;
    }
    matches!(
        file_name,
        "hqdefault.jpg" | "sddefault.jpg" | "maxresdefault.jpg" | "0.jpg"
    )
}

/// 動画 ID とメタデータ由来サムネイル URL から `(primary, fallback)` URL ペアを解決する。
///
/// - `video_id` が不正な場合は `(None, None)` を返す。
/// - YouTube 以外（Twitch 等）は許可済み `thumbnail_url` をそのままプライマリとし、
///   欠落・非許可時も含めて `i.ytimg.com` へのフォールバックを返さない。
/// - `thumbnail_url` が `is_allowed_thumbnail_url` を通過し、厳密な静的パス
///   `/vi/<video_id>/(hqdefault|sddefault|maxresdefault|0).jpg`（クエリ・`_live.jpg` なし）に
///   一致する場合は、ネイティブ 16:9（320x180）の `mqdefault.jpg` をプライマリ、
///   元の検証済み `thumbnail_url` をフォールバックへペア反転して返す。
/// - 上記以外の許可済み URL はそのままプライマリとし、`mqdefault.jpg` と異なる場合のみ
///   `mqdefault.jpg` をフォールバックとして返す。
/// - YouTube で `thumbnail_url` が未指定・空白・非許可 URL の場合は `(Some(mqdefault.jpg), None)` を返す。
pub fn resolve_thumbnail_pair(
    video_id: &str,
    thumbnail_url: Option<&str>,
) -> (Option<String>, Option<String>) {
    if !ytb_core::model::is_valid_media_id(video_id) {
        return (None, None);
    }
    let valid_url = thumbnail_url
        .map(str::trim)
        .filter(|s| is_allowed_thumbnail_url(s));
    if !ytb_core::model::is_video_id(video_id) {
        return (valid_url.map(str::to_string), None);
    }
    let mq = fallback_thumbnail_url(video_id);
    let Some(valid_url) = valid_url else {
        return (Some(mq), None);
    };
    if is_static_normalizable_thumbnail_url(video_id, valid_url) {
        return (Some(mq), Some(valid_url.to_string()));
    }
    if valid_url == mq {
        (Some(mq), None)
    } else {
        (Some(valid_url.to_string()), Some(mq))
    }
}

/// 動画サムネイルの非同期取得状態（取得中重複抑止・失敗 URL 記録）を管理するトラッカー。
///
/// ポーリングを持たず、描画・一覧読込時のキャッシュミスでのみ取得タスクを起動するため
/// 待機時アイドル起床（`M5 == 0.0`）を阻害しない。
#[derive(Debug, Default)]
pub struct ThumbnailTracker {
    in_flight: HashSet<String>,
    failed: HashSet<String>,
    generation: u64,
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
        let (Some(primary), fallback) = resolve_thumbnail_pair(video_id, thumbnail_url) else {
            return ThumbResolve::Failed;
        };

        if !self.failed.contains(&primary) {
            if let Some(img) = cache.get(&primary) {
                return ThumbResolve::Ready(img);
            }
            return ThumbResolve::NeedsFetch {
                video_id: video_id.to_string(),
                is_fallback: fallback.is_none(),
                url: primary,
            };
        }

        if let Some(fallback) = fallback {
            if !self.failed.contains(&fallback) {
                if let Some(img) = cache.get(&fallback) {
                    return ThumbResolve::Ready(img);
                }
                return ThumbResolve::NeedsFetch {
                    video_id: video_id.to_string(),
                    url: fallback,
                    is_fallback: true,
                };
            }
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

    /// 取得キャンセル時に in-flight 状態のみを解除する（`failed` 集合へは登録しない）。
    pub fn cancel_in_flight(&mut self, url: &str) {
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

    /// 現在の世代番号を返す（非同期完了時に手動クリア前タスクを識別するため）。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 取得中・失敗履歴を全消去して世代番号を進める（手動キャッシュクリア後の再取得を許可するため）。
    pub fn reset_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.in_flight.clear();
        self.failed.clear();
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
    /// 行サブ領域に表示するサービス種別バッジ（YouTube / Twitch）。
    pub service_badge: Option<(ServiceKind, SharedString)>,
    pub metrics: DensityMetrics,
    pub theme: Theme,
}

/// 行タイトルクリック時のコールバック型。
pub type RowClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
/// 行右クリック時のコールバック型。
pub type RowContextMenuCallback = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;
/// 行ホバー進入・離脱時のコールバック型。
pub type RowHoverCallback = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// `video_row` のスロット・コールバック群。
pub struct VideoRowSlots {
    pub leading: Option<AnyElement>,
    pub sub: AnyElement,
    pub actions: AnyElement,
    pub on_play: Option<RowClickCallback>,
    pub on_context_menu: Option<RowContextMenuCallback>,
    pub on_hover: Option<RowHoverCallback>,
}

/// 共有動画行要素を構築する（既存画面向け後方互換ラッパ）。
pub fn video_row(props: VideoRowProps, slots: VideoRowSlots) -> impl IntoElement {
    video_row_with_uid(props, None, slots)
}

/// 共有動画行要素を構築する（`row_uid` 指定時はタイトル `ElementId` の文字列確保を省略）。
pub fn video_row_with_uid(
    props: VideoRowProps,
    row_uid: Option<u64>,
    slots: VideoRowSlots,
) -> impl IntoElement {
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
    let title_id: ElementId = match row_uid {
        Some(uid) => ("video-row-title", uid).into(),
        None => SharedString::from(format!("{}-title", props.id)).into(),
    };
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

    // 補足行（サービスバッジ＋チャンネル名・日時など）。dimmed 時はここだけ淡色化する
    let sub_inner = match props.service_badge {
        Some((service, label)) => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(render_service_badge(service, label, theme))
            .child(div().flex_1().min_w_0().child(slots.sub)),
        None => div().min_w_0().child(slots.sub),
    };
    let mut sub_box = div().text_color(theme.fg_muted).child(sub_inner);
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

    if let Some(on_hover) = slots.on_hover {
        row = row.on_hover(move |hovered, win, cx| {
            on_hover(hovered, win, cx);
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

    /// VR-02: 静的 `hqdefault.jpg` は `mqdefault.jpg` へ優先正規化＋ペア反転され、
    /// プライマリ失敗後に元の `hqdefault.jpg` へフォールバックし、再失敗時は `Failed` へ遷移する。
    #[test]
    fn vr_02_thumbnail_tracker_fallback_and_dedup() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let mut tracker = ThumbnailTracker::new();
        let original = "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg";
        let mq = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        match tracker.resolve(&cache, "jNQXAC9IVRw", Some(original)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, mq);
                assert!(!is_fallback);
            }
            other => panic!("expected normalized mqdefault NeedsFetch, got {other:?}"),
        }

        // 同一 URL の二重起動を抑止する
        assert!(tracker.mark_in_flight(mq));
        assert!(!tracker.mark_in_flight(mq));

        // プライマリ（mqdefault.jpg）失敗時は元の検証済み hqdefault.jpg へフォールバック
        tracker.finish_err(mq);
        match tracker.resolve(&cache, "jNQXAC9IVRw", Some(original)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, original);
                assert!(is_fallback);
            }
            other => panic!("expected fallback to original hqdefault NeedsFetch, got {other:?}"),
        }

        // フォールバックも失敗したら Failed（下地色のみ）
        assert!(tracker.mark_in_flight(original));
        tracker.finish_err(original);
        assert!(matches!(
            tracker.resolve(&cache, "jNQXAC9IVRw", Some(original)),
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

    /// VR-04: 静的対象 URL（`hqdefault`/`sddefault`/`maxresdefault`/`0`.jpg）のみペア反転正規化する。
    #[test]
    fn vr_04_resolve_thumbnail_pair_normalizes_static_variants_and_inverts_fallback() {
        let vid = "jNQXAC9IVRw";
        let mq = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        for raw in [
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/sddefault.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/maxresdefault.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/0.jpg",
            "https://i9.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "  https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg  ",
        ] {
            let trimmed = raw.trim();
            assert_eq!(
                resolve_thumbnail_pair(vid, Some(raw)),
                (Some(mq.to_string()), Some(trimmed.to_string())),
                "expected pair inversion for {raw}"
            );
        }

        // 既に canonical な mqdefault.jpg の場合は重複フォールバックを持たない
        assert_eq!(
            resolve_thumbnail_pair(vid, Some(mq)),
            (Some(mq.to_string()), None)
        );
    }

    /// VR-05: `_live.jpg`・クエリ文字列（`?sqp=` 等）・フラグメント・別動画 ID・対象外パスは正規化しない。
    #[test]
    fn vr_05_resolve_thumbnail_pair_excludes_live_query_and_non_matching_urls() {
        let vid = "jNQXAC9IVRw";
        let mq = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        let non_normalized = [
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault_live.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/sddefault_live.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/maxresdefault_live.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg?sqp=-oaymwEcCNACELwBSFXyq4qpAw4IARUAAIhCGAFwAcABBg==",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg?v=12345",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg?",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg#frag",
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
            "https://i.ytimg.com/vi/jNQXAC9IVRw/default.jpg",
            "https://i.ytimg.com/vi_webp/jNQXAC9IVRw/hqdefault.webp",
            "https://yt3.ggpht.com/vi/jNQXAC9IVRw/hqdefault.jpg",
        ];

        for url in non_normalized {
            assert_eq!(
                resolve_thumbnail_pair(vid, Some(url)),
                (Some(url.to_string()), Some(mq.to_string())),
                "expected no normalization for {url}"
            );
        }

        // ThumbnailTracker でも ?sqp= / _live.jpg は元 URL をプライマリとし、失敗時のみ mqdefault へ退避
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let mut tracker = ThumbnailTracker::new();
        let sqp_url = "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg?sqp=abc";
        match tracker.resolve(&cache, vid, Some(sqp_url)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, sqp_url);
                assert!(!is_fallback);
            }
            other => panic!("expected original sqp url first, got {other:?}"),
        }
        tracker.finish_err(sqp_url);
        match tracker.resolve(&cache, vid, Some(sqp_url)) {
            ThumbResolve::NeedsFetch {
                url, is_fallback, ..
            } => {
                assert_eq!(url, mq);
                assert!(is_fallback);
            }
            other => panic!("expected mqdefault fallback after sqp error, got {other:?}"),
        }
    }

    /// VR-06: 不正 `video_id` は `(None, None)`、allowlist 拒否 URL と未指定時は `(Some(mqdefault.jpg), None)` を返す。
    #[test]
    fn vr_06_resolve_thumbnail_pair_enforces_video_id_and_allowlist() {
        let vid = "jNQXAC9IVRw";
        let mq = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        assert_eq!(
            resolve_thumbnail_pair(
                "../bad",
                Some("https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg")
            ),
            (None, None)
        );
        assert_eq!(
            resolve_thumbnail_pair(vid, None),
            (Some(mq.to_string()), None)
        );
        assert_eq!(
            resolve_thumbnail_pair(vid, Some("   ")),
            (Some(mq.to_string()), None)
        );

        for disallowed in [
            "http://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://evil.example/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://i.ytimg.com:8443/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://user@i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "file:///C:/Windows/win.ini",
        ] {
            assert_eq!(
                resolve_thumbnail_pair(vid, Some(disallowed)),
                (Some(mq.to_string()), None),
                "expected allowlist rejection for {disallowed}"
            );
        }
    }

    #[test]
    fn resolve_thumbnail_pair_handles_twitch_without_youtube_fallback() {
        let tw = "tw:vod:123456789";
        let ok = "https://vod-secure.twitch.tv/thumb/thumb0-320x180.jpg";
        assert_eq!(
            resolve_thumbnail_pair(tw, Some(ok)),
            (Some(ok.to_string()), None)
        );
        assert_eq!(resolve_thumbnail_pair(tw, None), (None, None));
        assert_eq!(
            resolve_thumbnail_pair(tw, Some("http://vod-secure.twitch.tv/a.jpg")),
            (None, None)
        );
    }

    /// VR-07: `cancel_in_flight` は `in_flight` のみ解除し `failed` へ登録せず再取得可能を維持する。
    #[test]
    fn vr_07_thumbnail_tracker_cancel_in_flight_prevents_permanent_blank() {
        let http = ytb_core::util::http::HttpClients::new()
            .unwrap()
            .no_redirect;
        let cache = ImageCache::new(http, ImageCacheConfig::default());
        let mut tracker = ThumbnailTracker::new();
        let vid = "jNQXAC9IVRw";
        let mq = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";

        assert!(tracker.mark_in_flight(mq));
        assert!(!tracker.mark_in_flight(mq));

        // キャンセル時は in_flight のみ解除され、failed には入らない
        tracker.cancel_in_flight(mq);
        assert!(tracker.mark_in_flight(mq));
        tracker.cancel_in_flight(mq);

        // resolve も依然としてプライマリ URL の NeedsFetch を返す（永久 Failed / フォールバック化しない）
        match tracker.resolve(&cache, vid, None) {
            ThumbResolve::NeedsFetch {
                video_id,
                url,
                is_fallback,
            } => {
                assert_eq!(video_id, vid);
                assert_eq!(url, mq);
                assert!(is_fallback);
            }
            other => panic!("expected retryable NeedsFetch after cancel, got {other:?}"),
        }
    }

    #[test]
    fn thumbnail_tracker_reset_all_advances_generation_and_clears_state() {
        let mut tracker = ThumbnailTracker::new();
        let gen0 = tracker.generation();
        let inflight_url = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";
        let failed_url = "https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg";

        assert!(tracker.mark_in_flight(inflight_url));
        assert!(!tracker.mark_in_flight(inflight_url));
        assert!(tracker.mark_in_flight(failed_url));
        tracker.finish_err(failed_url);
        assert!(!tracker.mark_in_flight(failed_url));

        tracker.reset_all();
        assert_ne!(tracker.generation(), gen0);
        assert!(tracker.mark_in_flight(inflight_url));
        assert!(tracker.mark_in_flight(failed_url));
    }

    #[test]
    fn service_badge_resolves_youtube_and_twitch_labels() {
        let yt = service_badge_for_video_id("jNQXAC9IVRw", Language::Ja).unwrap();
        assert_eq!(yt.0, ServiceKind::YouTube);
        assert_eq!(yt.1.as_ref(), "YouTube");

        let tw = service_badge_for_video_id("tw:live:shroud", Language::En).unwrap();
        assert_eq!(tw.0, ServiceKind::Twitch);
        assert_eq!(tw.1.as_ref(), "Twitch");

        assert!(service_badge_for_video_id("tw:live:BAD", Language::Ja).is_none());
    }
}
