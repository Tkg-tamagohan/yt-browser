//! 終端イベント（end-file / ソケット切断）と意図的リロードの区別を管理する。
use crate::util::lock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;

/// 遅延 `end-file("eof")` 吸収状態: 未武装。
const STALE_EOF_NONE: u8 = 0;
/// 遅延 `end-file("eof")` 吸収状態: 武装中（次に来る `end-file("eof")` を 1 回保留吸収）。
const STALE_EOF_ARMED: u8 = 1;
/// 遅延 `end-file("eof")` 吸収状態: `eof` 吸収済み（後続が `stop`/`redirect` なら予約消化、それ以外の実終端なら予約精算して受理）。
const STALE_EOF_CONSUMED: u8 = 2;

/// 終端イベント（end-file / ソケット切断）と意図的なリロードの区別を管理する。
/// `loadfile ... replace`（画質変更）は旧ファイルの `end-file` を発生させるが、
/// これを終了と取り違えないために `pending_replaces` で回数を数える。
#[derive(Default)]
pub(crate) struct TerminalTracker {
    /// 記録済みの終了理由。Some ならこのインスタンスは終端済み。
    ended_reason: Mutex<Option<String>>,
    /// 発行済みで未処理の `loadfile ... replace` の回数。
    pending_replaces: AtomicU32,
    /// `close_on_eof=off` で eof 終端後も残されたインスタンスの目印
    /// （FR-43、仕様決定 BS）。履歴の completed 判定を残された
    /// インスタンスの後続の終端（mpv 窓の手動終了等）でも維持するための
    /// フラグで、次ファイルのロード完了またはリセットで解除する。
    kept_eof: AtomicU32,
    /// 直前の実 `end-file` により mpv がファイルをアンロード済みの状態か。
    /// `handle_load_error` の 200ms 待機中や自動再送の 1.5 秒待機中に `switch` や画質変更で
    /// `loadfile replace` するとき、不要な `pending_replaces` を積んで次動画の失敗を
    /// 飲み込むのを防ぐ（FR-95、仕様決定 EA）。
    unloaded: AtomicBool,
    /// `--keep-open=yes` の `eof-reached=true` から次動画へ replace 遷移する直前に、
    /// 旧ファイル由来の遅延 `end-file("eof")` を吸収しつつ、`--keep-open=no` 経路での
    /// 後続 `end-file("error")` 黙殺も防ぐための 3 状態フラグ（`STALE_EOF_*`）。
    stale_eof_state: AtomicU8,
}

impl TerminalTracker {
    /// `loadfile ... replace` を発行する直前に呼ぶ。発生する end-file は無視される。
    #[cfg(test)]
    pub(crate) fn begin_replace(&self) {
        self.pending_replaces.fetch_add(1, Ordering::SeqCst);
    }

    /// `pending_replaces` を 0 で飽和させて 1 減らし、実際に消費できたら `true` を返す。
    fn try_consume_replace(&self) -> bool {
        self.pending_replaces
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .is_ok()
    }

    /// replace コマンド自体が失敗したときに予約を取り消す。
    pub(crate) fn cancel_replace(&self) {
        let _ = self.try_consume_replace();
        self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
    }

    /// `--keep-open=yes` の EOF 待機状態から連続再生の次項目へ replace 遷移する直前に呼ぶ。
    /// `ended_reason` ロック配下で `unloaded` を確認し、未アンロードであれば `pending_replaces` 予約・
    /// `ended_reason` 解除・遅延 `end-file("eof")` 吸収武装を一括設定して `true` を返す。
    /// 既に実 `end-file` でアンロード済み（`--keep-open=no` 等）であれば予約を積まず `false` を返す。
    pub(crate) fn prepare_replace_from_kept_open_eof(&self) -> bool {
        let mut ended = lock(&self.ended_reason);
        *ended = None;
        if self.unloaded.swap(false, Ordering::SeqCst) {
            self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
            false
        } else {
            let prev_stale = self.stale_eof_state.swap(STALE_EOF_ARMED, Ordering::SeqCst);
            if prev_stale != STALE_EOF_CONSUMED {
                self.pending_replaces.fetch_add(1, Ordering::SeqCst);
            }
            true
        }
    }

    /// `switch` や画質変更で `loadfile ... replace` を発行する直前に呼ぶ（FR-95）。
    /// 旧ファイルが未アンロード（再生中・読み込み中・`--keep-open=yes` の EOF 待機中）なら
    /// `pending_replaces` を +1 しつつ `ended_reason` を解除して `true` を返す。
    /// 既に `end-file` でアンロード済み（`handle_load_error` の 200ms 待機中や自動再送の
    /// 1.5 秒待機中を含む）であれば `pending_replaces` は積まず、`ended_reason` のみを
    /// 解除して `unloaded` を `false` に戻し `false` を返す。
    pub(crate) fn prepare_replace(&self) -> bool {
        let mut ended = lock(&self.ended_reason);
        let was_eof = ended.as_deref() == Some("eof");
        *ended = None;
        if self.unloaded.swap(false, Ordering::SeqCst) {
            self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
            false
        } else {
            let next_stale = if was_eof {
                STALE_EOF_ARMED
            } else {
                STALE_EOF_NONE
            };
            let prev_stale = self.stale_eof_state.swap(next_stale, Ordering::SeqCst);
            if prev_stale != STALE_EOF_CONSUMED {
                self.pending_replaces.fetch_add(1, Ordering::SeqCst);
            }
            true
        }
    }

    /// `prepare_replace` 後の `loadfile_replace` 自体が失敗したときに状態を巻き戻す。
    pub(crate) fn cancel_prepared_replace(&self, armed_replace: bool) {
        let _ended = lock(&self.ended_reason);
        if armed_replace {
            self.cancel_replace();
        } else {
            self.unloaded.store(true, Ordering::SeqCst);
        }
    }

    /// アンロード済みの状態から新規 `loadfile` を送る直前に呼ぶ（非 keep-open 継続や自動再送）。
    pub(crate) fn mark_loading_started(&self) {
        let _ended = lock(&self.ended_reason);
        self.unloaded.store(false, Ordering::SeqCst);
    }

    /// 新しいファイルのロード完了。end-file の取りこぼしでカウンタが残った場合の掃除。
    /// mpv は同一ソケット上で旧ファイルの end-file を新ファイルの file-loaded より
    /// 先に送るため、この時点で記録済みの終端理由は必ず旧ファイルのもの。
    /// 連続再生（次項目の loadfile）ではここで ended_reason をリセットしないと
    /// 2 本目以降の終端が受理されずキューが停止する。
    pub(crate) fn on_file_loaded(&self) {
        let mut ended = lock(&self.ended_reason);
        self.pending_replaces.store(0, Ordering::SeqCst);
        self.kept_eof.store(0, Ordering::SeqCst);
        self.unloaded.store(false, Ordering::SeqCst);
        self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
        *ended = None;
    }

    /// end-file を終端イベントとして処理するなら true を返し理由を記録する。
    /// replace 由来の end-file は消化して false を返す。二重記録はしない。
    pub(crate) fn on_end_file(&self, reason: &str) -> bool {
        let mut ended = lock(&self.ended_reason);
        let stale = self.stale_eof_state.load(Ordering::SeqCst);
        if reason == "eof" && stale == STALE_EOF_ARMED {
            self.stale_eof_state
                .store(STALE_EOF_CONSUMED, Ordering::SeqCst);
            return false;
        }
        if stale == STALE_EOF_CONSUMED {
            self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
            if matches!(reason, "stop" | "redirect") {
                let _ = self.try_consume_replace();
                return false;
            }
            // `stop` / `redirect` を伴わず実終端（`error` や次曲の `eof` 等）が到着した場合、
            // 先行の `end-file("eof")` は `--keep-open=no` による実アンロードだったため、
            // 未消化の置換予約 1 件を精算したうえで本終端を受理する。
            let _ = self.try_consume_replace();
            if ended.is_some() {
                self.unloaded.store(true, Ordering::SeqCst);
                return false;
            }
            *ended = Some(reason.to_string());
            self.unloaded.store(true, Ordering::SeqCst);
            return true;
        }
        if self.try_consume_replace() {
            self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
            return false;
        }
        if ended.is_some() {
            self.unloaded.store(true, Ordering::SeqCst);
            return false;
        }
        *ended = Some(reason.to_string());
        self.unloaded.store(true, Ordering::SeqCst);
        true
    }

    /// `eof-reached=true`（keep-open 下で end-file が来ない経路の終端）。
    /// replace 予約を消化しない: キュー済みの旧ファイル EOF 通知が予約を消して
    /// 続く replace 由来の end-file を終端にしてしまう競合を防ぐ。
    /// 予約中に無視した EOF は、新ファイルが同じ末尾位置から再開されて
    /// すぐ再度 eof-reached になるため、最終的には終端として受理される。
    pub(crate) fn on_eof(&self) -> bool {
        if self.pending_replaces.load(Ordering::SeqCst) > 0 {
            return false;
        }
        self.record("eof")
    }

    /// 終端理由を一度だけ記録する。既に記録済みなら false。
    fn record(&self, reason: &str) -> bool {
        let mut ended = lock(&self.ended_reason);
        if ended.is_some() {
            return false;
        }
        *ended = Some(reason.to_string());
        true
    }

    /// ソケット切断。まだ終端が記録されていなければ "process_exit" で記録して true。
    pub(crate) fn on_disconnect(&self) -> bool {
        self.record("process_exit")
    }

    /// 履歴保存用の completed 判定。終端理由が eof のときのみ true。
    /// `rearm_after_eof` で残されたインスタンスは `kept_eof` でも true を維持する。
    pub(crate) fn completed(&self) -> bool {
        lock(&self.ended_reason).as_deref() == Some("eof")
            || self.kept_eof.load(Ordering::SeqCst) > 0
    }

    /// `close_on_eof=off` の eof 終端でインスタンスを残すときに呼ぶ
    /// （FR-43、仕様決定 BS）。記録済みの終端理由を解除して後続の
    /// 終端（mpv 窓の手動終了によるソケット切断や、シーク巻き戻し後の
    /// 再 eof）を受理できるようにする。eof 到達済みの事実は `kept_eof` に
    /// 移し、履歴の completed 判定を維持する。
    pub(crate) fn rearm_after_eof(&self) {
        *lock(&self.ended_reason) = None;
        self.kept_eof.store(1, Ordering::SeqCst);
    }

    /// `file-loaded` 前のロード失敗への自動再送（BG-9、仕様決定 BJ）で、
    /// 記録済みの終端理由を撤回する。撤回しないと再送後の end-file が
    /// record の二重記録抑止で受理されない。replace 予約は再送対象の
    /// end-file が既に消化済みなので触らない。
    pub(crate) fn clear_ended_reason(&self) {
        *lock(&self.ended_reason) = None;
    }

    /// プロセス再起動（仕様決定 BE）で全状態を初期値へ戻す。
    /// 記録済みの終端理由と残りの replace 予約を消す。
    pub(crate) fn reset(&self) {
        let mut ended = lock(&self.ended_reason);
        *ended = None;
        self.pending_replaces.store(0, Ordering::SeqCst);
        self.kept_eof.store(0, Ordering::SeqCst);
        self.unloaded.store(false, Ordering::SeqCst);
        self.stale_eof_state.store(STALE_EOF_NONE, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::TerminalTracker;

    /// 終端判定: eof は completed、それ以外の終了は不完全のまま。
    #[test]
    fn terminal_completed_only_for_eof() {
        let t = TerminalTracker::default();
        assert!(!t.completed());
        assert!(t.on_end_file("eof"));
        assert!(t.completed());

        let t = TerminalTracker::default();
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }

    /// 終端判定: 画質変更（loadfile replace）由来の end-file は終了扱いしない。
    #[test]
    fn replace_end_file_is_ignored() {
        let t = TerminalTracker::default();
        t.begin_replace();
        assert!(!t.on_end_file("stop"));
        // 予約は1回分だけ。次の真の end-file は終端として処理される
        assert!(t.on_end_file("eof"));
        assert!(t.completed());
    }

    /// 終端判定: replace 発行失敗時の取消でカウンタが残らない。
    #[test]
    fn cancel_replace_keeps_terminal_detection() {
        let t = TerminalTracker::default();
        t.begin_replace();
        t.cancel_replace();
        assert!(t.on_end_file("eof"));
    }

    /// 終端判定: 二重の終端イベントと切断通知は一度だけ受理する。
    #[test]
    fn terminal_is_recorded_once() {
        let t = TerminalTracker::default();
        assert!(t.on_end_file("eof"));
        assert!(!t.on_end_file("stop"));
        assert!(!t.on_disconnect());

        let t = TerminalTracker::default();
        assert!(t.on_disconnect());
        assert!(!t.on_end_file("eof"));
        assert!(!t.completed());
    }

    /// 終端判定: file-loaded で取りこぼした replace 予約を掃除する。
    #[test]
    fn file_loaded_clears_pending_replaces() {
        let t = TerminalTracker::default();
        t.begin_replace();
        t.on_file_loaded();
        // 予約が残っていないので次の end-file は終端になる
        assert!(t.on_end_file("eof"));
    }

    /// 連続再生: 前項目の file-loaded で終端理由がリセットされ、
    /// 2 本目の EOF も終端として受理される（キュー停滞の回帰テスト）。
    /// 2 本目で途中終了したときは completed=false を引き継がない。
    #[test]
    fn file_loaded_resets_ended_reason_for_next_item() {
        let t = TerminalTracker::default();
        // 1 本目が EOF 終了
        assert!(t.on_eof());
        assert!(t.completed());
        // 連続再生で次項目のロード完了 → 終端理由は新ファイル用にリセット
        t.on_file_loaded();
        assert!(!t.completed());
        // 2 本目の途中終了が受理される
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }

    /// 終端判定: ロード失敗の自動再送（BG-9、仕様決定 BJ）で撤回した終端理由は
    /// 再送後の end-file が受理される。撤回しても replace 予約は消えない。
    #[test]
    fn clear_ended_reason_reenables_terminal_detection() {
        let t = TerminalTracker::default();
        // 1 回目のロード失敗が終端として記録される
        assert!(t.on_end_file("error"));
        // 自動再送の予約で撤回すると、再送後の end-file が終端として受理される
        t.clear_ended_reason();
        assert!(t.on_end_file("error"));
        assert!(!t.on_end_file("eof")); // 二重記録はしない

        // replace 予約は撤回の影響を受けない
        let t = TerminalTracker::default();
        t.begin_replace();
        assert!(!t.on_end_file("stop"));
        assert!(t.on_end_file("error"));
        t.clear_ended_reason();
        assert!(t.on_end_file("eof"));
    }

    /// 終端判定: `close_on_eof=off` で残された eof 終端インスタンスの再武装
    /// （FR-43、仕様決定 BS）。後続の終端を受理しつつ completed を維持する。
    #[test]
    fn rearm_after_eof_keeps_completed_and_reattaches() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.completed());
        // 残す経路で再武装すると次の終端を受理できる
        t.rearm_after_eof();
        assert!(t.on_disconnect());
        // 履歴の completed は eof 到達済みの事実で維持される
        assert!(t.completed());
    }

    /// 終端判定: 再武装後に新しいファイルがロードされた場合、
    /// kept_eof は解除されて新しい終端理由へ従う。
    #[test]
    fn file_loaded_clears_kept_eof() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        t.rearm_after_eof();
        assert!(t.completed());
        t.on_file_loaded();
        assert!(!t.completed());
        // 新ファイルの途中終了が受理される
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }

    /// 終端判定: プロセス再起動の reset は kept_eof も初期化する。
    #[test]
    fn reset_clears_kept_eof() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        t.rearm_after_eof();
        assert!(t.completed());
        t.reset();
        assert!(!t.completed());
    }

    /// 終端判定: replace 予約中に届いた旧ファイルの eof-reached は
    /// 予約を消費しない（続く replace 由来の end-file が終端になる競合の防止）。
    /// begin_replace → 旧 eof-reached → 旧 end-file(stop) → file-loaded の順を検証する。
    #[test]
    fn stale_eof_during_replace_does_not_consume_reservation() {
        let t = TerminalTracker::default();
        t.begin_replace();
        // 旧ファイルの EOF 通知がキュー残りで到着しても予約を消化しない
        assert!(!t.on_eof());
        // replace 由来の end-file は引き続き予約を消費して無視される
        assert!(!t.on_end_file("stop"));
        t.on_file_loaded();
        // 新ファイルが同じ末尾位置から再度 EOF になれば終端として受理される
        assert!(t.on_eof());
        assert!(t.completed());
    }

    /// B-1 回帰テスト: `pending_replaces == 0` の状態から `cancel_replace()` を呼んでも
    /// `u32::MAX` へアンダーフローせず、後続の終端検出が正常に機能することを検証する。
    #[test]
    fn cancel_replace_from_zero_does_not_underflow() {
        let t = TerminalTracker::default();
        t.cancel_replace();
        t.cancel_replace();
        assert!(t.on_end_file("eof"));
        assert!(t.completed());

        // prepare_replace 後の cancel_replace 重複でもアンダーフローしない
        let t = TerminalTracker::default();
        assert!(t.prepare_replace());
        t.cancel_replace();
        t.cancel_replace();
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }

    /// 多層防御: keep-open EOF からの replace 遷移後に旧ファイルの遅延 end-file("eof") が
    /// 到着しても pending_replaces を消費せず、続くアンロード由来の end-file("stop") を
    /// 正しく吸収し、その後の次トラック終端を受理できることを検証する。
    #[test]
    fn kept_open_eof_replace_absorbs_stale_eof_without_consuming_replace() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.completed());

        t.prepare_replace_from_kept_open_eof();
        // 旧ファイル由来の遅延 end-file("eof") は pending_replaces を消費せず無視される
        assert!(!t.on_end_file("eof"));
        // 続く新ファイル読み込みに伴うアンロード end-file("stop") も予約で吸収される
        assert!(!t.on_end_file("stop"));
        t.on_file_loaded();

        // 次トラックの自然終端は通常通り受理される
        assert!(t.on_eof());
        assert!(t.completed());
    }

    /// 多層防御: 遅延 end-file("eof") が来ない正常系（end-file("stop") のみ）では
    /// try_consume_replace() により ignore_stale_eof_end_file がリセットされ、
    /// 次トラックの end-file("eof") が誤って吸収されないことを検証する。
    #[test]
    fn normal_replace_stop_clears_stale_eof_flag() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        t.prepare_replace_from_kept_open_eof();
        // 正常系: stop のみ到着して予約を消費
        assert!(!t.on_end_file("stop"));
        // on_file_loaded を待たずに次トラックが end-file("eof") を返しても受理される
        assert!(t.on_end_file("eof"));
        assert!(t.completed());
    }

    /// 多層防御: prepare_replace() で keep-open EOF（未アンロードかつ ended == Some("eof")）
    /// から遷移した場合も遅延 end-file("eof") を吸収し、cancel_replace / on_file_loaded / reset
    /// でフラグがクリアされることを検証する。
    #[test]
    fn prepare_replace_from_eof_sets_and_resets_stale_eof_flag() {
        // prepare_replace 経路での吸収
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.prepare_replace());
        assert!(!t.on_end_file("eof"));
        assert!(!t.on_end_file("stop"));
        t.on_file_loaded();
        assert!(t.on_end_file("eof"));

        // cancel_replace でフラグがクリアされる
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        t.prepare_replace_from_kept_open_eof();
        t.cancel_replace();
        assert!(t.on_end_file("eof"));

        // reset でフラグがクリアされる
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.prepare_replace_from_kept_open_eof());
        t.reset();
        assert!(t.on_end_file("eof"));
    }

    /// 多層防御: `--keep-open=no`（`mpv.extra_args` 上書き）で `eof-reached=true` と
    /// 実アンロードの `end-file("eof")` が連続発生する 2 経路いずれでも、
    /// 次曲のロード失敗 `end-file("error")` が置換予約に飲み込まれず受理されることを検証する。
    #[test]
    fn keep_open_no_continue_does_not_swallow_next_item_load_error() {
        // 経路 1: on_eof -> prepare_replace_from_kept_open_eof -> end-file("eof") -> 次曲 end-file("error")
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.prepare_replace_from_kept_open_eof());
        assert!(!t.on_end_file("eof"));
        assert!(t.on_end_file("error"));
        assert!(!t.completed());

        // 経路 2: on_eof -> end-file("eof") 先着（unloaded=true 記録） -> prepare_replace_from_kept_open_eof (false) -> 次曲 end-file("error")
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(!t.on_end_file("eof"));
        assert!(!t.prepare_replace_from_kept_open_eof());
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }

    /// 多層防御: `STALE_EOF_CONSUMED` 状態中に手動切替や画質変更で `prepare_replace()` が
    /// 呼ばれたとき、未精算の置換予約 1 件を流用して `pending_replaces` のリークを防ぎ、
    /// 2 曲目中断の `end-file("stop")` 後に続く 3 曲目の `end-file("error")` を受理できることを検証する。
    #[test]
    fn prepare_replace_during_stale_eof_consumed_reuses_pending_replace() {
        let t = TerminalTracker::default();
        assert!(t.on_eof());
        assert!(t.prepare_replace_from_kept_open_eof());
        // 1 曲目の実アンロード end-file("eof") で STALE_EOF_CONSUMED へ遷移
        assert!(!t.on_end_file("eof"));
        // 2 曲目の file-loaded 前に手動切替／画質変更で prepare_replace() が呼ばれる
        assert!(t.prepare_replace());
        // 2 曲目中断の end-file("stop") は流用した置換予約 1 件で吸収される
        assert!(!t.on_end_file("stop"));
        // 3 曲目のロード失敗 end-file("error") はリークした予約に飲み込まれず受理される
        assert!(t.on_end_file("error"));
        assert!(!t.completed());
    }
}
