//! 最小自社 UI コンポーネント基盤（`gpui = "=0.3.0"` + `gpui_platform = "=0.3.0"` 構成）。

pub mod button;
pub mod chat_list;
pub mod dropdown;
pub mod modal;
pub mod related_panel;
pub mod scrollbar;
pub mod seek_bar;
pub mod select;
pub mod text_input;
pub mod toast;
pub mod toggle;
pub mod tooltip;
pub mod video_actions;
pub mod video_context_menu;
pub mod video_row;
pub mod virtual_list;

use gpui::App;

/// 全コンポーネントのキーバインドを GPUI アプリケーションへ登録する。
pub fn bind_keys(cx: &mut App) {
    text_input::bind_keys(cx);
    modal::bind_keys(cx);
}
