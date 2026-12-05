//! Windows WebView2 `TrySuspend` と Rust 側 dirty flag 再同期（Issue #243・決定 D）。
//!
//! - メインウィンドウの最小化・非表示から 60 秒後に WebView2 の `TrySuspend` を実行する。
//! - アクティブな再生プレイヤー存在中、およびチャットポップアップ窓展開中はサスペンドしない。
//! - 60 秒待機中の復帰ではタイマーを即座にリセット・キャンセルする。
//! - サスペンド中フラグが立っている間は `app.emit` を抑止してドメイン別 dirty flag
//!   （`feed`, `live`, `player`）のみを記録し、ウィンドウ復帰時に `Resume` のうえ
//!   単一の `app://resync` イベントで差分再取得させる。
//! - `TrySuspend` 非対応環境（Linux または古い WebView2 Runtime 等）では Win32 の
//!   強制ワーキングセット縮小を行わず安全にスキップする。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{Emitter, Manager};
use tokio::sync::oneshot;

use crate::util::{lock, ShutdownToken};

/// メインウィンドウの最小化・非表示から `TrySuspend` 実行までの待機時間。
pub(crate) const SUSPEND_DELAY: Duration = Duration::from_secs(60);

/// サスペンド中に `app.emit` を抑止したイベントのドメイン区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirtyDomain {
    Feed,
    Live,
    Player,
}

impl DirtyDomain {
    const FEED_BIT: u8 = 1 << 0;
    const LIVE_BIT: u8 = 1 << 1;
    const PLAYER_BIT: u8 = 1 << 2;

    fn bit(self) -> u8 {
        match self {
            Self::Feed => Self::FEED_BIT,
            Self::Live => Self::LIVE_BIT,
            Self::Player => Self::PLAYER_BIT,
        }
    }

    fn collect_names(bits: u8) -> Vec<&'static str> {
        let mut out = Vec::with_capacity(3);
        if (bits & Self::FEED_BIT) != 0 {
            out.push("feed");
        }
        if (bits & Self::LIVE_BIT) != 0 {
            out.push("live");
        }
        if (bits & Self::PLAYER_BIT) != 0 {
            out.push("player");
        }
        out
    }
}

/// 復帰時にフロントエンドへ送る `app://resync` のペイロード。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct AppResyncPayload {
    pub domains: Vec<&'static str>,
}

/// 60 秒タイマー満了時の判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimerDecision {
    /// すでに復帰済み・世代不一致のため何もしない。
    Ignore,
    /// 除外条件（再生中またはチャットポップアップ展開中）に該当したためスキップ。
    SkipExcluded,
    /// `TrySuspend` 実行へ進む。
    ProceedTrySuspend,
}

/// `TrySuspend` 完了コールバックの判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuspendCompleteAction {
    /// サスペンド状態へ移行完了。
    EnteredSuspended,
    /// 非対応または失敗のため通常状態へ戻す（Win32 強制縮小は行わない）。
    FailedOrUnsupported,
    /// `TrySuspend` 完了前にウィンドウが復帰していたため即 `Resume` が必要。
    StaleNeedResume,
    /// すでに復帰済みかつ `TrySuspend` 自体も未成立のため可視状態復元のみ（必要時）。
    StaleNoop,
    /// 旧世代の遅延コールバック到着時点で別世代が `Suspending` / `Suspended` に入っているため、
    /// WebView2 側の `SetIsVisible(true)` や `Resume()` を一切行わずに無視する。
    StaleSuperseded,
}

/// ウィンドウ復帰時のアクション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestoreAction {
    /// すでに通常状態。
    Noop,
    /// 60 秒タイマー待機中だったためタイマーをキャンセル。
    CancelledTimer,
    /// `Suspending` または `Suspended` から復帰。WebView2 の `Resume` と必要に応じ `app://resync` 送出を行う。
    ResumeAndResync { domains: Vec<&'static str> },
}

#[derive(Debug)]
enum SuspendPhase {
    Active,
    Pending {
        generation: u64,
        /// `Active` へ戻る際に drop して待機中タイマータスクを即座に終了させる。
        _cancel_tx: oneshot::Sender<()>,
    },
    Suspending {
        generation: u64,
    },
    Suspended,
}

#[derive(Debug)]
struct SuspendInner {
    phase: SuspendPhase,
    generation: u64,
    dirty_bits: u8,
}

/// サスペンド状態と dirty flag の共有状態機械。
/// `app.manage(state)` で Tauri State へ登録し、各ドメインの `emit` 箇所から
/// [`suppress_emit_if_suspended`] 経由で参照する。
#[derive(Clone)]
pub(crate) struct WebviewSuspendState {
    inner: Arc<Mutex<SuspendInner>>,
}

impl WebviewSuspendState {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SuspendInner {
                phase: SuspendPhase::Active,
                generation: 0,
                dirty_bits: 0,
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_suspended(&self) -> bool {
        matches!(lock(&self.inner).phase, SuspendPhase::Suspended)
    }

    /// 最小化または非表示を検知したときに呼ぶ。
    /// 通常状態（`Active`）から待機状態（`Pending`）へ遷移した場合のみ、
    /// 新しい世代番号とキャンセル通知受信端を返す。
    pub(crate) fn on_hidden_or_minimized(&self) -> Option<(u64, oneshot::Receiver<()>)> {
        let mut inner = lock(&self.inner);
        if !matches!(inner.phase, SuspendPhase::Active) {
            return None;
        }
        inner.generation = inner.generation.wrapping_add(1);
        let gen = inner.generation;
        let (tx, rx) = oneshot::channel();
        inner.phase = SuspendPhase::Pending {
            generation: gen,
            _cancel_tx: tx,
        };
        Some((gen, rx))
    }

    /// 60 秒タイマー満了時に呼ぶ。
    /// 除外条件に該当するときは `Active` へ戻し、`SkipExcluded` を返す。
    pub(crate) fn on_timer_fired(&self, generation: u64, excluded: bool) -> TimerDecision {
        let mut inner = lock(&self.inner);
        if !matches!(inner.phase, SuspendPhase::Pending { generation: g, .. } if g == generation) {
            return TimerDecision::Ignore;
        }
        if excluded {
            inner.phase = SuspendPhase::Active;
            return TimerDecision::SkipExcluded;
        }
        inner.phase = SuspendPhase::Suspending { generation };
        TimerDecision::ProceedTrySuspend
    }

    /// 指定世代が現在 `Suspending` フェーズのまま維持されているか確認する。
    /// UI スレッド上の `with_webview` 突入直後に世代レースを検出するために使う。
    #[cfg(any(windows, test))]
    pub(crate) fn is_suspending_generation(&self, generation: u64) -> bool {
        matches!(
            lock(&self.inner).phase,
            SuspendPhase::Suspending { generation: g } if g == generation
        )
    }

    /// `TrySuspend` の完了（または非対応・失敗）時に呼ぶ。
    pub(crate) fn on_try_suspend_completed(
        &self,
        generation: u64,
        succeeded: bool,
    ) -> SuspendCompleteAction {
        let mut inner = lock(&self.inner);
        match inner.phase {
            SuspendPhase::Suspending { generation: g } if g == generation => {
                if succeeded {
                    inner.phase = SuspendPhase::Suspended;
                    SuspendCompleteAction::EnteredSuspended
                } else {
                    inner.phase = SuspendPhase::Active;
                    SuspendCompleteAction::FailedOrUnsupported
                }
            }
            // 別世代がすでに Suspending / Suspended に入っているときは WebView2 へ触れない
            SuspendPhase::Suspending { .. } | SuspendPhase::Suspended => {
                SuspendCompleteAction::StaleSuperseded
            }
            SuspendPhase::Active | SuspendPhase::Pending { .. } => {
                if succeeded {
                    SuspendCompleteAction::StaleNeedResume
                } else {
                    SuspendCompleteAction::StaleNoop
                }
            }
        }
    }

    /// ウィンドウの復帰・再表示時に呼ぶ。
    /// 待機中タイマーのキャンセルチャネルを閉じて即座に終了させ、サスペンド済み（または試行中）なら
    /// dirty ドメインを取り出して返す。
    pub(crate) fn on_restored_or_shown(&self) -> RestoreAction {
        let mut inner = lock(&self.inner);
        match inner.phase {
            SuspendPhase::Active => RestoreAction::Noop,
            SuspendPhase::Pending { .. } => {
                inner.generation = inner.generation.wrapping_add(1);
                inner.phase = SuspendPhase::Active;
                RestoreAction::CancelledTimer
            }
            SuspendPhase::Suspending { .. } | SuspendPhase::Suspended => {
                inner.generation = inner.generation.wrapping_add(1);
                inner.phase = SuspendPhase::Active;
                let domains = DirtyDomain::collect_names(inner.dirty_bits);
                inner.dirty_bits = 0;
                RestoreAction::ResumeAndResync { domains }
            }
        }
    }

    /// サスペンド中フラグが立っていれば dirty flag のみを記録して `true`（emit 抑止）を返す。
    /// サスペンド中でなければ `false` を返し、呼び出し元は通常通り `app.emit` を実行する。
    pub(crate) fn record_dirty_if_suspended(&self, domain: DirtyDomain) -> bool {
        let mut inner = lock(&self.inner);
        if matches!(inner.phase, SuspendPhase::Suspended) {
            inner.dirty_bits |= domain.bit();
            true
        } else {
            false
        }
    }
}

/// サスペンド中なら dirty flag のみ記録して `true`（emit 抑止）を返す共有ヘルパ。
/// `WebviewSuspendState` が未登録のテスト環境等では常に `false` を返す。
pub(crate) fn suppress_emit_if_suspended(app: &tauri::AppHandle, domain: DirtyDomain) -> bool {
    app.try_state::<WebviewSuspendState>()
        .is_some_and(|state| state.record_dirty_if_suspended(domain))
}

/// 除外条件（アクティブな再生プレイヤー存在中、またはチャットポップアップ窓展開中）を
/// 上位層（`lib.rs`）から注入するためのフック。
pub(crate) type ExcludeCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// メインウィンドウの最小化・非表示・復帰を監視し、60 秒タイマーと
/// `TrySuspend` / `Resume` / `app://resync` を統括するコントローラ。
#[derive(Clone)]
pub(crate) struct WebviewSuspendController {
    state: WebviewSuspendState,
    exclude_check: ExcludeCheck,
    shutdown: ShutdownToken,
    delay: Duration,
}

impl WebviewSuspendController {
    pub(crate) fn new(
        state: WebviewSuspendState,
        exclude_check: ExcludeCheck,
        shutdown: ShutdownToken,
    ) -> Self {
        Self {
            state,
            exclude_check,
            shutdown,
            delay: SUSPEND_DELAY,
        }
    }

    /// ウィンドウイベントから現在の最小化・非表示状態を反映する。
    pub(crate) fn sync_window_visibility(&self, window: &tauri::WebviewWindow) {
        let minimized = window.is_minimized().unwrap_or(false);
        let visible = window.is_visible().unwrap_or(true);
        self.handle_hidden_state(window, minimized || !visible);
    }

    /// メインウィンドウの現在の最小化・非表示状態を再評価する。
    /// 除外条件（再生終了・チャットポップアップ閉鎖）の解消時にイベント駆動で呼ぶ。
    pub(crate) fn recheck_main_window(&self, app: &tauri::AppHandle) {
        if let Some(main_win) = app.get_webview_window("main") {
            self.sync_window_visibility(&main_win);
        }
    }

    /// バックグラウンド IPC（ブラウザ拡張・Single-Instance の `app://open_url`、または
    /// ライブ待機の自動再生開始等）が届いた際に、WebView2 がサスペンド中（または試行中）
    /// であれば即時 `Resume` と dirty 再同期を行い、OS 窓が依然最小化・非表示のままなら
    /// 60 秒待機タイマーを再設定する。
    pub(crate) fn wake_for_background_ipc(&self, app: &tauri::AppHandle) {
        let Some(main_win) = app.get_webview_window("main") else {
            return;
        };
        if let RestoreAction::ResumeAndResync { domains } = self.state.on_restored_or_shown() {
            invoke_resume(&main_win);
            if !domains.is_empty() {
                let payload = AppResyncPayload { domains };
                tracing::info!(
                    domains = ?payload.domains,
                    "バックグラウンド IPC 受信に伴う WebView2 復帰で app://resync を送出"
                );
                if let Err(e) = app.emit("app://resync", &payload) {
                    tracing::warn!(error = %e, "app://resync の送出に失敗");
                }
            } else {
                tracing::info!("バックグラウンド IPC 受信に伴い WebView2 を復帰");
            }
            // OS 窓が最小化・非表示のままなら 60 秒タイマーを再設定する
            // （プレイヤー起動時は 60 秒時点で除外条件により維持される）
            self.sync_window_visibility(&main_win);
        }
    }

    /// ウィンドウ破棄時に待機中タイマーを解除する。
    pub(crate) fn on_destroyed(&self) {
        let _ = self.state.on_restored_or_shown();
    }

    fn handle_hidden_state(&self, window: &tauri::WebviewWindow, hidden_or_minimized: bool) {
        if hidden_or_minimized {
            let Some((generation, cancel_rx)) = self.state.on_hidden_or_minimized() else {
                return;
            };
            let state = self.state.clone();
            let exclude_check = Arc::clone(&self.exclude_check);
            let mut shutdown = self.shutdown.clone();
            let window = window.clone();
            let delay = self.delay;
            tracing::debug!(
                generation,
                delay_secs = delay.as_secs(),
                "WebView2 TrySuspend 待機タイマー開始"
            );
            tauri::async_runtime::spawn(async move {
                let cancelled = tokio::select! {
                    _ = tokio::time::sleep(delay) => false,
                    _ = cancel_rx => true,
                    _ = shutdown.cancelled() => true,
                };
                if cancelled {
                    return;
                }
                // 待機満了時点で依然として最小化または非表示か再確認する
                let still_hidden =
                    window.is_minimized().unwrap_or(false) || !window.is_visible().unwrap_or(true);
                if !still_hidden {
                    let _ = state.on_restored_or_shown();
                    return;
                }
                let excluded = exclude_check();
                match state.on_timer_fired(generation, excluded) {
                    TimerDecision::Ignore => {}
                    TimerDecision::SkipExcluded => {
                        tracing::debug!(
                            generation,
                            "除外条件（再生中またはチャットポップアップ展開中）のため WebView2 TrySuspend をスキップ"
                        );
                    }
                    TimerDecision::ProceedTrySuspend => {
                        invoke_try_suspend(&window, state, generation, exclude_check);
                    }
                }
            });
        } else {
            match self.state.on_restored_or_shown() {
                RestoreAction::Noop => {}
                RestoreAction::CancelledTimer => {
                    tracing::debug!(
                        "ウィンドウ復帰により WebView2 TrySuspend 待機タイマーをリセット"
                    );
                }
                RestoreAction::ResumeAndResync { domains } => {
                    invoke_resume(window);
                    if !domains.is_empty() {
                        let payload = AppResyncPayload { domains };
                        tracing::info!(domains = ?payload.domains, "WebView2 復帰に伴い app://resync を送出");
                        if let Err(e) = window.app_handle().emit("app://resync", &payload) {
                            tracing::warn!(error = %e, "app://resync の送出に失敗");
                        }
                    } else {
                        tracing::info!("WebView2 復帰完了（dirty ドメインなし）");
                    }
                }
            }
        }
    }
}

/// Windows WebView2 の `ICoreWebView2_3::TrySuspend` を実行する。
/// `TrySuspend` は `IsVisible == FALSE` を要求するため、呼び出し前に `SetIsVisible(false)`
/// を設定し、失敗・非対応・復帰レース時は `SetIsVisible(true)`（および必要なら `Resume`）へ戻す。
/// メイン UI スレッドへ入った直後にも世代・可視状態・除外条件を再検証してスレッド間レースを防ぐ。
#[cfg(windows)]
fn invoke_try_suspend(
    window: &tauri::WebviewWindow,
    state: WebviewSuspendState,
    generation: u64,
    exclude_check: ExcludeCheck,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows_core::Interface;

    let state_for_err = state.clone();
    let window_for_check = window.clone();
    let res = window.with_webview(move |webview| {
        // UI スレッド到達前に復帰・世代更新・除外条件成立が起きていれば何もしない
        let still_hidden = window_for_check.is_minimized().unwrap_or(false)
            || !window_for_check.is_visible().unwrap_or(true);
        if !state.is_suspending_generation(generation) || !still_hidden || exclude_check() {
            tracing::debug!(
                generation,
                still_hidden,
                "UI スレッド到達時の再検証で条件不一致のため TrySuspend を中止"
            );
            let _ = state.on_try_suspend_completed(generation, false);
            return;
        }

        let controller = webview.controller();
        let core_webview = match unsafe { controller.CoreWebView2() } {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "CoreWebView2 取得に失敗したため TrySuspend をスキップ");
                let _ = state.on_try_suspend_completed(generation, false);
                return;
            }
        };
        let Ok(webview3) = core_webview.cast::<ICoreWebView2_3>() else {
            tracing::info!("ICoreWebView2_3 非対応環境のため TrySuspend をスキップ");
            let _ = state.on_try_suspend_completed(generation, false);
            return;
        };

        let mut visible_raw = windows_core::BOOL(1);
        let prev_visible = unsafe { controller.IsVisible(&mut visible_raw) }
            .map(|()| visible_raw.as_bool())
            .unwrap_or(true);
        if prev_visible {
            if let Err(e) = unsafe { controller.SetIsVisible(false) } {
                tracing::warn!(error = %e, "WebView2 SetIsVisible(false) に失敗したため TrySuspend をスキップ");
                let _ = state.on_try_suspend_completed(generation, false);
                return;
            }
        }

        let state_cb = state.clone();
        let controller_cb = controller.clone();
        let webview3_cb = webview3.clone();
        let handler = TrySuspendCompletedHandler::create(Box::new(move |hr, is_successful| {
            let ok = hr.is_ok() && is_successful;
            match state_cb.on_try_suspend_completed(generation, ok) {
                SuspendCompleteAction::EnteredSuspended => {
                    tracing::info!(generation, "WebView2 TrySuspend が完了しました");
                }
                SuspendCompleteAction::FailedOrUnsupported => {
                    tracing::debug!(
                        generation,
                        ?hr,
                        ok,
                        "WebView2 TrySuspend が未適用または失敗のためスキップ"
                    );
                    if prev_visible {
                        let _ = unsafe { controller_cb.SetIsVisible(true) };
                    }
                }
                SuspendCompleteAction::StaleNeedResume => {
                    tracing::info!(
                        generation,
                        "TrySuspend 完了前にウィンドウが復帰したため即座に Resume を実行"
                    );
                    let _ = unsafe { controller_cb.SetIsVisible(true) };
                    let _ = unsafe { webview3_cb.Resume() };
                }
                SuspendCompleteAction::StaleNoop => {
                    if prev_visible {
                        let _ = unsafe { controller_cb.SetIsVisible(true) };
                    }
                }
                SuspendCompleteAction::StaleSuperseded => {
                    tracing::debug!(
                        generation,
                        "旧世代 TrySuspend コールバック到着時に新世代が稼働中のため無視"
                    );
                }
            }
            Ok(())
        }));

        if let Err(e) = unsafe { webview3.TrySuspend(&handler) } {
            tracing::warn!(error = %e, "WebView2 TrySuspend 呼び出しに失敗したためスキップ");
            if prev_visible {
                let _ = unsafe { controller.SetIsVisible(true) };
            }
            let _ = state.on_try_suspend_completed(generation, false);
        }
    });

    if let Err(e) = res {
        tracing::warn!(error = %e, "with_webview 実行に失敗したため TrySuspend をスキップ");
        let _ = state_for_err.on_try_suspend_completed(generation, false);
    }
}

/// 非 Windows 環境（Linux WebKitGTK 等）では強制プロセス停止やワーキングセット縮小を行わずスキップする。
#[cfg(not(windows))]
fn invoke_try_suspend(
    _window: &tauri::WebviewWindow,
    state: WebviewSuspendState,
    generation: u64,
    _exclude_check: ExcludeCheck,
) {
    tracing::debug!(generation, "TrySuspend 非対応 OS のためスキップ");
    let _ = state.on_try_suspend_completed(generation, false);
}

/// Windows WebView2 の可視状態復元と `ICoreWebView2_3::Resume` を実行する。
#[cfg(windows)]
fn invoke_resume(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use windows_core::Interface;

    let res = window.with_webview(|webview| {
        let controller = webview.controller();
        if let Err(e) = unsafe { controller.SetIsVisible(true) } {
            tracing::warn!(error = %e, "WebView2 SetIsVisible(true) に失敗");
        }
        if let Ok(core) = unsafe { controller.CoreWebView2() } {
            if let Ok(webview3) = core.cast::<ICoreWebView2_3>() {
                if let Err(e) = unsafe { webview3.Resume() } {
                    tracing::warn!(error = %e, "WebView2 Resume に失敗");
                }
            }
        }
    });
    if let Err(e) = res {
        tracing::warn!(error = %e, "復帰時の with_webview 実行に失敗");
    }
}

#[cfg(not(windows))]
fn invoke_resume(_window: &tauri::WebviewWindow) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// P3C-01: サスペンド中のみ `record_dirty_if_suspended` が emit を抑止して dirty flag を記録し、
    /// 復帰時に重複のないドメイン配列（`feed`, `live`, `player` 順）を返してクリアする。
    #[test]
    fn p3c_01_dirty_flags_recorded_only_while_suspended_and_drained_on_restore() {
        let state = WebviewSuspendState::new();

        // 通常状態では抑止しない
        assert!(!state.record_dirty_if_suspended(DirtyDomain::Feed));
        assert!(!state.is_suspended());

        // 最小化 → 60 秒経過 → TrySuspend 完了でサスペンドへ
        let (gen, _cancel_rx) = state
            .on_hidden_or_minimized()
            .expect("初回は世代が発行される");
        assert!(
            state.on_hidden_or_minimized().is_none(),
            "重複呼び出しは新規タイマーを作らない"
        );
        // 待機中（Pending）はまだ抑止しない
        assert!(!state.record_dirty_if_suspended(DirtyDomain::Live));

        assert_eq!(
            state.on_timer_fired(gen, false),
            TimerDecision::ProceedTrySuspend
        );
        // Suspending 中も完了前なので抑止しない
        assert!(!state.record_dirty_if_suspended(DirtyDomain::Player));

        assert_eq!(
            state.on_try_suspend_completed(gen, true),
            SuspendCompleteAction::EnteredSuspended
        );
        assert!(state.is_suspended());

        // サスペンド中は抑止し、同一ドメインの重複は 1 件へ畳まれる
        assert!(state.record_dirty_if_suspended(DirtyDomain::Player));
        assert!(state.record_dirty_if_suspended(DirtyDomain::Feed));
        assert!(state.record_dirty_if_suspended(DirtyDomain::Player));
        assert!(state.record_dirty_if_suspended(DirtyDomain::Live));

        // 復帰時に dirty ドメインを取り出し、通常状態へ戻る
        assert_eq!(
            state.on_restored_or_shown(),
            RestoreAction::ResumeAndResync {
                domains: vec!["feed", "live", "player"],
            }
        );
        assert!(!state.is_suspended());
        // 再復帰は Noop、dirty もクリア済み
        assert_eq!(state.on_restored_or_shown(), RestoreAction::Noop);
        assert!(!state.record_dirty_if_suspended(DirtyDomain::Feed));
    }

    /// P3C-02: 除外条件（アクティブな再生プレイヤーまたはチャットポップアップ展開中）が真のときは
    /// タイマー満了時にサスペンドへ移行せずスキップする。
    #[test]
    fn p3c_02_excluded_condition_skips_suspend() {
        let state = WebviewSuspendState::new();
        let (gen, _rx1) = state.on_hidden_or_minimized().unwrap();

        assert_eq!(state.on_timer_fired(gen, true), TimerDecision::SkipExcluded);
        assert!(!state.is_suspended());
        assert!(!state.record_dirty_if_suspended(DirtyDomain::Feed));
        // 除外スキップ後は Active へ戻っているため、次回最小化で再びタイマー開始できる
        let (gen2, _rx2) = state
            .on_hidden_or_minimized()
            .expect("スキップ後は再待機可能");
        assert_ne!(gen, gen2);
    }

    /// P3C-03: 60 秒待機中の復帰ではタイマーをリセットし、古い世代のタイマー満了は無視される。
    #[test]
    fn p3c_03_restore_during_pending_resets_timer_and_invalidates_old_generation() {
        let state = WebviewSuspendState::new();
        let (gen1, mut rx1) = state.on_hidden_or_minimized().unwrap();

        // 待機中に復帰するとキャンセルチャネルが即座に閉じられる
        assert_eq!(state.on_restored_or_shown(), RestoreAction::CancelledTimer);
        assert!(matches!(
            rx1.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        // 古い世代のタイマーが遅れて発火しても無視される
        assert_eq!(state.on_timer_fired(gen1, false), TimerDecision::Ignore);
        assert!(!state.is_suspended());

        // 再度最小化すると新しい世代が発行され、古い世代は引き続き無効
        let (gen2, _rx2) = state.on_hidden_or_minimized().unwrap();
        assert_ne!(gen1, gen2);
        assert_eq!(state.on_timer_fired(gen1, false), TimerDecision::Ignore);
        assert_eq!(
            state.on_timer_fired(gen2, false),
            TimerDecision::ProceedTrySuspend
        );
    }

    /// P3C-04: `TrySuspend` 非対応・失敗時はサスペンド状態に入らず、完了前の復帰レースでは
    /// `StaleNeedResume` を返して安全に復帰できる。
    #[test]
    fn p3c_04_unsupported_skips_and_stale_completion_requests_resume() {
        let state = WebviewSuspendState::new();

        // ケース 1: 非対応・失敗時は Active へ戻る
        let (gen1, _rx1) = state.on_hidden_or_minimized().unwrap();
        assert_eq!(
            state.on_timer_fired(gen1, false),
            TimerDecision::ProceedTrySuspend
        );
        assert_eq!(
            state.on_try_suspend_completed(gen1, false),
            SuspendCompleteAction::FailedOrUnsupported
        );
        assert!(!state.is_suspended());

        // ケース 2: TrySuspend 実行中にウィンドウが復帰し、その後に成功コールバックが遅れて到着
        let (gen2, _rx2) = state.on_hidden_or_minimized().unwrap();
        assert_eq!(
            state.on_timer_fired(gen2, false),
            TimerDecision::ProceedTrySuspend
        );
        assert_eq!(
            state.on_restored_or_shown(),
            RestoreAction::ResumeAndResync { domains: vec![] }
        );
        assert_eq!(
            state.on_try_suspend_completed(gen2, true),
            SuspendCompleteAction::StaleNeedResume
        );
        assert!(!state.is_suspended());
    }

    /// P3C-05: 旧世代の `TrySuspend` コールバックが遅れて到着した時点で別世代が `Suspending`
    /// または `Suspended` に入っている場合は `StaleSuperseded` を返し、新世代の状態を破壊しない。
    /// また `is_suspending_generation` は現在 `Suspending` 中の世代にのみ真を返す。
    #[test]
    fn p3c_05_stale_callback_does_not_clobber_newer_generation() {
        let state = WebviewSuspendState::new();

        // 世代 1 が Suspending に入り、UI スレッド到達前に復帰
        let (gen1, _rx1) = state.on_hidden_or_minimized().unwrap();
        assert_eq!(
            state.on_timer_fired(gen1, false),
            TimerDecision::ProceedTrySuspend
        );
        assert!(state.is_suspending_generation(gen1));
        assert_eq!(
            state.on_restored_or_shown(),
            RestoreAction::ResumeAndResync { domains: vec![] }
        );
        assert!(!state.is_suspending_generation(gen1));

        // 世代 2 が新たに Suspending へ入る
        let (gen2, _rx2) = state.on_hidden_or_minimized().unwrap();
        assert_eq!(
            state.on_timer_fired(gen2, false),
            TimerDecision::ProceedTrySuspend
        );
        assert!(state.is_suspending_generation(gen2));
        assert!(!state.is_suspending_generation(gen1));

        // 世代 1 の遅延コールバックが到着しても新世代（Suspending）を壊さない
        assert_eq!(
            state.on_try_suspend_completed(gen1, true),
            SuspendCompleteAction::StaleSuperseded
        );
        assert_eq!(
            state.on_try_suspend_completed(gen1, false),
            SuspendCompleteAction::StaleSuperseded
        );
        assert!(state.is_suspending_generation(gen2));

        // 世代 2 が Suspended に移行した後に世代 1 が到着しても StaleSuperseded
        assert_eq!(
            state.on_try_suspend_completed(gen2, true),
            SuspendCompleteAction::EnteredSuspended
        );
        assert!(state.is_suspended());
        assert_eq!(
            state.on_try_suspend_completed(gen1, true),
            SuspendCompleteAction::StaleSuperseded
        );
        assert!(state.is_suspended());
    }
}
