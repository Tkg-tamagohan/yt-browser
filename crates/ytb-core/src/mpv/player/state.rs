//! `MpvPlayer` が内部で保持する状態型・純粋ヘルパ群（同階層内の葉モジュール）。
use super::super::error_diag::PlaybackErrorSummary;
use super::super::terminal::TerminalTracker;
use super::super::IpcError;
use crate::model::QueueArmItem;
use crate::util::lock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// ロード失敗の自動再送の予約状態（BG-9、仕様決定 BJ）。
/// loadfile 1 回につき再送を 1 回だけ許す。
#[derive(Default)]
pub(super) struct LoadRetryState {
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
    pub(super) fn arm(&mut self, url: &str, options: serde_json::Value) {
        self.arm_with_method(url, options, LoadMethod::Loadfile);
    }

    /// 新しい `load-manifest` の発行を記録する（失敗時は最大 1 回 `loadfile` へ即時フォールバック）。
    pub(super) fn arm_manifest(&mut self, url: &str, options: serde_json::Value) {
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

    pub(super) fn is_prefetched_manifest(&self) -> bool {
        self.spec.as_ref().is_some_and(|s| {
            s.method == LoadMethod::PrefetchedManifest && !s.manifest_fallback_used
        })
    }

    /// 再送を 1 回だけ予約する（通常 `loadfile` 互換 API）。
    #[cfg(test)]
    pub(super) fn begin_retry(&mut self) -> Option<u64> {
        let spec = self.spec.as_mut().filter(|s| !s.retried)?;
        spec.retried = true;
        Some(spec.gen)
    }

    /// 失敗時の再試行種別を決定する。
    /// `PrefetchedManifest` 初回失敗時は即時 `loadfile` フォールバック（`true`）を最大 1 回だけ許可し、
    /// 以降の再試行は通常の `loadfile` 1 回自動再送（`false`）へ合流して無限ループを防ぐ。
    pub(super) fn begin_retry_or_fallback(&mut self) -> Option<(u64, bool)> {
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
    pub(super) fn spec_for(&self, gen: u64) -> Option<(String, serde_json::Value)> {
        self.spec
            .as_ref()
            .filter(|s| s.gen == gen)
            .map(|s| (s.url.clone(), s.options.clone()))
    }
}

/// 連続再生の次項目へ継続してよい終端理由か（ホワイトリスト）。
/// `process_exit`・`stop`・`quit`・`redirect`・`unknown` 等ではキューを消費せず、
/// 閉じた IPC パイプへの再読み込みも抑止する。
pub(crate) fn is_continuable_end_reason(reason: &str) -> bool {
    matches!(reason, "eof" | "error")
}

/// `ended_tx` で emitter へ伝える終了通知（FR-95、仕様決定 EA）。
/// `file-loaded` 前の `reason="error"` 失敗時のみ `error_kind` / `error_detail` を付与する。
/// `kept_open` は `--keep-open=yes` の `eof-reached=true` 経由の EOF 終端（旧ファイルが
/// 未アンロードで `loadfile replace` 時に `end-file(stop)` が発生する経路）のときのみ `true`。
/// `allow_continue` は武装キューの次項目へ連続再生してよいときのみ `true`
/// （ワーカー終了・IPC 切断済みの `error` 経路や非継続理由では `false`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EndedSignal {
    pub reason: String,
    pub kept_open: bool,
    pub allow_continue: bool,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
}

impl EndedSignal {
    pub(crate) fn plain(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let allow_continue = is_continuable_end_reason(&reason);
        Self {
            reason,
            kept_open: false,
            allow_continue,
            error_kind: None,
            error_detail: None,
        }
    }

    pub(crate) fn terminal_only(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            kept_open: false,
            allow_continue: false,
            error_kind: None,
            error_detail: None,
        }
    }

    pub(super) fn eof_kept_open() -> Self {
        Self {
            reason: "eof".to_string(),
            kept_open: true,
            allow_continue: true,
            error_kind: None,
            error_detail: None,
        }
    }

    pub(super) fn with_error(summary: PlaybackErrorSummary, allow_continue: bool) -> Self {
        Self {
            reason: "error".to_string(),
            kept_open: false,
            allow_continue,
            error_kind: Some(summary.kind.as_str().to_string()),
            error_detail: summary.detail,
        }
    }
}

/// ロード失敗の自動再送予約の成否（世代照合を含む）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RetryAttempt {
    /// 待機中に新規読み込みやポンプ停止が起き、世代が失効した。
    Stale,
    /// `load-manifest` 失敗に対し、`LOAD_RETRY_DELAY` なしで最大 1 回だけ `loadfile` へフォールバックする。
    ManifestFallbackToLoadfile {
        retry_gen: u64,
        failed_video_id: Option<String>,
    },
    /// 自動再送を 1 回予約した（値は `LoadRetryState` の世代）。
    Scheduled(u64),
    /// 既に再送済み、または再送対象が未武装。
    Exhausted,
}

/// フルスクリーン現在値と明示解除世代の管理。
/// `respawn` 時のフルスクリーン復元、`load_video_inner` での連続再生時フルスクリーン再保証、
/// および一括整列（`Tile`）による明示解除との競合防止に使う。
#[derive(Default)]
pub(super) struct FullscreenTrackState {
    /// ワーカーの `fullscreen` プロパティ現在値（`OBSERVED_PROPERTIES` で追従）。
    pub(super) active: bool,
    /// 一括整列等による明示的なフルスクリーン解除の世代番号。
    pub(super) explicit_exit_gen: u64,
}

impl FullscreenTrackState {
    /// `load_video_inner` 開始時の `(fullscreen 現在値, 明示解除世代)` を取得する。
    pub(super) fn snapshot_for_load(&self) -> (bool, u64) {
        (self.active, self.explicit_exit_gen)
    }

    /// 明示的に `set_property fullscreen false` を送信した直後に呼び、
    /// `active` を同期的に落としつつ明示解除世代を進める。
    pub(super) fn mark_explicit_exit(&mut self) {
        self.active = false;
        self.explicit_exit_gen = self.explicit_exit_gen.wrapping_add(1);
    }

    /// `load_video_inner` の `loadfile` 後にフルスクリーンを再保証してよいか判定する。
    /// ロード開始前にフルスクリーンであり、かつその間に明示解除が割り込んでいない場合のみ `true` を返す。
    pub(super) fn should_reassert_fullscreen(&self, was_fullscreen: bool, exit_gen: u64) -> bool {
        was_fullscreen && self.explicit_exit_gen == exit_gen
    }

    /// `fullscreen` プロパティ変化を反映する。
    pub(super) fn on_fullscreen_change(&mut self, is_fs: bool) {
        self.active = is_fs;
    }

    /// 自動再起動（`respawn`）前のフルスクリーン状態を返す。
    pub(super) fn take_for_respawn(&mut self) -> bool {
        self.active
    }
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
    pub(super) items: VecDeque<QueueArmItem>,
    pub(super) loop_all: bool,
    pub(super) seq: u64,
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
    pub(super) fn set(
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
    pub(super) fn take_next(&mut self) -> Option<QueueArmItem> {
        let next = self.items.pop_front()?;
        self.seq += 1;
        self.current_uid = Some(next.uid);
        if self.loop_all {
            self.items.push_back(next.clone());
        }
        Some(next)
    }

    /// 終端理由と終了した動画 ID を考慮して次項目を取り出す（FR-95、仕様決定 EA）。
    /// 継続再生対象は `is_continuable_end_reason`（`"eof"` / `"error"`）のみとし、
    /// `process_exit`・`stop`・`quit`・`redirect`・`unknown` 等では状態を変更せず `None` を返す。
    /// `loop_all` 時にエラー終端した項目が現行のループ対象に含まれている場合のみその `uid` を
    /// 失敗済みとして記録し、現行ループの全項目が失敗済みになった時点で継続を打ち切って `None` を返す。
    /// 読み込み中に削除された項目の失敗は残存項目に対して数えないため、残り 1 件の未再生項目を
    /// 巻き添えで打ち切るのを防ぐ。
    pub(super) fn take_next_for_end(
        &mut self,
        reason: &str,
        ended_video_id: &str,
    ) -> Option<QueueArmItem> {
        if !is_continuable_end_reason(reason) {
            return None;
        }
        match reason {
            "eof" => {
                self.failed_uids.clear();
                self.take_next()
            }
            "error" => {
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
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn current_uid(&self) -> Option<i64> {
        self.current_uid
    }

    #[cfg(test)]
    pub(super) fn failed_uids(&self) -> &HashSet<i64> {
        &self.failed_uids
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
pub(super) fn can_execute_load_retry(
    current_load_gen: u64,
    expected_load_gen: u64,
    disconnected: bool,
) -> bool {
    current_load_gen == expected_load_gen && !disconnected
}

/// 連続再生の次項目読み込み前に `TerminalTracker` を整える純粋ヘルパ（FR-95）。
pub(super) fn prepare_terminal_for_continue(
    terminal: &TerminalTracker,
    reason: &str,
    kept_open: bool,
) -> bool {
    if kept_open {
        return terminal.prepare_replace_from_kept_open_eof();
    }
    if is_continuable_end_reason(reason) {
        terminal.clear_ended_reason();
        terminal.mark_loading_started();
    }
    false
}

/// 取得要求時の世代・動画 ID が現在と一致する場合のみ SponsorBlock 区間を差し込む。
pub(super) fn apply_sponsor_segments_if_current(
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
pub(super) enum LoadTerminalPrep<'a> {
    /// `switch_video`: 未アンロード時のみ replace 予約を張る。
    Replace,
    /// `continue_video`: 終端理由と `kept_open` に応じて次項目読み込み向けに整える。
    Continue { reason: &'a str, kept_open: bool },
}

pub(super) fn clone_ipc_error(err: &IpcError) -> IpcError {
    match err {
        IpcError::Io(e) => IpcError::Io(std::io::Error::new(e.kind(), e.to_string())),
        IpcError::Mpv(msg) => IpcError::Mpv(msg.clone()),
        IpcError::Timeout => IpcError::Timeout,
        IpcError::Closed => IpcError::Closed,
    }
}
