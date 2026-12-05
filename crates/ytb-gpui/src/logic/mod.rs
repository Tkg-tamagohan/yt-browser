//! GPUI フロントエンド向けの純粋ロジック群（単体テスト対象）。
//!
//! 兄弟サブモジュール間の相互参照を持たず、`i18n` と `ytb_core` の型のみに依存する。

pub mod deeplink;
pub mod desc;
pub mod format;
pub mod pip_tile;
pub mod playback_error;
pub mod seek;
