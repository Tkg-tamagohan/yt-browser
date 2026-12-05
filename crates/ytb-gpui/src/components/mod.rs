//! 最小自社 UI コンポーネント基盤（`gpui = "=0.2.2"` 単体構成）。

pub mod button;
pub mod modal;
pub mod seek_bar;
pub mod select;
pub mod text_input;
pub mod toast;
pub mod toggle;
pub mod virtual_list;

use gpui::App;

/// 全コンポーネントのキーバインドを GPUI アプリケーションへ登録する。
pub fn bind_keys(cx: &mut App) {
    text_input::bind_keys(cx);
    modal::bind_keys(cx);
}
