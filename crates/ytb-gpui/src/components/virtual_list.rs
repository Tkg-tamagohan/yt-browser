//! 最小自社仮想リストコンポーネント（可視範囲＋オーバースキャン描画）。
//!
//! GPUI の `uniform_list` をラップし、数千件の項目でも可視範囲＋オーバースキャン分だけを
//! 定数コストでレンダリングする。

use std::cell::Cell;
use std::ops::Range;

use gpui::{
    div, px, uniform_list, AnyElement, Context, ElementId, IntoElement, Render, Styled,
    UniformList, UniformListScrollHandle, Window,
};

/// 既定のオーバースキャン行数（上下それぞれ）。
#[cfg(test)]
pub const DEFAULT_OVERSCAN_ROWS: usize = 4;

/// スクロールオフセットとビューポート高さから可視範囲＋オーバースキャン範囲を計算する純粋関数。
///
/// GPUI の `uniform_list` 内部でも同等計算が行われるが、Phase 4-3 以降の事前フェッチや
/// 単体テスト用に公開しておく。
#[cfg(test)]
pub fn visible_range_with_overscan(
    total_items: usize,
    row_height: f32,
    scroll_offset_y: f32,
    viewport_height: f32,
    overscan: usize,
) -> Range<usize> {
    if total_items == 0
        || !row_height.is_finite()
        || !viewport_height.is_finite()
        || !scroll_offset_y.is_finite()
        || row_height <= 0.0
        || viewport_height <= 0.0
    {
        return 0..0;
    }
    let y = scroll_offset_y.max(0.0);
    let first_visible = (y / row_height).floor() as usize;
    let visible_count = ((viewport_height / row_height).ceil() as usize).saturating_add(1);
    let start = first_visible.saturating_sub(overscan).min(total_items);
    let end = first_visible
        .saturating_add(visible_count)
        .saturating_add(overscan)
        .min(total_items);
    start..end
}

/// `gpui 0.3.0` の `uniform_list` が毎フレーム先頭 2 回呼ぶ `measure_item`（`0..1`）かを判定する。
///
/// `request_layout` と `prepaint` 冒頭の計 2 回は固定行高ダミーを返して `render_range` の
/// 副作用（`ProtectedThumbScope` の `0..1` 反転・`PrefetchGuard` のバケット 0 反転・
/// 画面外 0 行目の MRU 昇格）を遮断し、3 回目以降（`pass >= 2`、`item_count == 1` の本描画含む）
/// または非 `0..1` 範囲の実可視描画パスでのみ `render_range` を実行する。
fn is_measure_pass(pass: u8, range: &Range<usize>) -> bool {
    pass < 2 && *range == (0..1)
}

/// 可視範囲＋オーバースキャン分だけを描画する仮想リストを生成する。
pub fn virtual_list<V, R, F>(
    id: impl Into<ElementId>,
    item_count: usize,
    row_height: f32,
    scroll_handle: &UniformListScrollHandle,
    cx: &mut Context<V>,
    render_range: F,
) -> UniformList
where
    V: Render + 'static,
    R: IntoElement,
    F: 'static + Fn(&mut V, Range<usize>, &mut Window, &mut Context<V>) -> Vec<R>,
{
    let call_count = Cell::new(0u8);
    uniform_list(
        id,
        item_count,
        cx.processor(move |view, range, window, cx| {
            let pass = call_count.get();
            call_count.set(pass.saturating_add(1));
            if is_measure_pass(pass, &range) {
                return vec![div().w_full().h(px(row_height)).into_any_element()];
            }
            render_range(view, range, window, cx)
                .into_iter()
                .map(|el| el.into_any_element())
                .collect::<Vec<AnyElement>>()
        }),
    )
    .track_scroll(scroll_handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_range_clamps_to_total_with_overscan() {
        assert_eq!(visible_range_with_overscan(0, 40.0, 0.0, 400.0, 4), 0..0);
        // 先頭付近: 上側 overscan は 0 でクランプ
        assert_eq!(
            visible_range_with_overscan(1000, 40.0, 0.0, 200.0, 4),
            0..10
        );
        // 中間: 20 行目付近（offset=800）
        assert_eq!(
            visible_range_with_overscan(1000, 40.0, 800.0, 200.0, 4),
            16..30
        );
        // 末尾付近: total_items でクランプ
        assert_eq!(
            visible_range_with_overscan(30, 40.0, 1000.0, 200.0, 4),
            21..30
        );
        // 非有限値（NaN / Infinity）は安全に空範囲へフォールバック
        assert_eq!(
            visible_range_with_overscan(30, f32::NAN, 0.0, 200.0, 4),
            0..0
        );
        assert_eq!(
            visible_range_with_overscan(30, 40.0, f32::NAN, 200.0, 4),
            0..0
        );
        assert_eq!(
            visible_range_with_overscan(30, 40.0, f32::INFINITY, 200.0, 4),
            0..0
        );
        assert_eq!(
            visible_range_with_overscan(30, 40.0, 0.0, f32::INFINITY, 4),
            0..0
        );
        assert_eq!(
            visible_range_with_overscan(30, f32::INFINITY, 0.0, 200.0, 4),
            0..0
        );
        // 有限正数の極小 row_height や大 viewport_height でも +1 がオーバーフローしない
        assert_eq!(
            visible_range_with_overscan(30, f32::MIN_POSITIVE, 0.0, 200.0, 0),
            0..30
        );
        assert_eq!(
            visible_range_with_overscan(30, 1.0, 0.0, f32::MAX, 0),
            0..30
        );
    }

    #[test]
    fn is_measure_pass_skips_first_two_single_row_probes_only() {
        // request_layout (pass=0) と prepaint 冒頭 (pass=1) の 0..1 計測パスをスキップする
        assert!(is_measure_pass(0, &(0..1)));
        assert!(is_measure_pass(1, &(0..1)));
        // 3 回目以降（item_count == 1 の本描画 0..1 含む）は必ず描画する
        assert!(!is_measure_pass(2, &(0..1)));
        assert!(!is_measure_pass(3, &(0..1)));
        // 実可視範囲（40..48 等）は 3 回目でも描画する
        assert!(!is_measure_pass(2, &(40..48)));
        // 将来の GPUI 変更等で pass=0 から非 0..1 範囲が来てもフェイルセーフで描画する
        assert!(!is_measure_pass(0, &(40..48)));
        assert!(!is_measure_pass(0, &(0..8)));
        assert!(!is_measure_pass(1, &(0..8)));
    }
}
