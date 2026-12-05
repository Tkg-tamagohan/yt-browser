//! `src-tauri` 側のユーティリティ層。
//!
//! UI 非依存の共有ユーティリティは `ytb_core::util` から再エクスポートし、
//! Tauri / WebView2 固有の `webview_suspend` のみをこのクレートに保持する。

pub(crate) mod webview_suspend;
pub(crate) use ytb_core::util::*;
