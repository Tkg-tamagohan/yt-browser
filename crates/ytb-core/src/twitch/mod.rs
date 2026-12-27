//! Twitch 関連機能（純粋リーフモジュール、Issue #673・#674・#675）。
//!
//! `C-07 (rust-cycles)` 遵守のため、依存先は `crate::model` と `crate::util` のみに限定し、
//! 兄弟サブモジュール間の相互参照を持たない。

pub mod auth;
pub mod helix;
pub mod irc;
