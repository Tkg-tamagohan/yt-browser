//! 最小自社仮想リストコンポーネント（可視範囲＋オーバースキャン描画）。
//!
//! GPUI の `uniform_list` をラップし、数千件の項目でも可視範囲＋オーバースキャン分だけを
//! 定数コストでレンダリングする。

use std::ops::Range;

use gpui::{
    uniform_list, AnyElement, Context, ElementId, IntoElement, Render, UniformList,
    UniformListScrollHandle, Window,
};

/// 既定のオーバースキャン行数（上下それぞれ）。
pub const DEFAULT_OVERSCAN_ROWS: usize = 4;

/// スクロールオフセットとビューポート高さから可視範囲＋オーバースキャン範囲を計算する純粋関数。
///
/// GPUI の `uniform_list` 内部でも同等計算が行われるが、Phase 4-3 以降の事前フェッチや
/// 単体テスト用に公開しておく。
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

/// 可視範囲＋オーバースキャン分だけを描画する仮想リストを生成する。
pub fn virtual_list<V, R, F>(
    id: impl Into<ElementId>,
    item_count: usize,
    scroll_handle: &UniformListScrollHandle,
    cx: &mut Context<V>,
    render_range: F,
) -> UniformList
where
    V: Render + 'static,
    R: IntoElement,
    F: 'static + Fn(&mut V, Range<usize>, &mut Window, &mut Context<V>) -> Vec<R>,
{
    uniform_list(
        id,
        item_count,
        cx.processor(move |view, range, window, cx| {
            render_range(view, range, window, cx)
                .into_iter()
                .map(|el| el.into_any_element())
                .collect::<Vec<AnyElement>>()
        }),
    )
    .track_scroll(scroll_handle.clone())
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
}
