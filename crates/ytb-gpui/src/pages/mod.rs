//! GPUI の各画面（タブ別ページ）モジュール。
//!
//! 3 層一方向依存（上位層 → ドメイン層 → 下位共有層）を維持するため、
//! `pages` は `components`・`logic`・`i18n`・`theme`・`image_cache` と `ytb_core` のみを参照し、
//! `shell` へ逆参照しない（操作はコールバック経由で `shell` から注入する）。

pub mod chat_popup;
pub mod feed;
pub mod library;
pub mod search;
pub mod settings;
pub mod settings_mgmt;
pub mod updater;
