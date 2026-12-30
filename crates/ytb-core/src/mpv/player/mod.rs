//! mpv プロセス 1 台分の制御。起動・プロパティ監視・再生制御・
//! SponsorBlock 判定を `MpvPlayer` にまとめる。
//! 子モジュール間は `{lifecycle, manifest_load, events} -> state` および
//! `commands -> super` の単方向 DAG とし、循環依存を作らない。
mod commands;
mod events;
mod lifecycle;
mod manifest_load;
mod state;
#[cfg(test)]
mod tests;

use super::error_diag::{RuntimeErrorLogBuffer, YtdlErrorBuffer};
#[cfg(test)]
use super::player_args::{mpv_args, parse_sid, prepare_mpv_log_file, sid_of, sub_tracks_of};
pub(crate) use super::player_args::{
    prune_mpv_logs, screenshot_file_name, sync_wheel_lua, SpawnOptions, MPV_LOG_KEEP,
};
#[cfg(test)]
pub(super) use super::player_args::{split_extra_args, video_aspect_of};
#[cfg(test)]
use super::prefetch::{PrefetchContext, PrefetchKey, PrefetchResolverHook};
use super::prefetch::{PrefetchController, PrefetchStatus};
use super::terminal::TerminalTracker;
#[cfg(test)]
use super::{IpcClient, DEFAULT_PIP_GEOMETRY};
use super::{IpcEvent, PlayerBackend};
#[cfg(test)]
use commands::{build_set_overlay_meta_command, build_set_smtc_meta_command};
pub use commands::{
    OverlayMetaUpdate, OverlayQualityOption, OverlaySponsorSegment, SmtcMetaUpdate,
};
pub(crate) use events::event_pump_boxed;
#[cfg(test)]
use events::{
    execute_sponsor_skip, parse_player_action, parse_smtc_action, should_retry_load_error,
    wait_for_load_error_snapshot, SponsorSkipOutcome,
};
#[cfg(test)]
use lifecycle::{
    respawn_overlay_meta_update, respawn_restore_properties, respawn_sid_arg,
    respawn_smtc_meta_update, SpawnPumpGuard,
};
use state::{
    apply_sponsor_segments_if_current, ArmedQueue as PlayerArmedQueue,
    FullscreenTrackState as PlayerFullscreenTrackState, LoadRetryState as PlayerLoadRetryState,
    RetryAttempt,
};
#[cfg(test)]
use state::{
    can_execute_load_retry, prepare_terminal_for_continue, ArmedQueue, FullscreenTrackState,
    LoadRetryState,
};
pub(crate) use state::{EndedSignal, SponsorState};

use crate::model::{PlayerState, QueueArmItem};
use crate::ports::EventSink;
use crate::util::lock;
use std::future::Future;
use std::path::PathBuf;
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
    // geometry 再適用抑止と連続再生・respawn 時の維持・復元に使う
    (13, "fullscreen"),
    // ミュート状態（Issue #454）。同梱 ytb-player と外部 mpv 共通の標準プロパティ
    (15, "mute"),
];

/// 同梱 `ytb-player` 専用の監視プロパティ。
/// 外部 `mpv` に存在しないプロパティを必須監視バッチへ混ぜると起動失敗になるため分離する。
pub(super) const YTB_PLAYER_OBSERVED_PROPERTIES: &[(u64, &str)] = &[
    // ライブ配信状態（Issue #453）。本体カードと再生窓の「ライブ先頭へ」表示制御に使う
    (14, "is-live"),
];

/// バックエンド種別に応じた `observe_property` 監視一覧を返す。
pub(super) fn observed_properties_for_backend(backend: PlayerBackend) -> Vec<(u64, &'static str)> {
    let mut props = OBSERVED_PROPERTIES.to_vec();
    if backend == PlayerBackend::YtbPlayer {
        props.extend_from_slice(YTB_PLAYER_OBSERVED_PROPERTIES);
    }
    props
}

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
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDropSnapshot {
    pub frame_drop_count: Option<u64>,
    pub fps: f64,
    pub time_pos: f64,
    pub video_resolution: Option<String>,
    pub codec: Option<String>,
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

/// mpv プロセス 1 台分の制御ハンドル。
pub(crate) struct MpvPlayer {
    instance_id: u32,
    /// IPC クライアント。再起動（仕様決定 BE）で新プロセス側へ差し替えるため
    /// RwLock で保持する。差し替え中に旧クライアントへ進行したコマンドは
    /// Closed で失敗し、操作エラーとして表面化する。
    ipc: RwLock<super::IpcClient>,
    /// イベントポンプ（IPC イベント→状態変換）。再起動で旧ポンプを abort して
    /// 新しい ev_rx 側へ張り替えるため、player 内部で所有する。
    pump: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// イベントポンプ開始関数。実装は mpv モジュールの上位側から注入する。
    event_pump_fn: EventPumpFn,
    /// wait/kill のため tokio Mutex で保持（async 文脈で &mut を取る）。
    child: tokio::sync::Mutex<tokio::process::Child>,
    socket_path: PathBuf,
    /// 再起動時に再利用する起動条件。動画・画質は差し替え時に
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
    load_retry: Mutex<PlayerLoadRetryState>,
    /// `ytdl_hook` のエラー・警告・終端印の保持バッファ（FR-95、仕様決定 EA）。
    pub(super) ytdl_errors: Mutex<YtdlErrorBuffer>,
    /// `file-loaded` 後のランタイムエラー診断行の保持バッファ（Issue #474）。
    pub(super) runtime_errors: Mutex<RuntimeErrorLogBuffer>,
    /// 終端印到着・新規ロード開始・ポンプ停止・切断を待機中タスクへ知らせる通知口。
    pub(super) ytdl_signal_tx: watch::Sender<u64>,
    /// 新規読み込みおよびポンプ停止の世代番号。200ms 終端印待機中や再送待機中に
    /// 別動画へ切り替わった場合の混線・旧終端送出を防ぐ。
    pub(super) load_gen: AtomicU64,
    /// 自動再起動の直列化。
    respawn_op: tokio::sync::Mutex<()>,
    /// reader タスクが更新し、emitter タスクがサンプリングして UI へ流す。
    /// 直接可変ロックを禁止し、`mutate_state` 経由でのみ更新＋世代加算を行う（CORE-OPT-16）。
    state: guarded_state::GuardedPlayerState,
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
    /// フルスクリーン現在値と明示解除世代（respawn 復元および連続再生時の再保証競合防止）。
    fs_track: Mutex<PlayerFullscreenTrackState>,
    /// 直近の `video-params` 由来の表示アスペクト比。未取得は None（一括整列のセル内接配置に使用）。
    pub(super) video_aspect: Mutex<Option<f64>>,
    /// 連続再生の武装キュー（FR-10、仕様決定 S・AD）。
    /// 終端のたびに emitter が先頭を取り出して同一 mpv で再生する。
    /// 将来の項目をまとめて登録する方式で、継続のたびにフロントの
    /// 再武装を待つ設計（再武装が終端に間に合わず途切れる競合があった）を
    /// 置き換えたもの（仕様決定 AD）。
    armed: Mutex<PlayerArmedQueue>,
    /// 起動バックエンド（`mpv` では先読みを一切起動しない）。
    backend: super::PlayerBackend,
    /// プレイヤーカード上で明示指定された画質式（`PlayerAction::Quality` 実行時に更新）。
    explicit_format: Mutex<Option<String>>,
    /// ワーカーへ直近適用済みの `ytdl-format`（`loadfile` フォールバック時の差分同期用）。
    applied_ytdl_format: Mutex<String>,
    /// ワーカーへ直近適用済みの正規化済み PO Token（`loadfile` フォールバック時の差分同期用）。
    applied_po_token: Mutex<Option<String>>,
    /// ワーカーへ直近適用済みの `js-runtimes` raw option 文字列（`ytdl-raw-options` 差分同期用）。
    applied_js_runtime_raw: Mutex<Option<String>>,
    /// ワーカー起動引数で固定適用済みの `yt-dlp` 実行ファイル（IPC 更新不可、`respawn` 時のみ再解決）。
    applied_ytdlp_program: Mutex<String>,
    /// ワーカーへ直近適用済みの `deno` 実行ファイルパス（`applied_js_runtime_raw` と対で更新）。
    applied_js_runtime_deno: Mutex<Option<PathBuf>>,
    /// 現在の読み込みが `file-loaded` へ到達済みか（ライブ配信 `duration == 0.0` を含む再生中判定）。
    current_file_loaded: AtomicBool,
    /// `ytb-player` の通常 `loadfile` 発行時に記録する還流照合キー（`(load_gen, source_url, key)`）。
    pending_loadfile_key: Mutex<Option<(u64, String, super::prefetch::PrefetchKey)>>,
    /// 現在の読み込みが `eof-reached` に達しているか。
    eof_reached: AtomicBool,
    /// `ytb-player` 向けの次項目ストリーム先読み調停器（最大 1 件・3 状態スロット）。
    prefetch: Arc<PrefetchController>,
    /// 一括整列（`Tile`）のフルスクリーン／最大化解除と geometry 適用を直列化する。
    tile_op: tokio::sync::Mutex<()>,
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
    /// `ytb-player` へ直近反映意図のある SMTC メタデータ・可否状態（`respawn` 再反映用、Issue #514）。
    last_smtc_meta: Mutex<SmtcMetaUpdate>,
    /// `ytb-player` へ直近反映意図のあるオーバーレイメタ情報（`respawn` 再反映用、Issue #741 Phase 2）。
    last_overlay_meta: Mutex<OverlayMetaUpdate>,
}

impl MpvPlayer {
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
        self.state.read(|st| st.video_id.clone())
    }

    /// 指定動画を再生中であれば現在の再生位置（秒）を返す。
    /// スナップショット全体の複製を避けるための軽量参照用（FR-24）。
    pub(crate) fn position_if_video(&self, video_id: &str) -> Option<f64> {
        self.state
            .read(|st| (st.video_id == video_id).then_some(st.position))
    }

    /// 指定動画を再生中かどうかを返す（`String` 複製なしの判定用）。
    pub(crate) fn is_playing_video(&self, video_id: &str) -> bool {
        self.state.read(|st| st.video_id == video_id)
    }

    /// 現在状態のスナップショット。
    pub(crate) fn snapshot(&self) -> PlayerState {
        self.state.snapshot_with_gen().0
    }

    /// 現在状態の世代番号（ロック不要の軽量比較用、CORE-OPT-16）。
    pub(crate) fn state_gen(&self) -> u64 {
        self.state.gen()
    }

    /// 同一ロック下で現在状態のスナップショットと世代番号を取得する（CORE-OPT-16）。
    pub(crate) fn snapshot_with_gen(&self) -> (PlayerState, u64) {
        self.state.snapshot_with_gen()
    }

    /// 再生状態を排他更新し、変化あり（`changed == true`）のときのみ
    /// `state_gen` を加算して `state_dirty` を通知する（CORE-OPT-16）。
    pub(super) fn mutate_state<R>(&self, f: impl FnOnce(&mut PlayerState) -> (R, bool)) -> R {
        let (res, changed) = self.state.mutate(f);
        if changed {
            self.notify_state_dirty();
        }
        res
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

    /// 取り出し世代（`player://ended` に載せてフロントの置換基準に使う）。
    pub(crate) fn armed_seq(&self) -> u64 {
        lock(&self.armed).seq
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
        self.arm_load_with_prefetch_key(url, options, None);
    }

    fn arm_load_with_prefetch_key(
        &self,
        url: &str,
        options: serde_json::Value,
        prefetch_key: Option<super::prefetch::PrefetchKey>,
    ) {
        let new_gen = self.load_gen.fetch_add(1, Ordering::SeqCst) + 1;
        lock(&self.ytdl_errors).clear();
        lock(&self.runtime_errors).clear();
        self.notify_ytdl_signal();
        self.begin_loading();
        lock(&self.load_retry).arm(url, options);
        *lock(&self.pending_loadfile_key) = prefetch_key.map(|key| (new_gen, url.to_string(), key));
    }

    fn arm_load_manifest(&self, url: &str, options: serde_json::Value) {
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        lock(&self.ytdl_errors).clear();
        lock(&self.runtime_errors).clear();
        self.notify_ytdl_signal();
        self.begin_loading();
        lock(&self.load_retry).arm_manifest(url, options);
        *lock(&self.pending_loadfile_key) = None;
    }

    pub(super) fn clear_pending_loadfile_key(&self) {
        *lock(&self.pending_loadfile_key) = None;
    }

    /// ワーカーへ実適用済みの ytdl 解決条件から `PrefetchKey` を組み立てる。
    pub(super) fn applied_prefetch_key(&self, video_id: String) -> super::prefetch::PrefetchKey {
        super::prefetch::PrefetchKey {
            video_id,
            ytdl_format: lock(&self.applied_ytdl_format).clone(),
            po_token: lock(&self.applied_po_token).clone(),
            ytdlp_program: lock(&self.applied_ytdlp_program).clone(),
            js_runtime_deno: lock(&self.applied_js_runtime_deno).clone(),
        }
    }

    pub(super) fn pending_loadfile_video_id(&self, expected_gen: u64) -> Option<String> {
        lock(&self.pending_loadfile_key)
            .as_ref()
            .filter(|(armed_gen, _, _)| *armed_gen == expected_gen)
            .map(|(_, _, key)| key.video_id.clone())
    }

    pub(super) fn is_prefetched_manifest_load(&self, expected_load_gen: u64) -> bool {
        self.load_gen.load(Ordering::SeqCst) == expected_load_gen
            && lock(&self.load_retry).is_prefetched_manifest()
    }

    #[cfg(test)]
    pub(crate) fn load_gen_for_test(&self) -> u64 {
        self.load_gen.load(Ordering::SeqCst)
    }

    pub(super) fn end_loading(&self) {
        *lock(&self.loading_since) = None;
    }

    /// `file-loaded` 前の読み込み失敗に対する再試行を 1 回だけ予約する。
    /// - `load-manifest` 初回失敗: `ManifestFallbackToLoadfile`（`LOAD_RETRY_DELAY` なしで最大 1 回 `loadfile` へフォールバック）
    /// - 通常 `loadfile` 失敗: `Scheduled`（BG-9、仕様決定 BJ）
    fn try_begin_load_retry(&self, expected_load_gen: u64) -> RetryAttempt {
        let mut retry = lock(&self.load_retry);
        if self.load_gen.load(Ordering::SeqCst) != expected_load_gen {
            return RetryAttempt::Stale;
        }
        let Some((gen, is_manifest_fallback)) = retry.begin_retry_or_fallback() else {
            return RetryAttempt::Exhausted;
        };
        if is_manifest_fallback {
            // 同一 `load_retry` ロック内で失敗対象動画 ID を抽出し、
            // 並行切替時の TOCTOU による別動画の誤 Evict を防ぐ。
            let failed_video_id = retry.spec_for(gen).and_then(|(url, _)| {
                crate::model::MediaId::parse_url(&url).map(|id| id.to_string())
            });
            // `loadfile` フォールバック時は古い先読みキャッシュを破棄し、
            // 以降の FR-95 診断を `loadfile` 側の fresh yt-dlp 出力で分類する。
            self.prefetch.cancel_all();
            lock(&self.ytdl_errors).clear();
            lock(&self.runtime_errors).clear();
            self.terminal.clear_ended_reason();
            RetryAttempt::ManifestFallbackToLoadfile {
                retry_gen: gen,
                failed_video_id,
            }
        } else {
            lock(&self.ytdl_errors).reset_end_marker_for_retry();
            self.terminal.clear_ended_reason();
            RetryAttempt::Scheduled(gen)
        }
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

    /// 終了理由を emitter の終端分岐へ注入する（理由に応じた通常の継続可否を維持）。
    pub(crate) fn end_with(&self, reason: &str) {
        self.clear_load_requested_at();
        let _ = self.ended_tx.send(EndedSignal::plain(reason));
    }

    /// 連続再生を抑止した終端通知を emitter へ注入する。
    /// ウォッチドッグの再起動打ち切りや IPC 切断済みの失敗など、ワーカーが生存していない
    /// 経路で通常の終端処理（履歴保存・ended 送出・掃除）だけを再利用するための口。
    pub(crate) fn end_terminal_only(&self, reason: &str) {
        self.clear_load_requested_at();
        let _ = self.ended_tx.send(EndedSignal::terminal_only(reason));
    }

    /// `ytdl_errors` の切断記録または現在の `IpcClient` 状態から、
    /// ワーカーとの IPC が切断・破損済みかを返す。
    pub(crate) async fn is_ipc_disconnected(&self) -> bool {
        let ytdl_disconnected = lock(&self.ytdl_errors).is_disconnected();
        ytdl_disconnected || self.ipc.read().await.is_disconnected()
    }

    pub(crate) fn state_dirty(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.state_dirty)
    }

    pub(crate) fn notify_state_dirty(&self) {
        // `spawn_emitter` と `ChatPoller::run_replay_with` の双方が状態読取前に
        // `pin! + enable()` で同時待機するため、全員を起床させる。
        self.state_dirty.notify_waiters();
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.prefetch.cancel_all();
    }
}

mod guarded_state {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use crate::model::PlayerState;
    use crate::util::lock;

    /// `PlayerState` と単調増加する状態世代 `state_gen` を構造的に一体化するラッパ（CORE-OPT-16）。
    ///
    /// 内部の `Mutex<PlayerState>` は本モジュール外（`player` の子モジュールを含む）から
    /// 直接可変ロックできないため、`mutate` 経由の書き換えで必ず世代加算が行われる。
    pub(super) struct GuardedPlayerState {
        state: Mutex<PlayerState>,
        gen: AtomicU64,
    }

    impl GuardedPlayerState {
        pub(super) fn new(initial: PlayerState) -> Self {
            Self {
                state: Mutex::new(initial),
                gen: AtomicU64::new(1),
            }
        }

        pub(super) fn gen(&self) -> u64 {
            self.gen.load(Ordering::Acquire)
        }

        pub(super) fn read<R>(&self, f: impl FnOnce(&PlayerState) -> R) -> R {
            let st = lock(&self.state);
            f(&st)
        }

        pub(super) fn snapshot_with_gen(&self) -> (PlayerState, u64) {
            let st = lock(&self.state);
            (st.clone(), self.gen.load(Ordering::Acquire))
        }

        pub(super) fn mutate<R>(&self, f: impl FnOnce(&mut PlayerState) -> (R, bool)) -> (R, bool) {
            let mut st = lock(&self.state);
            let (res, changed) = f(&mut st);
            if changed {
                self.gen.fetch_add(1, Ordering::Release);
            }
            (res, changed)
        }
    }
}
