//! `ytb-core`: yt-browser の UI 非依存コアライブラリ。
//!
//! モジュール依存方向は 2 層一方向（ドメイン層 → 下位共有層 `db`・`model`・`util`・`ports`）を
//! 維持し、Tauri および WebView への依存を一切持たない。

pub mod chat;
pub mod db;
pub mod deep_link;
pub mod deps;
pub mod diag;
pub mod feed;
pub mod filter;
pub mod innertube;
pub mod livewait;
pub mod metaresolve;
pub mod model;
pub mod mpv;
pub mod native_host;
pub mod ports;
pub mod sponsor;
pub mod twitch;
pub mod twitch_session;
pub mod updater;
pub mod util;
pub mod workflow;
pub mod yt;
pub mod ytapi;
