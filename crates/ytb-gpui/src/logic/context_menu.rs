//! 動画行のコンテキストメニュー（FR-78）の純粋ロジック。
//!
//! `src/lib/context-menu-logic.ts` と同一の配置・最大高さ・コールバック順序規則を提供する。

/// メニューの概算幅（px）。開く前は未計測のため概算値で収まりを決める。
pub const CTX_MENU_WIDTH: f32 = 260.0;
/// メニューの概算高さ（px）。プレイリスト数で伸びるため高めに見積もる。
pub const CTX_MENU_HEIGHT: f32 = 320.0;
/// メニューとビューポート端の間に取る余白（px）。
pub const CTX_MENU_MARGIN: f32 = 4.0;

/// コンテキストメニューの表示左上座標（px）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextMenuPos {
    pub x: f32,
    pub y: f32,
}

/// クリック位置 `(x, y)` を左上とするときのメニュー表示位置を返す（既定概算寸法を使用）。
/// 右端・下端をはみ出す場合は内側へ折り返してビューポート `(vw, vh)` に収め、
/// 負座標は 0.0 でクランプする。
pub fn context_menu_pos(x: f32, y: f32, vw: f32, vh: f32) -> ContextMenuPos {
    context_menu_pos_with_size(x, y, vw, vh, CTX_MENU_WIDTH, CTX_MENU_HEIGHT)
}

/// 任意のメニュー寸法 `(w, h)` でメニュー表示位置を算出する。
pub fn context_menu_pos_with_size(
    x: f32,
    y: f32,
    vw: f32,
    vh: f32,
    w: f32,
    h: f32,
) -> ContextMenuPos {
    ContextMenuPos {
        x: clamp_edge(x, vw, w),
        y: clamp_edge(y, vh, h),
    }
}

/// 配置済みの上端座標 `top_y` からビューポート下端までに収まる最大高さ（px）を返す。
pub fn context_menu_max_height(top_y: f32, vh: f32) -> f32 {
    (vh - top_y - CTX_MENU_MARGIN).max(0.0)
}

/// メニュー閉鎖後にリアクティブな状態が破棄されても追加完了通知が欠落しないよう、
/// 呼び出し前にコールバック所有権を確保したうえで `on_close` → `on_playlist_add` の順に実行する。
#[cfg(test)]
pub fn finish_playlist_add<FClose, FAdd>(
    playlist_id: i64,
    on_close: Option<FClose>,
    on_playlist_add: Option<FAdd>,
) where
    FClose: FnOnce(),
    FAdd: FnOnce(i64),
{
    if let Some(close) = on_close {
        close();
    }
    if let Some(add) = on_playlist_add {
        add(playlist_id);
    }
}

/// 共有可変状態 `state` を受け取りながら `on_close` → `on_playlist_add` の実行順を保証するヘルパ。
pub fn finish_playlist_add_with<S, FClose, FAdd>(
    state: &mut S,
    playlist_id: i64,
    on_close: Option<FClose>,
    on_playlist_add: Option<FAdd>,
) where
    FClose: FnOnce(&mut S),
    FAdd: FnOnce(&mut S, i64),
{
    if let Some(close) = on_close {
        close(state);
    }
    if let Some(add) = on_playlist_add {
        add(state, playlist_id);
    }
}

/// 1 軸分のクランプ。`start` に置くと端を超える場合だけ内側へ折り返し、負座標は 0.0 で止める。
fn clamp_edge(start: f32, view: f32, size: f32) -> f32 {
    if start + size + CTX_MENU_MARGIN <= view {
        start.max(0.0)
    } else {
        (view - size - CTX_MENU_MARGIN).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// VC-01: 収まるクリック位置はそのまま左上になる。
    #[test]
    fn vc_01_basic_position() {
        let vw = 1280.0;
        let vh = 800.0;
        assert_eq!(
            context_menu_pos(100.0, 200.0, vw, vh),
            ContextMenuPos { x: 100.0, y: 200.0 }
        );
        assert_eq!(
            context_menu_pos(0.0, 0.0, vw, vh),
            ContextMenuPos { x: 0.0, y: 0.0 }
        );
        let exact_x = vw - CTX_MENU_WIDTH - CTX_MENU_MARGIN;
        let exact_y = vh - CTX_MENU_HEIGHT - CTX_MENU_MARGIN;
        assert_eq!(
            context_menu_pos(exact_x, exact_y, vw, vh),
            ContextMenuPos {
                x: exact_x,
                y: exact_y,
            }
        );
    }

    /// VC-02: 右端・下端をはみ出すクリックは内側へ折り返す。
    #[test]
    fn vc_02_edge_flip() {
        let vw = 1280.0;
        let vh = 800.0;
        assert_eq!(
            context_menu_pos(vw - 10.0, 200.0, vw, vh),
            ContextMenuPos {
                x: vw - CTX_MENU_WIDTH - CTX_MENU_MARGIN,
                y: 200.0,
            }
        );
        assert_eq!(
            context_menu_pos(100.0, vh - 5.0, vw, vh),
            ContextMenuPos {
                x: 100.0,
                y: vh - CTX_MENU_HEIGHT - CTX_MENU_MARGIN,
            }
        );
        assert_eq!(
            context_menu_pos(vw, vh, vw, vh),
            ContextMenuPos {
                x: vw - CTX_MENU_WIDTH - CTX_MENU_MARGIN,
                y: vh - CTX_MENU_HEIGHT - CTX_MENU_MARGIN,
            }
        );
    }

    /// VC-03: メニューがビューポートより大きい場合や負座標は 0.0 にクランプする。
    #[test]
    fn vc_03_tiny_viewport_and_negative_clamp_zero() {
        assert_eq!(
            context_menu_pos(300.0, 300.0, 200.0, 200.0),
            ContextMenuPos { x: 0.0, y: 0.0 }
        );
        assert_eq!(
            context_menu_pos(300.0, 10.0, 200.0, 800.0),
            ContextMenuPos { x: 0.0, y: 10.0 }
        );
        assert_eq!(
            context_menu_pos(-12.0, -5.0, 1280.0, 800.0),
            ContextMenuPos { x: 0.0, y: 0.0 }
        );
    }

    /// VC-04: メニュー閉鎖後に共有状態がクリアされても追加完了コールバックを順序通りに呼ぶ。
    #[test]
    fn vc_04_finish_playlist_add_preserves_callback_after_close() {
        let order: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let active_menu: Rc<RefCell<Option<i64>>> = Rc::new(RefCell::new(Some(99)));

        let order_close = Rc::clone(&order);
        let menu_close = Rc::clone(&active_menu);
        let on_close = move || {
            order_close.borrow_mut().push("close".to_string());
            *menu_close.borrow_mut() = None;
        };

        let order_add = Rc::clone(&order);
        let on_add = move |playlist_id: i64| {
            order_add.borrow_mut().push(format!("add:{playlist_id}"));
        };

        finish_playlist_add(42, Some(on_close), Some(on_add));

        assert!(active_menu.borrow().is_none());
        assert_eq!(
            *order.borrow(),
            vec!["close".to_string(), "add:42".to_string()]
        );
    }

    /// VC-05: 上端座標とビューポート高さから下端余白込みの最大高さを算出する。
    #[test]
    fn vc_05_max_height_calculation() {
        let vw = 1280.0;
        let vh = 800.0;

        let bottom_pos = context_menu_pos(100.0, vh - 5.0, vw, vh);
        let bottom_max = context_menu_max_height(bottom_pos.y, vh);
        assert_eq!(bottom_max, CTX_MENU_HEIGHT);
        assert!(bottom_pos.y + bottom_max <= vh - CTX_MENU_MARGIN);

        assert_eq!(
            context_menu_max_height(50.0, vh),
            vh - 50.0 - CTX_MENU_MARGIN
        );

        let tiny_pos = context_menu_pos(300.0, 300.0, 200.0, 200.0);
        assert_eq!(tiny_pos.y, 0.0);
        assert_eq!(
            context_menu_max_height(tiny_pos.y, 200.0),
            200.0 - CTX_MENU_MARGIN
        );
        assert_eq!(context_menu_max_height(10.0, 4.0), 0.0);
    }
}
