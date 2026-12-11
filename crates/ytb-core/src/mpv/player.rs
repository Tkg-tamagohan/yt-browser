//! mpv プロセス 1 台分の制御。起動・プロパティ監視・再生制御・
//! SponsorBlock 判定を `MpvPlayer` にまとめる。
use super::error_diag::{PlaybackErrorSummary, YtdlErrorBuffer};
use super::player_args::{
    log_file_path, mpv_args, parse_sid, prepare_mpv_log_file, sid_of, sub_tracks_of,
};
pub(crate) use super::player_args::{
    prune_mpv_logs, screenshot_file_name, sync_wheel_lua, SpawnOptions, MPV_LOG_KEEP,
};
#[cfg(test)]
pub(super) use super::player_args::{split_extra_args, video_aspect_of};
#[cfg(test)]
use super::player_events::{
    execute_sponsor_skip, should_retry_load_error, wait_for_load_error_snapshot, SponsorSkipOutcome,
};
use super::prefetch::{
    build_load_manifest_command, PrefetchContext, PrefetchController, PrefetchKey,
    PrefetchResolverHook, PrefetchStatus,
};
use super::spawn::{enable_ytdl_verbose_once, ipc_endpoint, launch, loadfile_replace};
use super::terminal::TerminalTracker;
use super::{
    fit_pip_geometry, fit_pip_size, geometry_already_applied, is_valid_pip_geometry,
    mpv_version_tuple, IpcClient, MpvError, PlayerBackend, DEFAULT_PIP_GEOMETRY,
    MIN_TILE_MPV_VERSION,
};
use super::{IpcError, IpcEvent};
use crate::model::{PlayStatus, PlayerAction, PlayerState, QueueArmItem};
use crate::ports::EventSink;
use crate::util::lock;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tokio::task::JoinHandle;

/// quit 送信後、mpv の自発終了を待つ猶予。
const QUIT_GRACE: Duration = Duration::from_millis(800);

/// 最大化・フルスクリーン解除→geometry 送信の間に挟む猶予。WM の非同期遷移中に届く
/// リサイズ要求は WM/mpv 側でドロップされるため、遷移完了を待つ
/// （実機検証で ~600ms が動作確認された値）。
pub(super) const PWM_TRANSITION_WAIT: Duration = Duration::from_millis(600);

/// `observe_property` で監視する mpv プロパティ（設計書 §4.1）。
const OBSERVED_PROPERTIES: &[(u64, &str)] = &[
    (1, "time-pos"),
    (2, "duration"),
    (3, "pause"),
    (4, "eof-reached"),
    (5, "media-title"),
    (6, "paused-for-cache"),
    (7, "video-params"),
    (8, "volume"),
    (9, "speed"),
    // 音声出力先（FR-32、仕様決定 BA）。カードの選択表示に現在値が要る
    (10, "audio-device"),
    // 字幕選択（FR-40、仕様決定 BP）。track-list の sub エントリで
    // ドロップダウンの選択肢を作り、sid で現在値を追従する
    (11, "track-list"),
    (12, "sid"),
    // フルスクリーン状態（FR-103、仕様決定 EJ）。フルスクリーン中の
    // PiP geometry 再適用抑止と連続再生・respawn 時の維持・復元に使う
    (13, "fullscreen"),
];

/// `loadfile` 処理中としてウォッチドッグ判定を猶予する上限（仕様決定 BE）。
/// yt-dlp 解決とストリームオープンでプレイループが正常に詰まる期間を
/// 誤検知しないための猶予で、これを超えたらオープン自体の wedge として扱う。
pub(crate) const LOADING_GRACE: Duration = Duration::from_secs(90);
/// 再起動後の回復判定窓。`file-loaded` 到達からこの時間だけ稼働した
/// インスタンスは回復済みとみなし、連続再起動カウントをリセットする。
pub(crate) const RECOVERY_WINDOW: Duration = Duration::from_secs(30);
/// 回復判定のないまま許容する自動再起動の上限（仕様決定 BE）。
/// 超過時は通常の終端 reason=error 経路へ切り替える。
pub(crate) const MAX_RESTARTS: u32 = 3;

/// `file-loaded` 前の読み込み失敗に対する自動再送の遅延（BG-9、仕様決定 BJ）。
const LOAD_RETRY_DELAY: Duration = Duration::from_millis(1500);

/// ロード失敗の自動再送の予約状態（BG-9、仕様決定 BJ）。
/// loadfile 1 回につき再送を 1 回だけ許す。
#[derive(Default)]
struct LoadRetryState {
    spec: Option<LoadSpec>,
    /// 発行世代（`arm` のたびに +1）。遅延中に別のロードへ置き換わった
    /// 古い再送を弾く照合に使う。
    gen: u64,
}

/// 直近ロードの発行方式（`loadfile` か `load-manifest` か）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadMethod {
    Loadfile,
    PrefetchedManifest,
}

/// 最後に発行したロードのパラメータ。
struct LoadSpec {
    url: String,
    options: serde_json::Value,
    gen: u64,
    method: LoadMethod,
    /// 通常の `loadfile` に対して 1 回自動再送済みか。
    retried: bool,
    /// `PrefetchedManifest` からの `loadfile` フォールバックを 1 回実行済みか。
    manifest_fallback_used: bool,
}

impl LoadRetryState {
    /// 新しい `loadfile` の発行を記録し、再送回数をリセットする。
    fn arm(&mut self, url: &str, options: serde_json::Value) {
        self.arm_with_method(url, options, LoadMethod::Loadfile);
    }

    /// 新しい `load-manifest` の発行を記録する（失敗時は最大 1 回 `loadfile` へ即時フォールバック）。
    fn arm_manifest(&mut self, url: &str, options: serde_json::Value) {
        self.arm_with_method(url, options, LoadMethod::PrefetchedManifest);
    }

    fn arm_with_method(&mut self, url: &str, options: serde_json::Value, method: LoadMethod) {
        self.gen += 1;
        self.spec = Some(LoadSpec {
            url: url.to_string(),
            options,
            gen: self.gen,
            method,
            retried: false,
            manifest_fallback_used: false,
        });
    }

    fn is_prefetched_manifest(&self) -> bool {
        self.spec.as_ref().is_some_and(|s| {
            s.method == LoadMethod::PrefetchedManifest && !s.manifest_fallback_used
        })
    }

    /// 再送を 1 回だけ予約する（通常 `loadfile` 互換 API）。
    #[cfg(test)]
    fn begin_retry(&mut self) -> Option<u64> {
        let spec = self.spec.as_mut().filter(|s| !s.retried)?;
        spec.retried = true;
        Some(spec.gen)
    }

    /// 失敗時の再試行種別を決定する。
    /// `PrefetchedManifest` 初回失敗時は即時 `loadfile` フォールバック（`true`）を最大 1 回だけ許可し、
    /// 以降の再試行は通常の `loadfile` 1 回自動再送（`false`）へ合流して無限ループを防ぐ。
    fn begin_retry_or_fallback(&mut self) -> Option<(u64, bool)> {
        let spec = self.spec.as_mut()?;
        if spec.method == LoadMethod::PrefetchedManifest && !spec.manifest_fallback_used {
            spec.manifest_fallback_used = true;
            spec.method = LoadMethod::Loadfile;
            return Some((spec.gen, true));
        }
        if spec.retried {
            return None;
        }
        spec.retried = true;
        Some((spec.gen, false))
    }

    /// 世代が一致する再送対象のパラメータを返す。世代ずれは None。
    fn spec_for(&self, gen: u64) -> Option<(String, serde_json::Value)> {
        self.spec
            .as_ref()
            .filter(|s| s.gen == gen)
            .map(|s| (s.url.clone(), s.options.clone()))
    }
}

/// `ended_tx` で emitter へ伝える終了通知（FR-95、仕様決定 EA）。
/// `file-loaded` 前の `reason="error"` 失敗時のみ `error_kind` / `error_detail` を付与する。
/// `kept_open` は `--keep-open=yes` の `eof-reached=true` 経由の EOF 終端（旧ファイルが
/// 未アンロードで `loadfile replace` 時に `end-file(stop)` が発生する経路）のときのみ `true`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EndedSignal {
    pub reason: String,
    pub kept_open: bool,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
}

impl EndedSignal {
    pub(crate) fn plain(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            kept_open: false,
            error_kind: None,
            error_detail: None,
        }
    }

    pub(super) fn eof_kept_open() -> Self {
        Self {
            reason: "eof".to_string(),
            kept_open: true,
            error_kind: None,
            error_detail: None,
        }
    }

    pub(super) fn with_error(summary: PlaybackErrorSummary) -> Self {
        Self {
            reason: "error".to_string(),
            kept_open: false,
            error_kind: Some(summary.kind.as_str().to_string()),
            error_detail: summary.detail,
        }
    }
}

/// ロード失敗の自動再送予約の成否（世代照合を含む）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryAttempt {
    /// 待機中に新規読み込みやポンプ停止が起き、世代が失効した。
    Stale,
    /// `load-manifest` 失敗に対し、`LOAD_RETRY_DELAY` なしで最大 1 回だけ `loadfile` へフォールバックする。
    ManifestFallbackToLoadfile(u64),
    /// 自動再送を 1 回予約した（値は `LoadRetryState` の世代）。
    Scheduled(u64),
    /// 既に再送済み、または再送対象が未武装。
    Exhausted,
}

/// IPC イベントポンプの開始関数。player はイベント変換の実装を直接参照せず、
/// 起動側から注入された関数だけを呼ぶ（mpv 内サブモジュール循環の防止）。
pub(crate) type EventPumpFn =
    fn(Arc<MpvPlayer>, mpsc::Receiver<IpcEvent>) -> Pin<Box<dyn Future<Output = ()> + Send>>;

/// `file-loaded` 到達時の TTFF 計測種別（`YB_PERF_LOG=1` 時のみ使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadMeasureKind {
    /// 初回 `play()` 起動からの TTFF（M4）。
    Initial,
    /// 連続再生キュー次項目切替からの TTFF（Phase 4B-3/4B-4、値は `"loadfile"` / `"load-manifest"`）。
    QueueSwitch(&'static str),
}

/// 単窓・4 窓再生のフレームドロップ率算出用スナップショット（Phase 4B-3）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDropSnapshot {
    pub frame_drop_count: Option<u64>,
    pub fps: f64,
    pub time_pos: f64,
}

pub(crate) fn parse_frame_drop_count(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v.round() as u64)
        })
}

/// `MpvPlayer::spawn` 途中でフューチャがキャンセルされた場合に `event_pump` を即座に中断し、
/// `Arc<MpvPlayer>` の強参照サイクルとワーカープロセス残留を防ぐ RAII ガード。
struct SpawnPumpGuard(Option<tokio::task::AbortHandle>);

impl SpawnPumpGuard {
    fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for SpawnPumpGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// mpv プロセス 1 台分の制御ハンドル。
pub(crate) struct MpvPlayer {
    instance_id: u32,
    /// IPC クライアント。再起動（仕様決定 BE）で新プロセス側へ差し替えるため
    /// RwLock で保持する。差し替え中に旧クライアントへ進行したコマンドは
    /// Closed で失敗し、操作エラーとして表面化する。
    ipc: RwLock<IpcClient>,
    /// イベントポンプ（IPC イベント→状態変換）。再起動で旧ポンプを abort して
    /// 新しい ev_rx 側へ張り替えるため、player 内部で所有する。
    pump: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// イベントポンプ開始関数。実装は mpv モジュールの上位側から注入する。
    event_pump_fn: EventPumpFn,
    /// wait/kill のため tokio Mutex で保持（async 文脈で &mut を取る）。
    child: tokio::sync::Mutex<tokio::process::Child>,
    socket_path: PathBuf,
    /// 再起動時に再利用する起動条件。動画・画質・PiP は差し替え時に
    /// 現在値で上書きして使う。
    spawn_opts: Mutex<SpawnOptions>,
    /// spawn の世代（初回=1、再起動ごとに +1）。ログファイル名の世代番号に使う。
    spawn_gen: AtomicU32,
    /// 回復判定のないまま続いた自動再起動の回数。
    restarts: AtomicU32,
    /// 直近の `file-loaded` 到達時刻。回復判定（仕様決定 BE）に使う。
    /// 未受信は None（起動直後の wedge は回復前の継続として数える）。
    last_healthy: Mutex<Option<Instant>>,
    /// `loadfile` 処理中の開始時刻。猶予中はウォッチドッグの無応答判定を
    /// 止める（オープン中はプレイループが正常に詰まるため）。
    loading_since: Mutex<Option<Instant>>,
    /// 再生要求・切替要求の開始時刻（M4 / Phase 4B-3 計測用、`YB_PERF_LOG=1` 指定時のみ設定）。
    play_requested_at: Mutex<Option<(LoadMeasureKind, Instant)>>,
    /// `file-loaded` 到達回数（`isolated_perf` シナリオの同期待機用）。
    file_loaded_tx: watch::Sender<u64>,
    /// `file-loaded` 前の失敗への自動再送の予約状態
    /// （BG-9・仕様決定 BJ）。発行のたびに世代が進む。
    load_retry: Mutex<LoadRetryState>,
    /// `ytdl_hook` のエラー・警告・終端印の保持バッファ（FR-95、仕様決定 EA）。
    pub(super) ytdl_errors: Mutex<YtdlErrorBuffer>,
    /// 終端印到着・新規ロード開始・ポンプ停止・切断を待機中タスクへ知らせる通知口。
    pub(super) ytdl_signal_tx: watch::Sender<u64>,
    /// 新規読み込みおよびポンプ停止の世代番号。200ms 終端印待機中や再送待機中に
    /// 別動画へ切り替わった場合の混線・旧終端送出を防ぐ。
    pub(super) load_gen: AtomicU64,
    /// 自動再起動の直列化。
    respawn_op: tokio::sync::Mutex<()>,
    /// reader タスクが更新し、emitter タスクがサンプリングして UI へ流す。
    pub(super) state: Mutex<PlayerState>,
    /// プロパティ変化（シーク・音量・一時停止切替等）を emitter タスクへ知らせる通知口（Phase 2A / Issue #239）。
    state_dirty: Arc<tokio::sync::Notify>,
    /// 終了通知（end-file / ソケット切断）。
    pub(super) ended_tx: broadcast::Sender<EndedSignal>,
    /// 終端判定と意図的リロードの区別。
    pub(super) terminal: TerminalTracker,
    /// `sponsor://skipped` の送出に使う（設計書 §3.2）。
    pub(super) events: Arc<dyn EventSink>,
    /// SponsorBlock の区間と発火済みフラグ（設計書 §4.4）。
    pub(super) sponsor: Mutex<SponsorState>,
    /// PiP 化で解除した最大化状態。PiP 解除時に復元する。
    pip_prev_maximized: Mutex<bool>,
    /// PiP 化で解除したフルスクリーン状態（FR-103、仕様決定 EJ）。PiP 解除時に復元する。
    pip_prev_fullscreen: Mutex<bool>,
    /// フルスクリーン現在値と、フルスクリーン中に抑止された PiP 再適用の保留状態
    /// （FR-103、仕様決定 EJ）。
    pub(super) fs_pip: Mutex<FullscreenPipState>,
    /// PiP 中の基底 geometry（`pip.geometry` 設定値、`WxH±x±y`）。
    /// 追従時の上限枠として使う。非 PiP では None。
    pip_base: Mutex<Option<String>>,
    /// PiP サイズの動画アスペクト比への追従フラグ（`pip.fit_aspect`、
    /// 仕様決定 AL）。spawn 時と set_pip・設定変更で更新する。
    pub(super) pip_fit: Mutex<bool>,
    /// 直近の `video-params` 由来の表示アスペクト比。未取得は None。
    pub(super) video_aspect: Mutex<Option<f64>>,
    /// 最後に mpv へ送った geometry 値。同一値の再送信を抑止する。
    /// PiP 起動時は起動引数の値で初期化する。
    pip_sent: Mutex<Option<String>>,
    /// 連続再生の武装キュー（FR-10、仕様決定 S・AD）。
    /// 終端のたびに emitter が先頭を取り出して同一 mpv で再生する。
    /// 将来の項目をまとめて登録する方式で、継続のたびにフロントの
    /// 再武装を待つ設計（再武装が終端に間に合わず途切れる競合があった）を
    /// 置き換えたもの（仕様決定 AD）。
    pub(super) armed: Mutex<ArmedQueue>,
    /// 起動バックエンド（`mpv` では先読みを一切起動しない）。
    backend: PlayerBackend,
    /// プレイヤーカード上で明示指定された画質式（`PlayerAction::Quality` 実行時に更新）。
    explicit_format: Mutex<Option<String>>,
    /// ワーカーへ直近適用済みの `ytdl-format`（`loadfile` フォールバック時の差分同期用）。
    applied_ytdl_format: Mutex<String>,
    /// ワーカーへ直近適用済みの正規化済み PO Token（`loadfile` フォールバック時の差分同期用）。
    applied_po_token: Mutex<Option<String>>,
    /// 現在の読み込みが `file-loaded` へ到達済みか（ライブ配信 `duration == 0.0` を含む再生中判定）。
    current_file_loaded: AtomicBool,
    /// 現在の読み込みが `eof-reached` に達しているか。
    eof_reached: AtomicBool,
    /// `ytb-player` 向けの次項目ストリーム先読み調停器（最大 1 件・3 状態スロット）。
    prefetch: Arc<PrefetchController>,
    /// set_pip の遷移を直列化する。並行呼び出しが state.pip のチェックを
    /// 同時に通過して保存値や mpv プロパティを競合させるのを防ぐ
    pip_op: tokio::sync::Mutex<()>,
    /// event_pump から逃がした PiP geometry 再適用の世代番号（連打時は最新だけ適用する）。
    pub(super) pip_reapply_seq: AtomicU64,
    /// SponsorBlock 状態世代。動画切替・再起動でインクリメントし、飛行中の seek が
    /// 切替後の動画へ副作用を及ぼさないようにする。
    pub(super) sponsor_gen: AtomicU64,
    /// 動画切替（`load_video` / `respawn`）と SponsorBlock 予約シークの境界を
    /// 直列化し、切替後の次動画へ旧動画のスキップシークが送られないようにする。
    pub(super) video_switch_op: tokio::sync::Mutex<()>,
    /// wheel.lua（ホイール・コマ送り無音化スクリプト）を mpv に読み込ませたか。
    /// 書き出し失敗で未搭載のとき、UI のコマ送りは無音化なしの
    /// `frame-step` 直送信へ縮退する（無応答にならないためのフォールバック）。
    has_wheel_script: bool,
    /// `ytdl-raw-options` へ `verbose=` を追記済みか（#238）。
    /// 通常起動時は付与せず、`retry_failed_load` の初回実行時のみ 1 回だけ追記する。
    /// `respawn` で新プロセスへ差し替えたときは `false` に戻す。
    ytdl_verbose_enabled: AtomicBool,
}

/// フルスクリーン状態と PiP アスペクト追従再適用の保留管理（FR-103、仕様決定 EJ）。
/// `fullscreen == true` の間は `set_property geometry` によるアスペクト再適用を抑止し、
/// フルスクリーン解除時（`true -> false`）に `pip && pip_fit` なら遅延再適用を発火させる。
/// また、`set_pip(true)` による明示的なフルスクリーン解除の世代（`explicit_exit_gen`）を
/// 追跡し、非直列化で並行する `load_video_inner` のフルスクリーン再保証が
/// PiP 化をフルスクリーンへ引き戻す競合を防ぐ。
#[derive(Default)]
pub(super) struct FullscreenPipState {
    /// mpv の `fullscreen` プロパティ現在値（`OBSERVED_PROPERTIES` で追従）。
    pub(super) active: bool,
    /// フルスクリーン中に PiP アスペクト追従の再適用が抑止されたか。
    pub(super) reapply_pending: bool,
    /// `set_pip(true)` による明示的なフルスクリーン解除の世代番号。
    pub(super) explicit_exit_gen: u64,
}

impl FullscreenPipState {
    /// `load_video_inner` 開始時の `(fullscreen 現在値, 明示解除世代)` を取得する。
    pub(super) fn snapshot_for_load(&self) -> (bool, u64) {
        (self.active, self.explicit_exit_gen)
    }

    /// `set_pip(true)` で `set_property fullscreen false` を送信した直後に呼び、
    /// `active` を同期的に落としつつ明示解除世代を進める。
    pub(super) fn mark_explicit_exit(&mut self) {
        self.active = false;
        self.reapply_pending = false;
        self.explicit_exit_gen = self.explicit_exit_gen.wrapping_add(1);
    }

    /// `load_video_inner` の `loadfile` 後にフルスクリーンを再保証してよいか判定する。
    /// ロード開始前にフルスクリーンであり、かつその間に `set_pip(true)` の明示解除が
    /// 割り込んでいない（世代一致）場合のみ `true` を返す。
    pub(super) fn should_reassert_fullscreen(&self, was_fullscreen: bool, exit_gen: u64) -> bool {
        was_fullscreen && self.explicit_exit_gen == exit_gen
    }
    /// `fullscreen` プロパティ変化を反映し、フルスクリーン解除時の遅延再適用が
    /// 必要かどうかを返す。
    pub(super) fn on_fullscreen_change(
        &mut self,
        is_fs: bool,
        is_pip: bool,
        pip_fit: bool,
    ) -> bool {
        let was_fs = std::mem::replace(&mut self.active, is_fs);
        if was_fs && !is_fs {
            let pending = std::mem::take(&mut self.reapply_pending);
            return pending && is_pip && pip_fit;
        }
        false
    }

    /// `video-params` でアスペクト比が変化したとき、即時再適用すべきかを判定する。
    /// フルスクリーン中なら再適用を保留して `false` を返す。
    pub(super) fn on_aspect_change_needs_reapply(&mut self, is_pip: bool, pip_fit: bool) -> bool {
        if !is_pip || !pip_fit {
            return false;
        }
        if self.active {
            self.reapply_pending = true;
            return false;
        }
        true
    }

    /// `reapply_pip_geometry` 実行直前の二重防御。非 PiP なら保留を消して抑止、
    /// フルスクリーン中なら保留を立てて抑止、それ以外は保留を消して適用許可を返す。
    pub(super) fn check_or_defer_reapply(&mut self, is_pip: bool) -> bool {
        if !is_pip {
            self.reapply_pending = false;
            return false;
        }
        if self.active {
            self.reapply_pending = true;
            return false;
        }
        self.reapply_pending = false;
        true
    }

    /// PiP 切替や解除時に保留フラグを消す。
    pub(super) fn clear_pending(&mut self) {
        self.reapply_pending = false;
    }

    /// 自動再起動（`respawn`）前のフルスクリーン状態を返し、保留フラグを初期化する。
    pub(super) fn take_for_respawn(&mut self) -> bool {
        self.reapply_pending = false;
        self.active
    }
}

/// 自動再起動（`respawn`）後に新プロセスへ復元する実行時プロパティ一覧を構築する
/// （仕様決定 BE・EJ）。フルスクリーンは `was_fullscreen == true` のときだけ送る。
pub(super) fn respawn_restore_properties(
    snap: &PlayerState,
    was_fullscreen: bool,
) -> Vec<(&'static str, serde_json::Value)> {
    let mut props = vec![
        ("volume", json!(snap.volume)),
        ("speed", json!(snap.speed)),
        ("audio-device", json!(snap.audio_device)),
        ("pause", json!(snap.pause)),
    ];
    if was_fullscreen {
        props.push(("fullscreen", json!(true)));
    }
    props
}

/// 連続再生の武装キュー。終端ごとに先頭を消費し、`loop_all` なら
/// 消費分を末尾へ戻して循環させる。フロントの再武装を待たずに
/// 複数項目先まで継続できる（仕様決定 AD）。
/// 項目は `QueueArmItem`（uid＋video_id の対）で、取り出した uid は
/// `player://ended` の `continued_uid` としてフロントへ返す
/// （BG-10、仕様決定 BK）。
/// `seq` は取り出しの世代番号（取り出しのたびに +1）。set_queue の
/// 置き換え時に世代を比較し、古いイベントに基づく置換を拒否する。
/// set_queue ではリセットしない（置き換えは意図の更新であり、
/// 消費済み項目を取り消さない）。
#[derive(Default)]
pub(super) struct ArmedQueue {
    items: VecDeque<QueueArmItem>,
    loop_all: bool,
    seq: u64,
    /// 直近に `take_next` で取り出して読み込み・再生中の項目の uid。
    /// 再生中項目がキューから削除された後にエラー終端したとき、残存項目へ誤算入しないために追跡する（FR-95）。
    current_uid: Option<i64>,
    /// `loop_all` 時に `file-loaded` を挟まずエラー終端した現行キュー項目の uid 集合。
    /// 現行 `items` の全項目がこの集合に含まれたら無限ループを止める（FR-95）。
    failed_uids: HashSet<i64>,
}

impl ArmedQueue {
    /// 武装の登録（`player_set_queue` 経路の本体）。
    /// `base_seq` 指定時は現在世代と一致するときだけ置き換える。
    /// 世代ずれは置き換えず false を返す。
    /// `current_video_id` は初回武装時（`current_uid` 未設定かつ `loop_all`）に
    /// 末尾の現在項目 `uid` を捕捉し、初回ロード中に重複動画の現在項目が削除されても
    /// 残存する同一動画の別 `uid` と取り違えないために使う（FR-95）。
    fn set(
        &mut self,
        items: Vec<QueueArmItem>,
        loop_all: bool,
        base_seq: Option<u64>,
        current_video_id: Option<&str>,
    ) -> bool {
        if base_seq.is_some_and(|s| s != self.seq) {
            return false;
        }
        self.items = items.into();
        self.loop_all = loop_all;
        if self.items.is_empty() {
            self.current_uid = None;
            self.failed_uids.clear();
        } else {
            if loop_all && self.current_uid.is_none() {
                if let Some(vid) = current_video_id {
                    self.current_uid = self
                        .items
                        .back()
                        .filter(|it| it.video_id == vid)
                        .map(|it| it.uid);
                }
            }
            let valid: HashSet<i64> = self.items.iter().map(|it| it.uid).collect();
            self.failed_uids.retain(|uid| valid.contains(uid));
        }
        true
    }

    /// 次に再生される武装キューの先頭項目を非破壊で参照する（先読み対象決定用）。
    pub(super) fn peek_next(&self) -> Option<&QueueArmItem> {
        self.items.front()
    }

    /// `file-loaded` 到達時に連続エラー記録をリセットする。
    pub(super) fn reset_error_streak(&mut self) {
        self.failed_uids.clear();
    }

    /// 先頭を取り出す。`loop_all` のとき取り出した項目を末尾へ戻し、
    /// キューが枯渇しない。取り出しのたびに世代番号を進める
    /// （空なら世代も据え置き）。
    fn take_next(&mut self) -> Option<QueueArmItem> {
        let next = self.items.pop_front()?;
        self.seq += 1;
        self.current_uid = Some(next.uid);
        if self.loop_all {
            self.items.push_back(next.clone());
        }
        Some(next)
    }

    /// 終端理由と終了した動画 ID を考慮して次項目を取り出す（FR-95、仕様決定 EA）。
    /// `loop_all` 時にエラー終端した項目が現行のループ対象に含まれている場合のみその `uid` を
    /// 失敗済みとして記録し、現行ループの全項目が失敗済みになった時点で継続を打ち切って `None` を返す。
    /// 読み込み中に削除された項目の失敗は残存項目に対して数えないため、残り 1 件の未再生項目を
    /// 巻き添えで打ち切るのを防ぐ。
    fn take_next_for_end(&mut self, reason: &str, ended_video_id: &str) -> Option<QueueArmItem> {
        if reason != "error" {
            self.failed_uids.clear();
            return self.take_next();
        }
        if self.loop_all {
            if self.items.is_empty() {
                return None;
            }
            let failed_uid = match self.current_uid {
                Some(uid) => self.items.iter().any(|it| it.uid == uid).then_some(uid),
                None => self
                    .items
                    .back()
                    .filter(|it| it.video_id == ended_video_id)
                    .map(|it| it.uid),
            };
            if let Some(uid) = failed_uid {
                self.failed_uids.insert(uid);
            }
            if self
                .items
                .iter()
                .all(|it| self.failed_uids.contains(&it.uid))
            {
                return None;
            }
        }
        self.take_next()
    }
}

/// SponsorBlock の判定状態。区間は再生開始後のバックグラウンド取得で差し込まれる。
#[derive(Default)]
pub(crate) struct SponsorState {
    pub(crate) segments: Vec<crate::sponsor::ActiveSegment>,
    /// 各区間につき 1 回だけ発火させるための消化済みインデックス。
    pub(super) fired: HashSet<usize>,
    /// seek 失敗した区間の再試行までの猶予（区間 index → 次回試行可能時刻）。
    pub(super) backoff: HashMap<usize, Instant>,
}

/// 再送予約が現在のロード世代と切断状態に照らして実行可能かを返す。
fn can_execute_load_retry(
    current_load_gen: u64,
    expected_load_gen: u64,
    disconnected: bool,
) -> bool {
    current_load_gen == expected_load_gen && !disconnected
}

/// 連続再生の次項目読み込み前に `TerminalTracker` を整える純粋ヘルパ（FR-95）。
fn prepare_terminal_for_continue(
    terminal: &TerminalTracker,
    reason: &str,
    kept_open: bool,
) -> bool {
    if kept_open {
        terminal.begin_replace();
        terminal.clear_ended_reason();
        return true;
    }
    if matches!(reason, "eof" | "error") {
        terminal.clear_ended_reason();
        terminal.mark_loading_started();
    }
    false
}

/// 取得要求時の世代・動画 ID が現在と一致する場合のみ SponsorBlock 区間を差し込む。
fn apply_sponsor_segments_if_current(
    sponsor: &Mutex<SponsorState>,
    sponsor_gen: &AtomicU64,
    current_video_id: &str,
    expected_gen: u64,
    expected_video_id: &str,
    segments: Vec<crate::sponsor::ActiveSegment>,
) -> bool {
    let mut sp = lock(sponsor);
    if sponsor_gen.load(Ordering::Acquire) != expected_gen || current_video_id != expected_video_id
    {
        return false;
    }
    sp.segments = segments;
    true
}

/// `load_video_inner` が `video_switch_op` 内で `TerminalTracker` を整える方式。
enum LoadTerminalPrep<'a> {
    /// `switch_video`: 未アンロード時のみ replace 予約を張る。
    Replace,
    /// `continue_video`: 終端理由と `kept_open` に応じて次項目読み込み向けに整える。
    Continue { reason: &'a str, kept_open: bool },
}

impl MpvPlayer {
    /// mpv を起動し、IPC ソケットに接続してプロパティ監視とファイルロードを行う。
    /// イベントポンプ（IPC イベント→状態変換）は player 内部が所有し、
    /// 終了・再起動の経路で張り替える。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn(
        instance_id: u32,
        socket_dir: &Path,
        opts: SpawnOptions,
        event_pump_fn: EventPumpFn,
        events: Arc<dyn EventSink>,
        play_requested_at: Option<Instant>,
        prefetch_ctx: Option<PrefetchContext>,
        explicit_format: Option<String>,
        prefetch_resolver_override: Option<PrefetchResolverHook>,
    ) -> Result<Arc<Self>, MpvError> {
        let socket_path = ipc_endpoint(socket_dir, instance_id);
        // 同名ソケットが残っていれば掃除する（前回プロセスの残骸対策）
        let _ = tokio::fs::remove_file(&socket_path).await;

        let log_file = log_file_path(&opts, instance_id, 1);
        if let Some(ref path) = log_file {
            prepare_mpv_log_file(path);
        }
        let args = mpv_args(&opts, &socket_path, log_file);
        let (child, ipc, ev_rx) = launch(
            &opts.worker_program,
            opts.backend,
            &socket_path,
            &args,
            OBSERVED_PROPERTIES,
        )
        .await?;

        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(0u64);
        let normalized_po_token = opts
            .po_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let prefetch = PrefetchController::new(
            opts.backend,
            prefetch_ctx,
            opts.ytdl_format.clone(),
            normalized_po_token.clone(),
            opts.network_timeout_ms,
            opts.ytdlp_path.clone(),
            prefetch_resolver_override,
        );
        let player = Arc::new(Self {
            instance_id,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn,
            child: tokio::sync::Mutex::new(child),
            socket_path,
            spawn_opts: Mutex::new(opts.clone()),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(play_requested_at.map(|t| (LoadMeasureKind::Initial, t))),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: Mutex::new(PlayerState {
                instance_id,
                video_id: opts.video_id.clone(),
                pause: false,
                position: 0.0,
                duration: 0.0,
                fps: 0.0,
                state: PlayStatus::Idle,
                // 起動引数で指定した初期値（FR-39）。監視経由で実値へ追従する
                volume: opts.initial_volume,
                speed: opts.initial_speed,
                media_title: String::new(),
                pip: opts.pip_geometry.is_some(),
                format: opts.ytdl_format.clone(),
                // 起動直後は mpv 既定。監視経由で実値へ追従する
                audio_device: "auto".to_string(),
                // 字幕は track-list 未到着の間は空・自動選択として扱う（FR-40）
                sub_tracks: Vec::new(),
                sid: "auto".to_string(),
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events,
            sponsor: Mutex::new(SponsorState::default()),
            pip_prev_maximized: Mutex::new(false),
            pip_prev_fullscreen: Mutex::new(false),
            fs_pip: Mutex::new(FullscreenPipState::default()),
            pip_base: Mutex::new(opts.pip_geometry.clone()),
            pip_fit: Mutex::new(opts.pip_fit_aspect),
            video_aspect: Mutex::new(None),
            // PiP 起動時は --geometry で適用済みの値を記録しておく
            pip_sent: Mutex::new(opts.pip_geometry.clone()),
            pip_op: tokio::sync::Mutex::new(()),
            pip_reapply_seq: AtomicU64::new(0),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend: opts.backend,
            explicit_format: Mutex::new(explicit_format),
            applied_ytdl_format: Mutex::new(opts.ytdl_format.clone()),
            applied_po_token: Mutex::new(normalized_po_token),
            current_file_loaded: AtomicBool::new(false),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: opts.wheel_script.is_some(),
        });

        // IPC イベント → 状態スナップショット/終了通知への変換ポンプ。
        // `loadfile_replace` 待機中に `spawn` フューチャが `abort()` されると、
        // `event_pump` が保持する `Arc<MpvPlayer>` 強参照サイクルにより `MpvPlayer` が Drop されず
        // 子プロセスが孤立残留するため、成功返却まで `AbortHandle` を RAII ガードで保護する。
        let pump_handle = tokio::spawn((player.event_pump_fn)(player.clone(), ev_rx));
        let mut pump_guard = SpawnPumpGuard::new(pump_handle.abort_handle());
        *player.pump.lock().await = Some(pump_handle);

        // ファイルロード（レジューム位置つき）。mpv 0.38 で loadfile の引数形式が
        // 変わったため loadfile_replace が新旧両形式に対応する。
        // options の値は文字列のみ受ける mpv（0.34 系など）があるため文字列で渡す。
        let url = format!("https://www.youtube.com/watch?v={}", player.video_id());
        let options = json!({ "start": format!("{}", opts.start_sec) });
        player.arm_load(&url, options.clone());
        if let Err(e) = loadfile_replace(&*player.ipc.read().await, &url, options).await {
            player.end_loading();
            // この時点ではまだマネージャ未登録なので、ここで mpv を確実に止める。
            pump_guard.disarm();
            player.abort_pump().await;
            player.shutdown().await;
            return Err(MpvError::Ipc(e));
        }
        pump_guard.disarm();
        Ok(player)
    }

    pub(crate) fn instance_id(&self) -> u32 {
        self.instance_id
    }

    /// 再生要求・切替要求から現在までの経過ミリ秒と種別を 1 回だけ消費して返す（M4 / Phase 4B-3 計測用）。
    pub(super) fn take_load_requested_elapsed_ms(&self) -> Option<(LoadMeasureKind, f64)> {
        lock(&self.play_requested_at)
            .take()
            .map(|(kind, t)| (kind, t.elapsed().as_secs_f64() * 1000.0))
    }

    /// 計測待ちの再生・切替タイムスタンプを破棄する（失敗・切断時の誤計測防止）。
    pub(super) fn clear_load_requested_at(&self) {
        *lock(&self.play_requested_at) = None;
    }

    /// `file-loaded` 到達回数の監視チャネルを購読する（`isolated_perf` 同期待機用）。
    pub(crate) fn subscribe_file_loaded(&self) -> watch::Receiver<u64> {
        self.file_loaded_tx.subscribe()
    }

    /// `isolated_perf` 用: `ytb-player` 時の先読み進捗監視チャネルを購読する（`mpv` は `None`）。
    pub(crate) fn subscribe_prefetch_settled(&self) -> Option<watch::Receiver<PrefetchStatus>> {
        self.prefetch.subscribe_status()
    }

    /// `sponsor://segments` など、管理側からのイベント送出に使う（FR-36）。
    pub(crate) fn events(&self) -> &Arc<dyn EventSink> {
        &self.events
    }

    pub(crate) fn video_id(&self) -> String {
        lock(&self.state).video_id.clone()
    }

    /// 指定動画を再生中であれば現在の再生位置（秒）を返す。
    /// スナップショット全体の複製を避けるための軽量参照用（FR-24）。
    pub(crate) fn position_if_video(&self, video_id: &str) -> Option<f64> {
        let st = lock(&self.state);
        (st.video_id == video_id).then_some(st.position)
    }

    /// 指定動画を再生中かどうかを返す（`String` 複製なしの判定用）。
    pub(crate) fn is_playing_video(&self, video_id: &str) -> bool {
        lock(&self.state).video_id == video_id
    }

    /// 現在状態のスナップショット。
    pub(crate) fn snapshot(&self) -> PlayerState {
        lock(&self.state).clone()
    }

    /// 終了通知を購読する。
    pub(crate) fn subscribe_ended(&self) -> broadcast::Receiver<EndedSignal> {
        self.ended_tx.subscribe()
    }

    /// 終端理由が eof（最後まで再生）なら true。close 時の保存判定に使う。
    pub(crate) fn terminal_completed(&self) -> bool {
        self.terminal.completed()
    }

    /// 終端理由と終了した動画 ID を考慮して武装キューの先頭を取り出す（emitter の終端分岐で 1 回消費）。
    /// `loop_all` 時の無限エラー再読み込み抑止および削除済み項目の誤算入防止を含む（FR-95、仕様決定 EA）。
    pub(crate) fn take_next_for_end(
        &self,
        reason: &str,
        ended_video_id: &str,
    ) -> Option<QueueArmItem> {
        let next = lock(&self.armed).take_next_for_end(reason, ended_video_id)?;
        // ポップ直後から `continue_video` が `take_or_await_for_load` へ入るまでの間に、
        // 並行する `pause=true` 等が一致 `InFlight` を横取りキャンセルしないよう先行保護する。
        self.prefetch.protect_in_flight_for_continue(&next.video_id);
        Some(next)
    }

    /// `close_on_eof=off` の eof 終端でインスタンスを残すときに呼ぶ
    /// （FR-43、仕様決定 BS）。終端理由を解除して後続の終端を受理させる。
    pub(crate) fn rearm_after_eof(&self) {
        self.terminal.rearm_after_eof();
        self.prefetch.cancel_in_flight_on_pause();
    }

    /// 連続再生の次項目読み込み前に `TerminalTracker` を次ファイル向けに整える用途を
    /// `video_switch_op` 内で直列化するための準備指定（FR-95）。
    pub(crate) async fn continue_video(
        &self,
        video_id: &str,
        start_sec: f64,
        reason: &str,
        kept_open: bool,
    ) -> Result<(), MpvError> {
        self.load_video_inner(
            video_id,
            start_sec,
            LoadTerminalPrep::Continue { reason, kept_open },
        )
        .await
    }

    /// SponsorBlock 状態・シークの現在世代番号を返す。
    pub(crate) fn sponsor_generation(&self) -> u64 {
        self.sponsor_gen.load(Ordering::Acquire)
    }

    fn reset_sponsor_state(&self) {
        let mut sp = lock(&self.sponsor);
        // 初期化直前にも世代を進め、並行取得がロック待ちをしていた場合でも旧区間の混入を防ぐ
        self.sponsor_gen.fetch_add(1, Ordering::SeqCst);
        *sp = SponsorState::default();
    }

    /// 取得要求時の世代・動画 ID が現在と一致する場合のみ SponsorBlock 区間を差し込む（設計書 §4.4）。
    pub(crate) fn set_sponsor_segments_if_current(
        &self,
        expected_gen: u64,
        expected_video_id: &str,
        segments: Vec<crate::sponsor::ActiveSegment>,
    ) -> bool {
        let current_video = self.video_id();
        apply_sponsor_segments_if_current(
            &self.sponsor,
            &self.sponsor_gen,
            &current_video,
            expected_gen,
            expected_video_id,
            segments,
        )
    }

    /// 連続再生の武装を登録する（`player_set_queue` 経路）。
    /// `items` は今後再生する項目の順序列（現在項目は含まないが、
    /// 全体ループではフロント側が現在項目を末尾に置いて渡す）。
    /// `loop_all` が true のとき、取り出した項目を末尾へ戻して巡回する。
    /// 1 項目のみのキューは同一項目の繰り返しになる（1 項目ループ）。
    ///
    /// `base_seq` はフロントが計画した時点で見ていた取り出し世代。
    /// 指定があり現在世代と食い違うとき（その間に別の項目を取り出した）
    /// 置き換えを拒否して false を返す。古い置換で消費済みの項目が
    /// 復活する順序ずれを防ぐため。`None` は無条件に適用する。
    /// seq は置き換えでリセットしない。
    pub(crate) fn set_queue(
        &self,
        items: Vec<QueueArmItem>,
        loop_all: bool,
        base_seq: Option<u64>,
    ) -> bool {
        let cur_vid = self.video_id();
        let applied = lock(&self.armed).set(items, loop_all, base_seq, Some(&cur_vid));
        if applied {
            self.reevaluate_prefetch();
        }
        applied
    }

    /// 4 イベントエッジ（`file-loaded` / `set_queue` / `pause` / 設定・画質・PiP 変更）から
    /// 先読みスロットの温存・破棄・起動を再評価する。
    /// `mpv` バックエンド時および非再生中（未ロード・一時停止・EOF・次項目なし）は起動しない。
    pub(crate) fn reevaluate_prefetch(&self) {
        if self.backend != PlayerBackend::YtbPlayer {
            return;
        }
        let head_video_id = lock(&self.armed)
            .peek_next()
            .map(|item| item.video_id.clone());
        let (paused, is_pip) = {
            let st = lock(&self.state);
            (st.pause, st.pip)
        };
        let explicit_format = lock(&self.explicit_format).clone();
        let eligible = self.current_file_loaded.load(Ordering::Acquire)
            && !paused
            && !self.eof_reached.load(Ordering::Acquire)
            && head_video_id.is_some();
        self.prefetch.sync_queue_head(
            eligible,
            head_video_id.as_deref(),
            explicit_format.as_deref(),
            is_pip,
        );
    }

    /// `file-loaded` 到達エッジで再生中フラグを立てて次項目の先読みを起動する。
    pub(super) fn on_file_loaded_for_prefetch(&self) {
        self.current_file_loaded.store(true, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        self.reevaluate_prefetch();
    }

    /// 終端 `end-file` 到達エッジ。継続再生の `continue_video` が直後に先読みを消費できるよう
    /// スロット自体は維持し、新規先読み起動だけを抑止する。
    pub(super) fn on_end_file_for_prefetch(&self) {
        self.current_file_loaded.store(false, Ordering::Release);
    }

    /// 切断・再起動・終了時に進行中の先読みタスクとキャッシュを即時破棄する。
    pub(super) fn cancel_all_prefetch(&self) {
        self.current_file_loaded.store(false, Ordering::Release);
        self.prefetch.cancel_all();
    }

    /// 取り出し世代（`player://ended` に載せてフロントの置換基準に使う）。
    pub(crate) fn armed_seq(&self) -> u64 {
        lock(&self.armed).seq
    }

    /// 生存確認用の軽いコマンド（ウォッチドッグの ping、仕様決定 BE）。
    /// 応答の中身は使わず、届くかどうかだけを見る。
    pub(crate) async fn ping(&self) -> Result<(), MpvError> {
        self.ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!("mpv-version")])
            .await
            .map(|_| ())
            .map_err(MpvError::Ipc)
    }

    /// IPC 受信が止まってからの経過時間（ウォッチドッグの判定入力）。
    pub(crate) async fn ipc_idle(&self) -> Duration {
        self.ipc.read().await.idle_for()
    }

    /// `loadfile` 処理中の開始からの経過。処理中でなければ None。
    pub(crate) fn loading_age(&self) -> Option<Duration> {
        lock(&self.loading_since).map(|t| t.elapsed())
    }

    /// `loadfile` 処理中フラグを立てる。`file-loaded` / 終端 `end-file` /
    /// 切断のいずれかで解除する（event_pump 側の処理と対になる）。
    fn begin_loading(&self) {
        *lock(&self.loading_since) = Some(Instant::now());
    }

    /// `ytdl_signal_tx` を進めて待機中の分類タスクへ状態変化を知らせる。
    pub(super) fn notify_ytdl_signal(&self) {
        self.ytdl_signal_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// loadfile を発行する直前に呼ぶ。処理中フラグを立て、
    /// `file-loaded` 前の失敗への自動再送（BG-9、仕様決定 BJ）で使う
    /// パラメータを世代付きで記録する。あわせて `ytdl_hook` 診断バッファを空にし、
    /// `load_gen` を進めて旧ロード向けの終端印待機タスクを打ち切る（FR-95、仕様決定 EA）。
    fn arm_load(&self, url: &str, options: serde_json::Value) {
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        lock(&self.ytdl_errors).clear();
        self.notify_ytdl_signal();
        self.begin_loading();
        lock(&self.load_retry).arm(url, options);
    }

    fn arm_load_manifest(&self, url: &str, options: serde_json::Value) {
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        lock(&self.ytdl_errors).clear();
        self.notify_ytdl_signal();
        self.begin_loading();
        lock(&self.load_retry).arm_manifest(url, options);
    }

    pub(super) fn is_prefetched_manifest_load(&self, expected_load_gen: u64) -> bool {
        self.load_gen.load(Ordering::SeqCst) == expected_load_gen
            && lock(&self.load_retry).is_prefetched_manifest()
    }

    pub(super) fn end_loading(&self) {
        *lock(&self.loading_since) = None;
    }

    /// `file-loaded` 前の読み込み失敗に対する再試行を 1 回だけ予約する。
    /// - `load-manifest` 初回失敗: `ManifestFallbackToLoadfile`（`LOAD_RETRY_DELAY` なしで最大 1 回 `loadfile` へフォールバック）
    /// - 通常 `loadfile` 失敗: `Scheduled`（BG-9、仕様決定 BJ）
    pub(super) fn try_begin_load_retry(&self, expected_load_gen: u64) -> RetryAttempt {
        let mut retry = lock(&self.load_retry);
        if self.load_gen.load(Ordering::SeqCst) != expected_load_gen {
            return RetryAttempt::Stale;
        }
        let Some((gen, is_manifest_fallback)) = retry.begin_retry_or_fallback() else {
            return RetryAttempt::Exhausted;
        };
        if is_manifest_fallback {
            // `loadfile` フォールバック時は古い先読みキャッシュを破棄し、
            // 以降の FR-95 診断を `loadfile` 側の fresh yt-dlp 出力で分類する。
            self.prefetch.cancel_all();
            lock(&self.ytdl_errors).clear();
            self.terminal.clear_ended_reason();
            RetryAttempt::ManifestFallbackToLoadfile(gen)
        } else {
            lock(&self.ytdl_errors).reset_end_marker_for_retry();
            self.terminal.clear_ended_reason();
            RetryAttempt::Scheduled(gen)
        }
    }

    /// 予約済みの自動再送（または `load-manifest` 失敗時のゼロ待機 `loadfile` フォールバック）。
    /// 遅延の間にインスタンス終了・ポンプ停止・別のロードへの置き換え・IPC 切断が起きた世代は実行しない。
    pub(super) async fn retry_failed_load(
        self: &Arc<Self>,
        retry_gen: u64,
        expected_load_gen: u64,
        immediate_manifest_fallback: bool,
    ) {
        if !immediate_manifest_fallback {
            tokio::time::sleep(LOAD_RETRY_DELAY).await;
        }
        let _switch = self.video_switch_op.lock().await;
        if !can_execute_load_retry(
            self.load_gen.load(Ordering::SeqCst),
            expected_load_gen,
            lock(&self.ytdl_errors).is_disconnected(),
        ) {
            return;
        }
        let spec = lock(&self.load_retry).spec_for(retry_gen);
        let Some((url, options)) = spec else { return };
        if immediate_manifest_fallback {
            tracing::info!(
                instance_id = self.instance_id(),
                "load-manifest 失敗のため待機なしで loadfile 経路へ 1 回フォールバックする"
            );
        } else {
            tracing::info!(
                instance_id = self.instance_id(),
                "ロード失敗のため loadfile を再送する"
            );
        }
        self.terminal.mark_loading_started();
        self.begin_loading();
        let ipc = self.ipc.read().await;
        if immediate_manifest_fallback {
            let is_pip = lock(&self.state).pip;
            let explicit = lock(&self.explicit_format).clone();
            let params = self
                .prefetch
                .resolve_effective_params(explicit.as_deref(), is_pip);
            let sync_cmds = self
                .build_worker_ytdl_sync_commands(&params.ytdl_format, params.po_token.as_deref());
            if !sync_cmds.is_empty() {
                if let Ok(sync_res) = ipc.command_batch(sync_cmds).await {
                    if sync_res.iter().all(Result::is_ok) {
                        self.record_worker_ytdl_applied(
                            &params.ytdl_format,
                            params.po_token.as_deref(),
                        );
                    }
                }
            }
        } else {
            enable_ytdl_verbose_once(&self.ytdl_verbose_enabled, &ipc).await;
        }
        if let Err(e) = loadfile_replace(&ipc, &url, options).await {
            self.terminal.cancel_prepared_replace(false);
            self.end_loading();
            tracing::warn!(
                instance_id = self.instance_id(),
                error = %e,
                "loadfile の再送に失敗"
            );
            self.end_with("error");
        }
    }

    fn build_worker_ytdl_sync_commands(
        &self,
        effective_format: &str,
        effective_po_token: Option<&str>,
    ) -> Vec<Vec<serde_json::Value>> {
        let mut cmds = Vec::new();
        if *lock(&self.applied_ytdl_format) != effective_format {
            cmds.push(vec![
                json!("set_property"),
                json!("ytdl-format"),
                json!(effective_format),
            ]);
        }
        let normalized_po = effective_po_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if *lock(&self.applied_po_token) != normalized_po {
            if let Some(arg) = crate::yt::po_token_extractor_arg(normalized_po.as_deref()) {
                cmds.push(vec![
                    json!("change-list"),
                    json!("ytdl-raw-options"),
                    json!("set"),
                    json!(format!("extractor-args={arg}")),
                ]);
            } else {
                cmds.push(vec![
                    json!("change-list"),
                    json!("ytdl-raw-options"),
                    json!("clr"),
                    json!(""),
                ]);
            }
        }
        cmds
    }

    fn record_worker_ytdl_applied(&self, effective_format: &str, effective_po_token: Option<&str>) {
        *lock(&self.applied_ytdl_format) = effective_format.to_string();
        let normalized_po = effective_po_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut applied_po = lock(&self.applied_po_token);
        if *applied_po != normalized_po {
            *applied_po = normalized_po;
            // `change-list ytdl-raw-options set/clr` で `verbose=` も上書き消去されるため
            // 次回の FR-95 リトライ診断で再付与できるようフラグを戻す。
            self.ytdl_verbose_enabled.store(false, Ordering::Release);
        }
        drop(applied_po);
        lock(&self.state).format = effective_format.to_string();
    }

    /// `file-loaded` 到達の記録（回復判定の基準時刻、仕様決定 BE）。
    pub(super) fn mark_healthy(&self) {
        *lock(&self.last_healthy) = Some(Instant::now());
        self.file_loaded_tx
            .send_modify(|n| *n = n.saturating_add(1));
    }

    /// 直近の `file-loaded` から `window` 以上稼働していれば回復済みとみなす。
    pub(crate) fn healthy_for(&self, window: Duration) -> bool {
        lock(&self.last_healthy).is_some_and(|t| t.elapsed() >= window)
    }

    /// 連続再起動カウンタを 0 に戻す（回復判定が出たときに呼ぶ）。
    pub(crate) fn reset_restarts(&self) {
        self.restarts.store(0, Ordering::SeqCst);
    }

    /// 連続再起動カウンタを進めて試行番号を返す（1 起番）。
    pub(crate) fn bump_restarts(&self) -> u32 {
        self.restarts.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// イベントポンプを止める。再起動・終了のどちらでも旧ポンプを先に
    /// 殺してから後始末を行い、古いイベントを本物の終端にしない。
    /// 進行中のエラー分類待機・再送タスクも世代更新で即時無効化する。
    pub(crate) async fn abort_pump(&self) {
        self.cancel_all_prefetch();
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        self.notify_ytdl_signal();
        if let Some(p) = self.pump.lock().await.take() {
            p.abort();
        }
    }

    /// mpv プロセスを即 kill する。応答しない wedge 状態のインスタンスを
    /// 捨てる用途で、quit コマンドが通らない前提で直接殺す。
    pub(crate) async fn kill_child(&self) {
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// 終了理由を emitter の終端分岐へ注入する。ウォッチドッグの再起動
    /// 打ち切りが、通常の終端処理（履歴保存・ended 送出・掃除）を
    /// 再利用するための口。
    pub(crate) fn end_with(&self, reason: &str) {
        self.clear_load_requested_at();
        let _ = self.ended_tx.send(EndedSignal::plain(reason));
    }

    /// IPC 無応答 wedge からの同一インスタンス再起動（仕様決定 BE）。
    /// 旧プロセスを kill してプロセス・IPC・イベントポンプを差し替え、
    /// 最終スナップショット位置で `loadfile` を再実行する。
    /// `instanceId`・PlayerState・連続再生の武装キューは保持し、
    /// 終了イベントは発火しない（再起動前の mpv プロセスだけを捨てる）。
    /// 失敗時は呼び出し側が打ち切り（終端 reason=error 経路）を決める。
    pub(crate) async fn respawn(self: &Arc<Self>) -> Result<(), MpvError> {
        let _op = self.respawn_op.lock().await;
        // 旧プロセスの wedge IPC を切る前に SponsorBlock 予約を無効化しておく
        self.sponsor_gen.fetch_add(1, Ordering::SeqCst);
        // 先に旧ポンプを止める: kill で上がる Disconnected を本物の終端に
        // しないため。ended_tx は保持するので emitter の購読は維持される
        self.abort_pump().await;
        self.clear_load_requested_at();
        {
            let mut child = self.child.lock().await;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let _ = tokio::fs::remove_file(&self.socket_path).await;

        let generation = self.spawn_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let snap = self.snapshot();
        let was_fullscreen = lock(&self.fs_pip).take_for_respawn();
        // 起動条件は現在値へ引き直す（画質・動画の変更と PiP の切り替えを温存する）
        let mut opts = lock(&self.spawn_opts).clone();
        opts.video_id = snap.video_id.clone();
        opts.ytdl_format = snap.format.clone();
        opts.pip_geometry = snap.pip.then(|| {
            lock(&self.pip_base)
                .clone()
                .unwrap_or_else(|| DEFAULT_PIP_GEOMETRY.to_string())
        });
        let log_file = log_file_path(&opts, self.instance_id, generation);
        if let Some(ref path) = log_file {
            prepare_mpv_log_file(path);
        }
        let args = mpv_args(&opts, &self.socket_path, log_file);

        let (child, ipc, ev_rx) = launch(
            &opts.worker_program,
            opts.backend,
            &self.socket_path,
            &args,
            OBSERVED_PROPERTIES,
        )
        .await?;
        let _switch = self.video_switch_op.lock().await;
        *self.ipc.write().await = ipc;
        *self.child.lock().await = child;
        self.ytdl_verbose_enabled.store(false, Ordering::Release);
        *self.pump.lock().await = Some(tokio::spawn((self.event_pump_fn)(self.clone(), ev_rx)));

        // 新プロセス用に終端トラッカーと SponsorBlock 状態を掃除する。
        // last_healthy は旧世代の file-loaded 時刻が残ると、新世代が
        // file-loaded へ達する前に wedge しても「回復済み」と誤判定されて
        // 再起動カウンタが毎回リセットされるため、ここで消す
        self.terminal.reset();
        self.current_file_loaded.store(false, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *lock(&self.applied_ytdl_format) = opts.ytdl_format.clone();
        *lock(&self.applied_po_token) = opts
            .po_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        *lock(&self.last_healthy) = None;
        self.reset_sponsor_state();
        *lock(&self.video_aspect) = None;
        // PiP 起動時は --geometry で適用済みの値を記録する（spawn と同じ要領）
        *lock(&self.pip_sent) = opts.pip_geometry.clone();
        *lock(&self.pip_prev_maximized) = false;
        *lock(&self.pip_prev_fullscreen) = false;
        {
            let mut st = lock(&self.state);
            st.state = PlayStatus::Idle;
            st.pause = false;
            // position は保持する（再ロードの開始位置とカード表示の連続性のため）
        }
        self.notify_state_dirty();

        let url = format!("https://www.youtube.com/watch?v={}", self.video_id());
        let options = json!({ "start": format!("{}", snap.position) });
        self.arm_load(&url, options.clone());
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
            self.end_loading();
            return Err(MpvError::Ipc(e));
        }
        // 実行時設定を新プロセスへ復元する（mpv は再起動で音量・速度・
        // 出力先・一時停止・フルスクリーンを既定へ戻す）。復元失敗は再開自体を止めない
        for (name, value) in respawn_restore_properties(&snap, was_fullscreen) {
            let _ = self
                .ipc
                .read()
                .await
                .command(vec![json!("set_property"), json!(name), value])
                .await;
        }
        Ok(())
    }

    /// 既存インスタンスの動画差し替え（`PlayerManager::switch` 経路）。
    /// `video_switch_op` 内で `TerminalTracker::prepare_replace` と `arm_load` を直列化し、
    /// `handle_load_error` 待機中や自動再送待機中（旧ファイルは既にアンロード済み）に
    /// 動画切替しても不要な `pending_replaces` や旧 `ended_reason` で新動画の失敗を
    /// 飲み込まないようにする（FR-95、仕様決定 EA）。
    pub(crate) async fn switch_video(
        &self,
        video_id: &str,
        start_sec: f64,
    ) -> Result<(), MpvError> {
        self.load_video_inner(video_id, start_sec, LoadTerminalPrep::Replace)
            .await
    }

    async fn load_video_inner(
        &self,
        video_id: &str,
        start_sec: f64,
        prep: LoadTerminalPrep<'_>,
    ) -> Result<(), MpvError> {
        let switch_started_at = crate::util::perf::enabled().then(Instant::now);
        // 旧動画の SponsorBlock 予約シークが次動画へ誤発火しないよう即座に無効化し、
        // 実行中のスキップシークがあれば完了を待ってから読み込みを発行する。
        self.sponsor_gen.fetch_add(1, Ordering::SeqCst);
        let _switch = self.video_switch_op.lock().await;
        self.reset_sponsor_state();
        self.current_file_loaded.store(false, Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);

        let is_pip = lock(&self.state).pip;
        let explicit_format = lock(&self.explicit_format).clone();
        let params = self
            .prefetch
            .resolve_effective_params(explicit_format.as_deref(), is_pip);

        let url = format!("https://www.youtube.com/watch?v={video_id}");
        let options = json!({ "start": format!("{start_sec}") });

        // `ytb-player` 時は一致する `Ready` 即時消費または `InFlight` 完了への合流を試みる。
        // 失敗・期限切れ・256 KiB 超過時は既存の `loadfile` 経路へ安全にフォールバックする。
        let manifest_cmd = if self.backend == PlayerBackend::YtbPlayer {
            let target_key = PrefetchKey {
                video_id: video_id.to_string(),
                ytdl_format: params.ytdl_format.clone(),
                po_token: params.po_token.clone(),
                ytdlp_program: params.ytdlp_program.clone(),
            };
            self.prefetch
                .take_or_await_for_load(&target_key)
                .await
                .and_then(|entry| {
                    build_load_manifest_command(&entry.manifest, start_sec, Some(&url))
                })
        } else {
            None
        };

        let armed_replace = match prep {
            LoadTerminalPrep::Replace => self.terminal.prepare_replace(),
            LoadTerminalPrep::Continue { reason, kept_open } => {
                prepare_terminal_for_continue(&self.terminal, reason, kept_open)
            }
        };
        let (was_fullscreen, fs_exit_gen) = lock(&self.fs_pip).snapshot_for_load();
        let reassert_fs =
            lock(&self.fs_pip).should_reassert_fullscreen(was_fullscreen, fs_exit_gen);

        if let Some(load_manifest_cmd) = manifest_cmd {
            self.arm_load_manifest(&url, options.clone());
            if let Some(started) = switch_started_at {
                *lock(&self.play_requested_at) =
                    Some((LoadMeasureKind::QueueSwitch("load-manifest"), started));
            }
            // 再生途中の HTTP 403 ワーカー内再解決でも最新の画質式・PO Token が使われるよう
            // 差分があれば同一バッチの先頭へ同期コマンドを積む（未変更時は 0 件で往復増なし）。
            let sync_cmds = self
                .build_worker_ytdl_sync_commands(&params.ytdl_format, params.po_token.as_deref());
            let sync_len = sync_cmds.len();
            let mut batch = sync_cmds;
            let load_idx = batch.len();
            batch.push(load_manifest_cmd);
            let pause_idx = batch.len();
            batch.push(vec![json!("set_property"), json!("pause"), json!(false)]);
            let fs_idx = if reassert_fs {
                let idx = batch.len();
                batch.push(vec![
                    json!("set_property"),
                    json!("fullscreen"),
                    json!(true),
                ]);
                Some(idx)
            } else {
                None
            };
            let ab_a_idx = batch.len();
            batch.push(vec![json!("set_property"), json!("ab-loop-a"), json!("no")]);
            let ab_b_idx = batch.len();
            batch.push(vec![json!("set_property"), json!("ab-loop-b"), json!("no")]);

            let results = match self.ipc.read().await.command_batch(batch).await {
                Ok(results) => results,
                Err(e) => {
                    self.clear_load_requested_at();
                    self.terminal.cancel_prepared_replace(armed_replace);
                    self.end_loading();
                    return Err(MpvError::Ipc(e));
                }
            };
            if sync_len > 0
                && results.len() >= sync_len
                && results[..sync_len].iter().all(Result::is_ok)
            {
                self.record_worker_ytdl_applied(&params.ytdl_format, params.po_token.as_deref());
            }
            if let Some(Err(e)) = results.get(load_idx) {
                if matches!(e, IpcError::Mpv(_)) {
                    // `ytb-player` の `handle_load_manifest` がマニフェスト検証で `invalid parameter` を
                    // 返した経路では、ワーカー側が既に `end-file("stop")` と `fail_load`（`end-file("error")`）
                    // を送出済み。`armed_replace` と `loading` を維持したままイベントポンプ側の
                    // ゼロ待機 `ManifestFallbackToLoadfile` へ委ね、誤終端や切替失敗を防ぐ。
                    tracing::warn!(
                        instance_id = self.instance_id,
                        error = %e,
                        "load-manifest がワーカーに拒否されたため loadfile フォールバックへ委譲する"
                    );
                    self.clear_load_requested_at();
                    self.prefetch.cancel_all();
                } else {
                    self.clear_load_requested_at();
                    self.terminal.cancel_prepared_replace(armed_replace);
                    self.end_loading();
                    return Err(MpvError::Ipc(clone_ipc_error(e)));
                }
            }
            if let Some(Err(e)) = results.get(pause_idx) {
                return Err(MpvError::Ipc(clone_ipc_error(e)));
            }
            if let Some(idx) = fs_idx {
                if let Some(Err(e)) = results.get(idx) {
                    tracing::warn!(
                        instance_id = self.instance_id,
                        error = %e,
                        "動画切替後のフルスクリーン再保証に失敗"
                    );
                }
            }
            for idx in [ab_a_idx, ab_b_idx] {
                if let Some(Err(e)) = results.get(idx) {
                    return Err(MpvError::Ipc(clone_ipc_error(e)));
                }
            }
        } else {
            self.arm_load(&url, options.clone());
            if let Some(started) = switch_started_at {
                *lock(&self.play_requested_at) =
                    Some((LoadMeasureKind::QueueSwitch("loadfile"), started));
            }
            let sync_cmds = self
                .build_worker_ytdl_sync_commands(&params.ytdl_format, params.po_token.as_deref());
            if self.backend == PlayerBackend::YtbPlayer {
                let sync_len = sync_cmds.len();
                let mut batch = sync_cmds;
                let load_idx = batch.len();
                batch.push(vec![
                    json!("loadfile"),
                    json!(&url),
                    json!("replace"),
                    json!(-1),
                    options.clone(),
                ]);
                let pause_idx = batch.len();
                batch.push(vec![json!("set_property"), json!("pause"), json!(false)]);
                let fs_idx = if reassert_fs {
                    let idx = batch.len();
                    batch.push(vec![
                        json!("set_property"),
                        json!("fullscreen"),
                        json!(true),
                    ]);
                    Some(idx)
                } else {
                    None
                };
                let ab_a_idx = batch.len();
                batch.push(vec![json!("set_property"), json!("ab-loop-a"), json!("no")]);
                let ab_b_idx = batch.len();
                batch.push(vec![json!("set_property"), json!("ab-loop-b"), json!("no")]);

                let results = match self.ipc.read().await.command_batch(batch).await {
                    Ok(results) => results,
                    Err(e) => {
                        self.clear_load_requested_at();
                        self.terminal.cancel_prepared_replace(armed_replace);
                        self.end_loading();
                        return Err(MpvError::Ipc(e));
                    }
                };
                if sync_len > 0 && results[..sync_len].iter().all(Result::is_ok) {
                    self.record_worker_ytdl_applied(
                        &params.ytdl_format,
                        params.po_token.as_deref(),
                    );
                }
                if let Some(Err(e)) = results.get(load_idx) {
                    self.clear_load_requested_at();
                    self.terminal.cancel_prepared_replace(armed_replace);
                    self.end_loading();
                    return Err(MpvError::Ipc(clone_ipc_error(e)));
                }
                if let Some(Err(e)) = results.get(pause_idx) {
                    return Err(MpvError::Ipc(clone_ipc_error(e)));
                }
                if let Some(idx) = fs_idx {
                    if let Some(Err(e)) = results.get(idx) {
                        tracing::warn!(
                            instance_id = self.instance_id,
                            error = %e,
                            "動画切替後のフルスクリーン再保証に失敗"
                        );
                    }
                }
                for idx in [ab_a_idx, ab_b_idx] {
                    if let Some(Err(e)) = results.get(idx) {
                        return Err(MpvError::Ipc(clone_ipc_error(e)));
                    }
                }
            } else {
                if !sync_cmds.is_empty() {
                    if let Ok(sync_res) = self.ipc.read().await.command_batch(sync_cmds).await {
                        if sync_res.iter().all(Result::is_ok) {
                            self.record_worker_ytdl_applied(
                                &params.ytdl_format,
                                params.po_token.as_deref(),
                            );
                        }
                    }
                }
                if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
                    self.clear_load_requested_at();
                    self.terminal.cancel_prepared_replace(armed_replace);
                    self.end_loading();
                    return Err(MpvError::Ipc(e));
                }
                // --keep-open=yes 下では EOF 後の mpv が pause=true で残るため、
                // loadfile だけでは次項目が一時停止のまま黒画面で止まる（実機検証で確認）。
                // 読み替えのたびに pause を明示的に解除する
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("set_property"), json!("pause"), json!(false)])
                    .await?;
                if reassert_fs {
                    if let Err(e) = self
                        .ipc
                        .read()
                        .await
                        .command(vec![
                            json!("set_property"),
                            json!("fullscreen"),
                            json!(true),
                        ])
                        .await
                    {
                        tracing::warn!(
                            instance_id = self.instance_id,
                            error = %e,
                            "動画切替後のフルスクリーン再保証に失敗"
                        );
                    }
                }
                // A-B リピートは動画の切替で引き継がない（FR-37、仕様決定 BM）。
                // ab-loop-a/b は loadfile では mpv が自動解除しないため明示的に消す
                self.clear_ab_points().await?;
            }
        }
        {
            let mut st = lock(&self.state);
            st.video_id = video_id.to_string();
            st.format = params.ytdl_format;
            st.media_title.clear();
            st.position = 0.0;
            st.duration = 0.0;
            st.fps = 0.0;
            st.state = PlayStatus::Idle;
            st.pause = false;
            // 字幕選択は動画ごとに mpv の自動選択へ戻る（FR-40、仕様決定 BP）。
            // 一覧は次の track-list 通知で再構成される
            st.sub_tracks.clear();
            st.sid = "auto".to_string();
        }
        self.notify_state_dirty();
        Ok(())
    }

    /// `player_control` の操作を mpv コマンドへ変換して送る。
    pub(crate) async fn control(&self, action: &PlayerAction) -> Result<(), MpvError> {
        match action {
            PlayerAction::Pause { value } => {
                if *value {
                    self.prefetch.cancel_in_flight_on_pause();
                }
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("set_property"), json!("pause"), json!(value)])
                    .await?;
            }
            PlayerAction::Seek { seconds } => {
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("seek"), json!(seconds), json!("absolute")])
                    .await?;
            }
            PlayerAction::Volume { value } => {
                let v = value.clamp(0.0, 130.0);
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("set_property"), json!("volume"), json!(v)])
                    .await?;
            }
            PlayerAction::Speed { value } => {
                let v = value.clamp(0.1, 16.0);
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("set_property"), json!("speed"), json!(v)])
                    .await?;
            }
            PlayerAction::Quality { format } => {
                // プレイヤーカード上の明示画質変更: `explicit_format` を設定して現在位置でリロードする
                self.reload_with_quality(format, true).await?;
            }
            PlayerAction::FrameStep => {
                // コマ送りは wheel.lua の無音化ラッパへ委譲する（FR-22、仕様決定 AO）。
                // スクリプト未搭載時は素の frame-step へ縮退する（縮退経路でも
                // UI のコマ送り自体は動くべきで、無音化だけが欠ける状態に留める）
                let cmd = if self.has_wheel_script {
                    vec![json!("script-message"), json!("yb_frame_step")]
                } else {
                    vec![json!("frame-step")]
                };
                self.ipc.read().await.command(cmd).await?;
            }
            PlayerAction::FrameBackStep => {
                let cmd = if self.has_wheel_script {
                    vec![json!("script-message"), json!("yb_frame_back_step")]
                } else {
                    vec![json!("frame-back-step")]
                };
                self.ipc.read().await.command(cmd).await?;
            }
            PlayerAction::Pip { enabled } => {
                // 設定値（pip.geometry）の解決は PlayerManager::control で行う。
                // ここに直接届いた場合は既定値で切り替える。追従フラグは
                // 保持中の値（spawn 時の解決値＋set_pip_fit の反映分）を使う
                self.set_pip(*enabled, DEFAULT_PIP_GEOMETRY).await?;
            }
            PlayerAction::PipTile { geometry } => {
                self.set_pip_tile_geometry(geometry).await?;
            }
            PlayerAction::AudioDevice { device } => {
                // 実行時変更可（mpv 0.41 で実機確認）。未知のデバイス名も
                // プロパティ自体は受理され、AO の初期化時に mpv 側が
                // フォールバックする。状態への反映は監視プロパティ経由
                self.ipc
                    .read()
                    .await
                    .command(vec![
                        json!("set_property"),
                        json!("audio-device"),
                        json!(device),
                    ])
                    .await?;
            }
            PlayerAction::AbLoopSetA => {
                self.set_ab_point("ab-loop-a").await?;
            }
            PlayerAction::AbLoopSetB => {
                self.set_ab_point("ab-loop-b").await?;
            }
            PlayerAction::AbLoopClear => {
                self.clear_ab_points().await?;
            }
            PlayerAction::SubTrack { sid } => {
                // 字幕選択（FR-40、仕様決定 BP）。mpv の sid プロパティへ
                // "no"/"auto"/トラック ID を渡す。セッション内のみ有効。
                // 状態への反映は監視プロパティ経由で行う
                if let Some(v) = parse_sid(sid) {
                    self.ipc
                        .read()
                        .await
                        .command(vec![json!("set_property"), json!("sid"), v])
                        .await?;
                }
            }
            PlayerAction::FocusWindow => {
                self.focus_window().await?;
            }
        }
        Ok(())
    }

    /// `/settings` の全体画質保存を個別画質未指定インスタンスへ適用する（仕様決定 X）。
    /// `explicit_format` をラッチせず（`None` のまま維持）、PiP 中に `pip.quality.format` が
    /// 有効なインスタンスは PiP 画質を尊重して不要な上書きリロードを避ける。
    pub(crate) async fn apply_global_quality(&self, global_format: &str) -> Result<(), MpvError> {
        let is_pip = lock(&self.state).pip;
        let effective = self
            .prefetch
            .resolve_global_quality_for_instance(global_format, is_pip);
        if is_pip && *lock(&self.applied_ytdl_format) == effective {
            self.reevaluate_prefetch();
            return Ok(());
        }
        self.reload_with_quality(&effective, false).await
    }

    async fn reload_with_quality(
        &self,
        format: &str,
        mark_explicit_override: bool,
    ) -> Result<(), MpvError> {
        // 画質式を差し替え、現在位置を保持してリロードする（設計書 §4.3）
        let _switch = self.video_switch_op.lock().await;
        self.current_file_loaded.store(false, Ordering::Release);
        if mark_explicit_override {
            *lock(&self.explicit_format) = Some(format.to_string());
        }
        self.reevaluate_prefetch();
        self.ipc
            .read()
            .await
            .command(vec![
                json!("set_property"),
                json!("ytdl-format"),
                json!(format),
            ])
            .await?;
        *lock(&self.applied_ytdl_format) = format.to_string();
        let pos = self.snapshot().position;
        let url = format!("https://www.youtube.com/watch?v={}", self.video_id());
        // 未アンロード時だけ replace 予約を張り、既に end-file(error) 済みの場合は
        // ended_reason のみ解除して新ロードの失敗が飲み込まれるのを防ぐ（FR-95）
        let armed_replace = self.terminal.prepare_replace();
        let options = json!({ "start": format!("{}", pos) });
        self.clear_load_requested_at();
        self.arm_load(&url, options.clone());
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
            self.terminal.cancel_prepared_replace(armed_replace);
            self.end_loading();
            return Err(MpvError::Ipc(e));
        }
        // 適用済みの画質式を反映し、EOF 後の Ended 状態から再読み込みする場合のみ Idle へ戻す
        // （一時停止中の画質変更で Paused が Idle に上書きされて残るのを防ぐ）
        {
            let mut st = lock(&self.state);
            st.format = format.to_string();
            if st.state == PlayStatus::Ended {
                st.state = PlayStatus::Idle;
            }
        }
        self.notify_state_dirty();
        Ok(())
    }

    /// A-B リピートの地点を現在位置へ設定する（FR-37、仕様決定 BM）。
    /// 現在位置は `get_property time-pos` で都度読み、状態スナップショット
    /// （300ms 間隔のサンプリング）の遅れを入れない。未取得（未ロード等）
    /// のときはスナップショットの位置へ退く。
    async fn set_ab_point(&self, prop: &'static str) -> Result<(), MpvError> {
        let pos = self
            .ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!("time-pos")])
            .await?
            .as_f64()
            .unwrap_or_else(|| self.snapshot().position);
        self.ipc
            .read()
            .await
            .command(vec![json!("set_property"), json!(prop), json!(pos)])
            .await?;
        Ok(())
    }

    /// A-B リピートを解除する。`ab-loop-a` / `ab-loop-b` は loadfile しても
    /// mpv が自動解除しないため、ボタンの解除と読み替え時の引き継ぎ防止の
    /// 両方で両方へ `"no"` を送る（FR-37、仕様決定 BM）。
    async fn clear_ab_points(&self) -> Result<(), MpvError> {
        let ipc = self.ipc.read().await;
        for prop in ["ab-loop-a", "ab-loop-b"] {
            ipc.command(vec![json!("set_property"), json!(prop), json!("no")])
                .await?;
        }
        Ok(())
    }

    /// 現在フレームを字幕込み PNG で `path` へ保存する（FR-38、仕様決定 BN）。
    /// 保存先はフルパス指定で、mpv 側のファイル名生成には委ねない。
    pub(crate) async fn screenshot(&self, path: &Path) -> Result<(), MpvError> {
        self.ipc
            .read()
            .await
            .command(vec![
                json!("screenshot-to-file"),
                json!(path.to_string_lossy().to_string()),
                json!("subtitles"),
            ])
            .await?;
        Ok(())
    }

    /// `get_property` を短い読取ロックで発行する。mpv/ワーカー側のプロパティ未提供（`IpcError::Mpv`）
    /// のみ `Ok(None)` へフォールバックし、切断・タイムアウト・I/O エラーはそのまま伝播する。
    async fn get_optional_property(
        &self,
        property: &'static str,
    ) -> Result<Option<serde_json::Value>, MpvError> {
        let res = {
            let ipc = self.ipc.read().await;
            ipc.command(vec![json!("get_property"), json!(property)])
                .await
        };
        match res {
            Ok(v) => Ok(Some(v)),
            Err(super::IpcError::Mpv(_)) => Ok(None),
            Err(e) => Err(MpvError::Ipc(e)),
        }
    }

    /// `isolated_perf` 用に `frame-drop-count`・`fps`・`time-pos` を IPC から取得する。
    pub(crate) async fn query_frame_drop_snapshot(&self) -> Result<FrameDropSnapshot, MpvError> {
        let frame_drop_count = self
            .get_optional_property("frame-drop-count")
            .await?
            .as_ref()
            .and_then(parse_frame_drop_count);
        let snap = self.snapshot();
        let time_pos = self
            .get_optional_property("time-pos")
            .await?
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(snap.position);
        let mut fps = snap.fps;
        if !(fps.is_finite() && fps > 0.0) {
            fps = self
                .get_optional_property("video-params")
                .await?
                .and_then(|v| v.get("fps").and_then(|f| f.as_f64()))
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0);
        }
        if !(fps.is_finite() && fps > 0.0) {
            fps = self
                .get_optional_property("container-fps")
                .await?
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0);
        }
        Ok(FrameDropSnapshot {
            frame_drop_count,
            fps,
            time_pos,
        })
    }

    /// mpv 窓の前面化（FR-42、仕様決定 BR）。
    /// `window-id`（x11: 0.36+ の XID、win32: 0.37+ の HWND）を先に読み、
    /// Windows では取れなければプロセス ID の可視トップレベル窓列挙へ退く。
    /// 起動直後・アイドル中など窓未作成のとき、x11 では window-id が唯一の
    /// 特定経路のため `WindowNotReady`、Windows では列挙も見つからなければ
    /// 同じく `WindowNotReady` を返す。Wayland・その他の環境は恒久制限
    /// （仕様決定 BU）として `UnsupportedWindowing` で拒否する。
    async fn focus_window(&self) -> Result<(), MpvError> {
        let ws = crate::mpv::windowing_system();
        if ws != "windows" && ws != "x11" {
            return Err(MpvError::UnsupportedWindowing(ws.to_string()));
        }
        // window-id は窓ができるまでプロパティ自体が取れない。IPC エラー
        // （切断中等）もここでは未取得として扱い、OS 側の経路へ委ねる
        let window_id = self
            .ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!("window-id")])
            .await
            .ok()
            .and_then(|v| v.as_i64());
        let pid = self.child.lock().await.id();
        super::foreground::focus_mpv_window(ws, window_id, pid, self.instance_id)
    }

    /// PiP 中に適用する geometry を算出する（FR-19、仕様決定 AL）。
    /// 追従フラグが on で映像の表示アスペクト比が取れていれば、基底
    /// geometry の WxH を上限枠として比率を保った内接サイズへ丸める。
    /// それ以外は基底値をそのまま返す。基底が未保持なら既定値を使う。
    fn pip_target_geometry(&self) -> String {
        let base = lock(&self.pip_base)
            .clone()
            .unwrap_or_else(|| DEFAULT_PIP_GEOMETRY.to_string());
        if *lock(&self.pip_fit) {
            fit_pip_geometry(&base, *lock(&self.video_aspect))
        } else {
            base
        }
    }

    /// PiP 中の再適用（`video-params` 変化・設定変更・フルスクリーン解除時）用の
    /// 位置オフセットを含まないサイズ文字列（`WxH`）を算出する（FR-103、仕様決定 EJ）。
    /// 手動移動したウィンドウ位置を `pip_base` へ引き戻さないために座標部を送らない。
    fn pip_target_size(&self) -> String {
        let base = lock(&self.pip_base)
            .clone()
            .unwrap_or_else(|| DEFAULT_PIP_GEOMETRY.to_string());
        if *lock(&self.pip_fit) {
            fit_pip_size(&base, *lock(&self.video_aspect))
        } else {
            fit_pip_size(&base, None)
        }
    }

    /// geometry を mpv へ送る。最後に送った値と実質同一なら何もしない
    /// （video-params の再通知で同サイズを送り直してユーザーの手動
    /// リサイズを戻してしまうのを防ぐ）。送信成否に関わらず呼び出し側の
    /// 遷移自体は継続させるため、失敗は警告に留める経路でも使う。
    async fn apply_geometry(&self, target: &str) -> Result<(), MpvError> {
        if geometry_already_applied(lock(&self.pip_sent).as_deref(), target) {
            return Ok(());
        }
        self.ipc
            .read()
            .await
            .command(vec![
                json!("set_property"),
                json!("geometry"),
                json!(target),
            ])
            .await?;
        *lock(&self.pip_sent) = Some(target.to_string());
        Ok(())
    }

    /// PiP 中なら現在の追従フラグとアスペクト比で窓サイズのみを再適用する。
    /// video-params の変化、`pip.fit_aspect` の設定変更、およびフルスクリーン解除時の
    /// 遅延再適用から呼ぶ（FR-103、仕様決定 EJ）。
    /// フルスクリーン中は送信を抑止して保留フラグを立て、`pip_op` で set_pip と
    /// 直列化するため、PiP 解除との競合で解除後にサイズ指定が後着することはない。
    pub(super) async fn reapply_pip_geometry(&self) -> Result<(), MpvError> {
        let _op = self.pip_op.lock().await;
        let is_pip = lock(&self.state).pip;
        if !lock(&self.fs_pip).check_or_defer_reapply(is_pip) {
            return Ok(());
        }
        self.apply_geometry(&self.pip_target_size()).await
    }

    /// PiP 窓の一括整列（FR-41、仕様決定 BQ）。フロントが格子計算した
    /// 目標 geometry（`WxH+x+y`、対象ディスプレイ左上原点の相対座標）を
    /// PiP 中の窓へ適用する。`pip_base` を差し替えるためアスペクト追従
    /// （FR-19、仕様決定 AL）は割り当てられたマス目を上限枠として継続する。
    /// 実行時の geometry で位置オフセットが効くのは mpv 0.38 以降
    /// （仕様決定 BU）。それ未満ではサイズだけ変わる半端な結果になるため、
    /// バージョンを確認してから適用する。set_pip と同じく `pip_op` で
    /// 直列化し、PiP 解除との競合を防ぐ。
    async fn set_pip_tile_geometry(&self, geometry: &str) -> Result<(), MpvError> {
        let _op = self.pip_op.lock().await;
        if !is_valid_pip_geometry(geometry) {
            return Err(MpvError::InvalidGeometry(geometry.to_string()));
        }
        if !lock(&self.state).pip {
            return Err(MpvError::NotPip(self.instance_id));
        }
        // バージョン文字列を解釈できない構成（mpv-git 等）は判定を保留して
        // 適用を続ける。get_property 自体が失敗する状態では後続の geometry
        // 送信も失敗するため、ここでは成否を見ない
        let version = self
            .ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!("mpv-version")])
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        if let Some(v) = version.as_deref() {
            if let Some((major, minor)) = mpv_version_tuple(v) {
                if (major, minor) < MIN_TILE_MPV_VERSION {
                    return Err(MpvError::MpvTooOld(v.to_string()));
                }
            }
        }
        *lock(&self.pip_base) = Some(geometry.to_string());
        self.apply_geometry(&self.pip_target_geometry()).await
    }

    /// `pip.fit_aspect` の稼働中反映（settings_set 経路、仕様決定 AL）。
    /// フラグを更新し、PiP 中なら即座に窓サイズを再適用する
    /// （off への変更は基底 geometry の固定サイズへ戻る）。
    pub(crate) async fn set_pip_fit(&self, enabled: bool) {
        {
            let mut fit = lock(&self.pip_fit);
            if *fit == enabled {
                return;
            }
            *fit = enabled;
        }
        if let Err(e) = self.reapply_pip_geometry().await {
            tracing::warn!(instance_id = self.instance_id, error = %e, "PiP 追従の再適用に失敗");
        }
    }

    /// PiP 表示の切り替え（設計書 §4.5）。ontop・枠なし・小窓配置をまとめて適用し、
    /// 解除時は geometry を空に戻す（mpv は空文字で既定配置に戻す）。
    /// いずれのプロパティも実行時に変更可能（mpv 0.34 系で確認済み）。
    /// `geometry` は基底値（`pip.geometry`）で、追従が有効なら映像の
    /// アスペクト比に合わせて内接サイズへ丸めてから適用する（FR-19）。
    ///
    /// 最大化中のウィンドウでは geometry が効かず枠なし最前面の巨大ウィンドウが
    /// デスクトップを覆うため（実機検証で確認）、PiP 化前に最大化を解除し、
    /// 解除時に復元する。
    pub(crate) async fn set_pip(&self, enabled: bool, geometry: &str) -> Result<(), MpvError> {
        // 遷移全体を直列化する。並行する set_pip が state.pip チェックを
        // 同時に通過して pip_prev_maximized を上書きしたり、mpv への
        // プロパティ送信を交互させたりするのを防ぐ
        let _op = self.pip_op.lock().await;
        if enabled {
            // 最大化・フルスクリーンの記録は false→true の遷移時だけ行う。
            // PiP 中の再適用（enabled=true の重複送信）で保存値を上書きしない。
            // 解除自体は毎回読んで適用する（PiP 中の外部操作で再最大化・
            // フルスクリーン化された場合も正しく解除できるように）
            let maximized = self
                .ipc
                .read()
                .await
                .command(vec![json!("get_property"), json!("window-maximized")])
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let fullscreen = self
                .ipc
                .read()
                .await
                .command(vec![json!("get_property"), json!("fullscreen")])
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| lock(&self.fs_pip).active);
            if !lock(&self.state).pip {
                *lock(&self.pip_prev_maximized) = maximized;
                *lock(&self.pip_prev_fullscreen) = fullscreen;
            }
            if maximized {
                self.ipc
                    .read()
                    .await
                    .command(vec![
                        json!("set_property"),
                        json!("window-maximized"),
                        json!(false),
                    ])
                    .await?;
            }
            if fullscreen {
                self.ipc
                    .read()
                    .await
                    .command(vec![
                        json!("set_property"),
                        json!("fullscreen"),
                        json!(false),
                    ])
                    .await?;
                // 並行する load_video_inner のフルスクリーン再保証が待機中に
                // フルスクリーンへ引き戻さないよう、同期的に状態と明示解除世代を更新する
                lock(&self.fs_pip).mark_explicit_exit();
            }
            if maximized || fullscreen {
                // 最大化・フルスクリーン解除は非同期の WM 遷移で、遷移中に届く
                // geometry のリサイズ要求はドロップされる（実機検証で確認）。
                // 遷移完了を待つ実機確認済みの猶予を挟んでから後続を送る
                tokio::time::sleep(PWM_TRANSITION_WAIT).await;
            }
        }
        // PiP 切替時はフルスクリーン中保留の再適用フラグをクリアする
        lock(&self.fs_pip).clear_pending();
        // 基底値を記録してから geometry を適用する
        // （追従時は pip_target_geometry が映像比率へ内接させる）。
        // 追従フラグはここでは書き換えない。設定変更の正規経路は
        // set_pip_fit で、切替遷移中に呼び出し側が解決した古い値で
        // 上書きすると遷移中の設定変更が失われるため
        *lock(&self.pip_base) = enabled.then(|| geometry.to_string());
        self.ipc
            .read()
            .await
            .command(vec![json!("set_property"), json!("ontop"), json!(enabled)])
            .await?;
        self.ipc
            .read()
            .await
            .command(vec![
                json!("set_property"),
                json!("border"),
                json!(!enabled),
            ])
            .await?;
        self.apply_geometry(&if enabled {
            self.pip_target_geometry()
        } else {
            String::new()
        })
        .await?;
        if !enabled {
            // PiP 化で解除した最大化・フルスクリーンを復元する
            // （復元失敗は解除自体を失敗にしない）
            let restore_max = std::mem::take(&mut *lock(&self.pip_prev_maximized));
            if restore_max {
                let _ = self
                    .ipc
                    .read()
                    .await
                    .command(vec![
                        json!("set_property"),
                        json!("window-maximized"),
                        json!(true),
                    ])
                    .await;
            }
            let restore_fs = std::mem::take(&mut *lock(&self.pip_prev_fullscreen));
            if restore_fs {
                let _ = self
                    .ipc
                    .read()
                    .await
                    .command(vec![
                        json!("set_property"),
                        json!("fullscreen"),
                        json!(true),
                    ])
                    .await;
            }
        }
        lock(&self.state).pip = enabled;
        self.notify_state_dirty();
        self.reevaluate_prefetch();
        Ok(())
    }

    /// mpv を終了させる。quit を送り、猶予後に生きていれば kill する。
    pub(crate) async fn shutdown(&self) {
        self.cancel_all_prefetch();
        let _ = tokio::time::timeout(QUIT_GRACE, async {
            let ipc = self.ipc.read().await;
            ipc.command(vec![json!("quit")]).await
        })
        .await;
        let mut child = self.child.lock().await;
        tokio::select! {
            _ = child.wait() => {}
            _ = tokio::time::sleep(QUIT_GRACE) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        drop(child);
        let _ = tokio::fs::remove_file(&self.socket_path).await;
    }

    pub(super) fn apply_property(&self, name: &str, data: serde_json::Value) {
        let mut st = lock(&self.state);
        match name {
            "time-pos" => st.position = data.as_f64().unwrap_or(0.0),
            "duration" => st.duration = data.as_f64().unwrap_or(0.0),
            "media-title" => st.media_title = data.as_str().unwrap_or_default().to_string(),
            "volume" => st.volume = data.as_f64().unwrap_or(st.volume),
            "speed" => st.speed = data.as_f64().unwrap_or(st.speed),
            // 出力先の現在値（FR-32）。文字列プロパティ
            "audio-device" => st.audio_device = data.as_str().unwrap_or_default().to_string(),
            // 字幕選択（FR-40）。track-list から sub トラックを抽出し、
            // sid の現在値を "no"/"auto"/ID 文字列で保持する
            "track-list" => st.sub_tracks = sub_tracks_of(&data),
            "sid" => {
                let s = sid_of(&data);
                if !s.is_empty() {
                    st.sid = s;
                }
            }
            "paused-for-cache" => {
                if data.as_bool().unwrap_or(false) {
                    st.state = PlayStatus::Buffering;
                } else if st.state == PlayStatus::Buffering {
                    st.state = if st.pause {
                        PlayStatus::Paused
                    } else {
                        PlayStatus::Playing
                    };
                }
            }
            "video-params" => {
                st.fps = data
                    .get("fps")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(st.fps);
            }
            "eof-reached" => {
                let eof = data.as_bool().unwrap_or(false);
                let prev_eof = self.eof_reached.swap(eof, Ordering::AcqRel);
                if eof {
                    st.state = PlayStatus::Ended;
                }
                drop(st);
                if eof {
                    // 連続再生キューに次項目が武装済みなら直後の `continue_video` が
                    // `InFlight` 先読みへ合流できるよう温存する（非継続時は `rearm_after_eof` で解放）。
                    if lock(&self.armed).peek_next().is_none() {
                        self.prefetch.cancel_in_flight_on_pause();
                    }
                } else if prev_eof {
                    self.reevaluate_prefetch();
                }
                self.notify_state_dirty();
                return;
            }
            "pause" => {
                let prev_pause = st.pause;
                st.pause = data.as_bool().unwrap_or(false);
                let now_paused = st.pause;
                // Ended / Buffering は上書きしない
                if st.state != PlayStatus::Ended && st.state != PlayStatus::Buffering {
                    st.state = if st.pause {
                        PlayStatus::Paused
                    } else if st.duration > 0.0 {
                        PlayStatus::Playing
                    } else {
                        PlayStatus::Idle
                    };
                }
                drop(st);
                if now_paused {
                    // `--keep-open=yes` の EOF 直後に付随する `pause=true` では、次項目武装中なら
                    // 直後の `continue_video` 合流のため `InFlight` を温存する。
                    // 通常の一時停止や次項目なし EOF では即座に `InFlight` をキャンセルし M5 を維持する。
                    let continuing_at_eof = self.eof_reached.load(Ordering::Acquire)
                        && lock(&self.armed).peek_next().is_some();
                    if !continuing_at_eof {
                        self.prefetch.cancel_in_flight_on_pause();
                    }
                } else if prev_pause {
                    self.reevaluate_prefetch();
                }
                self.notify_state_dirty();
                return;
            }
            _ => return,
        }
        drop(st);
        self.notify_state_dirty();
    }

    pub(crate) fn state_dirty(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.state_dirty)
    }

    pub(crate) fn notify_state_dirty(&self) {
        self.state_dirty.notify_one();
    }

    /// 結合テスト用: 既存の `IpcClient` + `event_pump` に接続された `MpvPlayer` を構築する。
    #[cfg(test)]
    pub(super) async fn new_for_ipc_test(
        backend: PlayerBackend,
        ipc: IpcClient,
        ev_rx: mpsc::Receiver<IpcEvent>,
        prefetch_ctx: Option<PrefetchContext>,
        prefetch_resolver: Option<PrefetchResolverHook>,
    ) -> Arc<Self> {
        let mut dummy = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            tokio::process::Command::new("true")
        };
        let child = dummy
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dummy child spawn");
        let (ended_tx, _) = broadcast::channel(8);
        let (ytdl_signal_tx, _) = watch::channel(0u64);
        let (file_loaded_tx, _) = watch::channel(0u64);
        let default_fmt = super::DEFAULT_YTDL_FORMAT.to_string();
        let prefetch = PrefetchController::new(
            backend,
            prefetch_ctx,
            default_fmt.clone(),
            None,
            30_000,
            Some("yt-dlp".to_string()),
            prefetch_resolver,
        );
        let opts = SpawnOptions {
            backend,
            worker_program: PathBuf::from("dummy"),
            video_id: "VID_A".to_string(),
            start_sec: 0.0,
            ytdl_format: default_fmt.clone(),
            ytdlp_path: Some("yt-dlp".to_string()),
            po_token: None,
            wheel_script: None,
            wheel_volume_delta: None,
            pip_geometry: None,
            pip_fit_aspect: true,
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 30_000,
            hwdec: "auto-safe".to_string(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
        };
        let player = Arc::new(Self {
            instance_id: 1,
            ipc: RwLock::new(ipc),
            pump: tokio::sync::Mutex::new(None),
            event_pump_fn: super::event_pump_boxed,
            child: tokio::sync::Mutex::new(child),
            socket_path: PathBuf::from("dummy-test-sock"),
            spawn_opts: Mutex::new(opts),
            spawn_gen: AtomicU32::new(1),
            restarts: AtomicU32::new(0),
            last_healthy: Mutex::new(None),
            loading_since: Mutex::new(None),
            play_requested_at: Mutex::new(None),
            file_loaded_tx,
            load_retry: Mutex::new(LoadRetryState::default()),
            ytdl_errors: Mutex::new(YtdlErrorBuffer::default()),
            ytdl_signal_tx,
            ytdl_verbose_enabled: AtomicBool::new(false),
            load_gen: AtomicU64::new(0),
            respawn_op: tokio::sync::Mutex::new(()),
            state: Mutex::new(PlayerState {
                instance_id: 1,
                video_id: "VID_A".to_string(),
                pause: false,
                position: 0.0,
                duration: 0.0,
                fps: 0.0,
                state: PlayStatus::Idle,
                volume: 100.0,
                speed: 1.0,
                media_title: String::new(),
                pip: false,
                format: default_fmt.clone(),
                audio_device: "auto".to_string(),
                sub_tracks: Vec::new(),
                sid: "auto".to_string(),
            }),
            state_dirty: Arc::new(tokio::sync::Notify::new()),
            ended_tx,
            terminal: TerminalTracker::default(),
            events: Arc::new(crate::ports::NoopEventSink),
            sponsor: Mutex::new(SponsorState::default()),
            pip_prev_maximized: Mutex::new(false),
            pip_prev_fullscreen: Mutex::new(false),
            fs_pip: Mutex::new(FullscreenPipState::default()),
            pip_base: Mutex::new(None),
            pip_fit: Mutex::new(true),
            video_aspect: Mutex::new(None),
            pip_sent: Mutex::new(None),
            pip_op: tokio::sync::Mutex::new(()),
            pip_reapply_seq: AtomicU64::new(0),
            sponsor_gen: AtomicU64::new(0),
            video_switch_op: tokio::sync::Mutex::new(()),
            armed: Mutex::new(ArmedQueue::default()),
            backend,
            explicit_format: Mutex::new(None),
            applied_ytdl_format: Mutex::new(default_fmt),
            applied_po_token: Mutex::new(None),
            current_file_loaded: AtomicBool::new(false),
            eof_reached: AtomicBool::new(false),
            prefetch,
            has_wheel_script: false,
        });
        let pump = tokio::spawn((player.event_pump_fn)(player.clone(), ev_rx));
        *player.pump.lock().await = Some(pump);
        player
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.prefetch.cancel_all();
    }
}

fn clone_ipc_error(err: &IpcError) -> IpcError {
    match err {
        IpcError::Io(e) => IpcError::Io(std::io::Error::new(e.kind(), e.to_string())),
        IpcError::Mpv(msg) => IpcError::Mpv(msg.clone()),
        IpcError::Timeout => IpcError::Timeout,
        IpcError::Closed => IpcError::Closed,
    }
}

#[cfg(test)]
#[path = "player_tests.rs"]
mod tests;
