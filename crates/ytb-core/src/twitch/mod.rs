//! Twitch 関連機能（純粋リーフモジュール、Issue #673・#674）。
//!
//! `C-07 (rust-cycles)` 遵守のため、依存先は `crate::model` と `crate::util` のみに限定する。

pub mod auth;
pub mod irc;
