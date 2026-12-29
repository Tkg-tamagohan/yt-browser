//! `ytb-player` 連続再生キュー向けの `load-manifest` ストリーム先読み解決器と
//! 3 状態スロット（Phase 4B-4 / Issue #352）。
//!
//! モジュール依存方向は `player -> prefetch -> crate::yt` の一方向に固定し、
//! `ytb-core` から `ytb-player` へのクレート依存は一切持たない。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use crate::db::Db;
use crate::yt::YtDlpResolver;

mod controller;
mod dns;
mod hover;
mod manifest;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use super::manifest_cache::{
    IpcManifestPayload, IpcManifestStreamSource, IpcManifestSubtitleSource, ManifestCache,
};
pub(crate) use super::manifest_cache::{PrefetchKey, PrefetchedManifest};
pub(crate) use controller::PrefetchController;
#[cfg(test)]
pub(crate) use controller::{PrefetchAbortGuard, PrefetchSlot, PrefetchWatchValue};
pub(crate) use hover::HoverPrefetchController;
#[cfg(test)]
pub(crate) use manifest::{
    build_load_manifest_command, build_prefetch_ytdlp_args, compute_prefetch_ttl,
    parse_ytdlp_manifest_bytes, MAX_IPC_LINE_BYTES, MAX_IPC_MANIFEST_SUBTITLE_TRACKS,
};
pub(crate) use manifest::{build_load_manifest_command_raw, parse_manifest_resolved_event};
// `crate::mpv::prefetch::*` の `pub(crate)` 再エクスポート面を維持する。
#[allow(unused_imports)]
pub(crate) use super::manifest_cache::is_vod_cacheable_manifest;
#[allow(unused_imports)]
pub(crate) use dns::{prewarm_manifest_dns, resolve_manifest_for_prefetch};
#[allow(unused_imports)]
pub(crate) use manifest::extract_expire_unix;

/// `isolated_perf` シナリオ向けの先読み進捗スナップショット。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefetchStatus {
    Idle,
    InFlight(String),
    Ready(String),
    Failed(String),
}

/// 先読み解決の失敗種別。失敗時は呼び出し側が `loadfile` 経路へ安全にフォールバックする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrefetchError {
    Spawn(String),
    Exit(i32),
    RateLimited,
    Timeout,
    Json(String),
    Malformed(String),
    SecurityRejected(String),
    Cancelled,
}

/// 実行時の最新設定を DB と `YtDlpResolver` から引くための環境コンテキスト。
#[derive(Clone)]
pub(crate) struct PrefetchContext {
    pub(crate) db: Db,
    pub(crate) ytdlp_resolver: YtDlpResolver,
}

/// 切替・先読み時点で算出された実効パラメータ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveYtdlParams {
    pub(crate) ytdl_format: String,
    pub(crate) po_token: Option<String>,
    pub(crate) network_timeout_ms: u64,
    pub(crate) ytdlp_program: String,
    pub(crate) js_runtime_deno: Option<PathBuf>,
}

/// テスト用の先読み解決器差し替えフック。
#[cfg(test)]
pub(crate) type PrefetchResolverHook = Arc<
    dyn Fn(
            PrefetchKey,
            u64,
        )
            -> Pin<Box<dyn Future<Output = Result<PrefetchedManifest, PrefetchError>> + Send>>
        + Send
        + Sync,
>;

#[cfg(not(test))]
#[allow(dead_code)]
pub(crate) type PrefetchResolverHook = Arc<
    dyn Fn(
            PrefetchKey,
            u64,
        )
            -> Pin<Box<dyn Future<Output = Result<PrefetchedManifest, PrefetchError>> + Send>>
        + Send
        + Sync,
>;
