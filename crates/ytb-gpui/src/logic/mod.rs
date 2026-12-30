//! GPUI フロントエンド向けの純粋ロジック群（単体テスト対象）。
//!
//! 兄弟サブモジュール間の相互参照を持たず、`i18n` と `ytb_core` の型のみに依存する。

pub mod ab;
pub mod async_guard;
pub mod bookmark;
pub mod chat;
pub mod context_menu;
pub mod deeplink;
pub mod deps_install;
pub mod desc;
pub mod feed;
pub mod format;
pub mod library;
pub mod livewait;
pub mod overlay_meta;
pub mod overlays;
pub mod pip_tile;
pub mod playback_error;
pub mod player;
pub mod playlist;
pub mod queue;
pub mod scrollbar;
pub mod search;
pub mod seek;
pub mod settings;
pub mod settings_mgmt;
pub mod shell_notify;
pub mod shortcuts;
pub mod smtc;
pub mod updater;
pub mod video_actions;
