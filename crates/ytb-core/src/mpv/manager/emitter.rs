//! 状態サンプリング送出・履歴の定期保存・IPC 無応答ウォッチドッグ（`spawn_emitter`）。

use super::super::player::{EndedSignal, MpvPlayer, LOADING_GRACE, MAX_RESTARTS, RECOVERY_WINDOW};
use super::super::{close_instance_on_end, close_on_eof_enabled, SETTING_PLAYER_CLOSE_ON_EOF};
use super::{PlayerEntry, PlayerManager};
use crate::db::Db;
use crate::model::{PlayerEnded, PlayerState};
use crate::ports::{emit_event, AppEvent};
use crate::util::lock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// `player://state` の送出間隔（設計書 §3.2 の 200〜500ms の中を取る）。
const EMIT_INTERVAL: Duration = Duration::from_millis(300);
/// 再生位置を `watch_history` へ永続化する間隔。
pub(super) const PERSIST_INTERVAL: Duration = Duration::from_secs(5);
/// IPC 無応答ウォッチドッグの再生中生存確認間隔（仕様決定 BE）。
/// この間隔より新しい IPC 受信がある間は ping を省略する。
pub(super) const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);
/// IPC 無応答ウォッチドッグの一時停止中生存確認間隔（CORE-OPT-15 Option A・仕様決定 BE 追補）。
/// 一時停止中は 60 秒へ伸長し、再開時は即座に 15 秒へ復帰する。
pub(super) const WATCHDOG_PAUSED_INTERVAL: Duration = Duration::from_secs(60);

pub(super) fn watchdog_interval_for(paused_mode: bool) -> Duration {
    if paused_mode {
        WATCHDOG_PAUSED_INTERVAL
    } else {
        WATCHDOG_INTERVAL
    }
}
/// ping 応答タイムアウトの連続回数で無応答と判定する閾値（仕様決定 BE）。
const WATCHDOG_PING_LIMIT: u32 = 3;

impl PlayerManager {
    /// 状態のサンプリング送出と履歴の定期保存。
    /// 終了通知を受けたら最終保存・UI への ended 送出をして、エントリを外して mpv を止める。
    /// 終端で mpv プロセスを残さないのは、UI がカードを外した後もプロセスが浮遊するのを防ぐため。
    /// あわせて IPC 無応答ウォッチドッグ（仕様決定 BE）を載せ、検知時は同一
    /// インスタンス内で mpv を再起動する（上限超過時は reason=error の終端経路へ切替）。
    pub(super) fn spawn_emitter(
        &self,
        player: Arc<MpvPlayer>,
        mut ended_rx: broadcast::Receiver<EndedSignal>,
        start_rx: oneshot::Receiver<()>,
    ) -> JoinHandle<()> {
        let events = Arc::clone(&self.events);
        let db = self.db.clone();
        let http = self.http.clone();
        let players = Arc::clone(&self.players);
        let players_changed = Arc::clone(&self.players_changed);
        let on_video_end = Arc::clone(&self.on_video_end);
        let on_video_start = Arc::clone(&self.on_video_start);
        let state_dirty = player.state_dirty();
        tokio::spawn(async move {
            let mut start_rx = Some(start_rx);
            let mut ticker = tokio::time::interval(EMIT_INTERVAL);
            let mut watchdog_paused = false;
            let mut watchdog = tokio::time::interval(WATCHDOG_INTERVAL);
            let mut ping_fails: u32 = 0;
            let mut emitter_state = EmitterState::new(Instant::now());
            enum EmitterWake {
                Tick,
                Dirty,
                Watchdog,
                Ended(Result<EndedSignal, broadcast::error::RecvError>),
            }
            loop {
                if watchdog_paused != emitter_state.paused_mode {
                    watchdog_paused = emitter_state.paused_mode;
                    let interval = watchdog_interval_for(watchdog_paused);
                    watchdog = tokio::time::interval_at(Instant::now() + interval, interval);
                }
                let wake = if emitter_state.paused_mode {
                    let dirty = state_dirty.notified();
                    tokio::pin!(dirty);
                    dirty.as_mut().enable();

                    if emitter_state.needs_snapshot_on_paused_check(player.state_gen()) {
                        let (snap, snap_gen) = player.snapshot_with_gen();
                        let (emit, persist, resumed) =
                            emitter_state.on_paused_check(&snap, snap_gen, Instant::now());
                        if emit {
                            let ev = Arc::new(AppEvent::PlayerState(snap));
                            events.emit(Arc::clone(&ev));
                            if persist {
                                if let AppEvent::PlayerState(ref s) = *ev {
                                    persist_snapshot_async(&db, s, player.terminal_completed())
                                        .await;
                                }
                            }
                        } else if persist {
                            persist_snapshot_async(&db, &snap, player.terminal_completed()).await;
                        }
                        if resumed {
                            ticker.reset();
                            continue;
                        }
                    }

                    tokio::select! {
                        _ = &mut dirty => EmitterWake::Dirty,
                        _ = watchdog.tick() => EmitterWake::Watchdog,
                        signal = ended_rx.recv() => EmitterWake::Ended(signal),
                    }
                } else {
                    tokio::select! {
                        _ = ticker.tick() => EmitterWake::Tick,
                        _ = watchdog.tick() => EmitterWake::Watchdog,
                        signal = ended_rx.recv() => EmitterWake::Ended(signal),
                    }
                };
                match wake {
                    EmitterWake::Tick => {
                        crate::util::perf::log_wakeup("spawn_emitter");
                        let now = Instant::now();
                        if emitter_state.needs_snapshot_on_active_tick(player.state_gen(), now) {
                            let (snap, snap_gen) = player.snapshot_with_gen();
                            let (emit, persist) =
                                emitter_state.on_active_tick(&snap, snap_gen, now);
                            if emit {
                                let ev = Arc::new(AppEvent::PlayerState(snap));
                                events.emit(Arc::clone(&ev));
                                if persist {
                                    if let AppEvent::PlayerState(ref s) = *ev {
                                        persist_snapshot_async(&db, s, player.terminal_completed())
                                            .await;
                                    }
                                }
                            } else if persist {
                                persist_snapshot_async(&db, &snap, player.terminal_completed())
                                    .await;
                            }
                        }
                    }
                    EmitterWake::Dirty => {
                        crate::util::perf::log_wakeup("spawn_emitter");
                        // 次周回先頭の on_paused_check で即時 1 回送出・必要時保存して再び待機する
                    }
                    EmitterWake::Watchdog => {
                        crate::util::perf::log_wakeup("spawn_emitter_watchdog");
                        // IPC 無応答の検知（仕様決定 BE）。loadfile 処理中は
                        // オープン完了まで猶予し、猶予超過は wedge として扱う。
                        // 直近に IPC 受信がある間は ping を省略する
                        let current_watchdog_interval =
                            watchdog_interval_for(emitter_state.paused_mode);
                        let wedged = match player.loading_age() {
                            Some(age) => age > LOADING_GRACE,
                            None => {
                                if player.ipc_idle().await < current_watchdog_interval {
                                    ping_fails = 0;
                                    false
                                } else {
                                    match player.ping().await {
                                        Ok(()) => {
                                            ping_fails = 0;
                                            false
                                        }
                                        Err(_) => {
                                            ping_fails += 1;
                                            ping_fails >= WATCHDOG_PING_LIMIT
                                        }
                                    }
                                }
                            }
                        };
                        if !wedged {
                            continue;
                        }
                        tracing::warn!(
                            instance_id = player.instance_id(),
                            ping_fails,
                            "mpv が IPC 無応答と判定された"
                        );
                        // 回復済み（file-loaded 後 30 秒稼働）なら連続カウントを
                        // リセットしてから試行番号を採る
                        if player.healthy_for(RECOVERY_WINDOW) {
                            player.reset_restarts();
                        }
                        let attempt = player.bump_restarts();
                        let mut give_up = attempt > MAX_RESTARTS;
                        if !give_up {
                            let video_id = player.video_id();
                            emit_event(
                                events.as_ref(),
                                AppEvent::PlayerRestarted {
                                    instance_id: player.instance_id(),
                                    video_id: video_id.clone(),
                                    attempt: Some(attempt),
                                },
                            );
                            match player.respawn().await {
                                Ok(()) => {
                                    ping_fails = 0;
                                    Self::spawn_sponsor_fetch(&db, &http, player.clone(), video_id);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        instance_id = player.instance_id(),
                                        error = %e,
                                        "mpv の自動再起動に失敗"
                                    );
                                    give_up = true;
                                }
                            }
                        }
                        if give_up {
                            // 再起動上限の超過・再起動自体の失敗は、通常の終端
                            // reason=error 経路へ切り替えて失敗を通知する。
                            // 先にポンプとプロセスを潰してから終端を注入し、
                            // 後続の Disconnected が先着して reason が
                            // process_exit へ化けるのを防ぐ。ワーカー終了済みのため
                            // 連続再生は抑止する。
                            player.abort_pump().await;
                            player.kill_child().await;
                            player.end_terminal_only("error");
                        }
                    }
                    EmitterWake::Ended(signal) => {
                        let signal = signal.unwrap_or_else(|_| EndedSignal::plain("unknown"));
                        let reason = signal.reason;
                        let kept_open = signal.kept_open;
                        let allow_continue = signal.allow_continue;
                        let error_kind = signal.error_kind;
                        let error_detail = signal.error_detail;
                        // close_on_eof=off で残されたインスタンスの後続終端
                        // （窓の手動終了等）でも履歴の completed を維持する
                        // （FR-43、仕様決定 BS）
                        let snap_for_end = player.snapshot();
                        let completed = if crate::mpv::is_twitch_live_media(
                            &snap_for_end.video_id,
                            snap_for_end.is_live,
                        ) {
                            false
                        } else {
                            reason == "eof" || player.terminal_completed()
                        };
                        persist_now(&db, &player, completed).await;
                        let ended_video = player.video_id();
                        // 連続再生: 武装した次項目があれば同一 mpv で先頭から読み込む
                        // （FR-10、仕様決定 S。途中失敗の終端でも次へ進む暫定仕様）。
                        // ワーカー終了・IPC 切断済みの終端や非継続理由では次項目を消費しない。
                        // ロードに失敗した場合は通常どおり終端処理へ進む。
                        let ipc_disconnected = player.is_ipc_disconnected().await;
                        let mut continued = false;
                        let mut continued_video_id: Option<String> = None;
                        let mut continued_uid: Option<i64> = None;
                        if allow_continue && !ipc_disconnected {
                            if let Some(next) = player.take_next_for_end(&reason, &ended_video) {
                                let next_id = next.video_id.clone();
                                match player
                                    .continue_video(&next_id, 0.0, &reason, kept_open)
                                    .await
                                {
                                    Ok(()) => {
                                        continued = true;
                                        continued_video_id = Some(next_id.clone());
                                        continued_uid = Some(next.uid);
                                        players_changed.notify_waiters();
                                        {
                                            let db = db.clone();
                                            let vid = next_id.clone();
                                            let _ = tokio::task::spawn_blocking(move || {
                                                if let Err(e) = db.history_upsert(&vid) {
                                                    tracing::warn!(video_id = %vid, error = %e, "履歴行の作成に失敗");
                                                }
                                            })
                                            .await;
                                        }
                                        if let Some(rx) = start_rx.take() {
                                            let _ = rx.await;
                                        }
                                        (on_video_start)(&next_id);
                                        Self::spawn_sponsor_fetch(
                                            &db,
                                            &http,
                                            player.clone(),
                                            next_id,
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!(video_id = %next_id, error = %e, "連続再生の次項目ロードに失敗");
                                    }
                                }
                            }
                        }
                        // 終端時点の設定値で自動クローズを判定する（FR-43、
                        // 仕様決定 BS）。非継続の eof 終端だけが設定に従い、
                        // off（既定）ではインスタンスとカードを残す。
                        // ただし消費時点（または継続失敗後）に IPC が切断済みなら、
                        // 閉じたウィンドウの残留とウォッチドッグ誤再起動を防ぐため強制クローズする。
                        let ipc_disconnected_after = if ipc_disconnected || continued {
                            ipc_disconnected
                        } else {
                            player.is_ipc_disconnected().await
                        };
                        let close_on_eof = close_on_eof_enabled(
                            db.setting_get(SETTING_PLAYER_CLOSE_ON_EOF).ok().flatten(),
                        );
                        let close_instance = ipc_disconnected_after
                            || close_instance_on_end(&reason, continued, close_on_eof);
                        let payload = PlayerEnded {
                            instance_id: player.instance_id(),
                            video_id: ended_video.clone(),
                            reason,
                            continued,
                            continued_video_id: continued_video_id.clone(),
                            continued_uid,
                            armed_seq: player.armed_seq(),
                            closed: close_instance,
                            error_kind,
                            error_detail,
                        };
                        emit_event(events.as_ref(), AppEvent::PlayerEnded(payload));
                        if !close_instance {
                            // 継続再生、または close_on_eof=off の eof 終端で
                            // インスタンスを残す。残す eof 経路では終端理由を
                            // 解除し、後続の終端（窓の手動終了やシーク巻き戻し
                            // 後の再 eof）を受理できるようにする
                            if !continued {
                                player.rearm_after_eof();
                            } else if continued_video_id.as_deref() != Some(ended_video.as_str()) {
                                if let Some(rx) = start_rx.take() {
                                    let _ = rx.await;
                                }
                                let has_other = has_other_player_for_video(
                                    &lock(&players),
                                    &ended_video,
                                    Some(player.instance_id()),
                                );
                                (on_video_end)(&ended_video, false, true, has_other);
                            }
                            continue;
                        }
                        // 管理表から外し、ポンプを止めて mpv を終了させる。
                        // close() との競合は先に外した側が掃除を担い、後着側は冪等に成功する。
                        let (removed, has_other) = {
                            let mut g = lock(&players);
                            let removed = g.remove(&player.instance_id()).map(|entry| {
                                drop(entry.emitter);
                            });
                            let has_other = has_other_player_for_video(&g, &ended_video, None);
                            (removed.is_some(), has_other)
                        };
                        if removed {
                            players_changed.notify_waiters();
                        }
                        if let Some(rx) = start_rx.take() {
                            let _ = rx.await;
                        }
                        (on_video_end)(&ended_video, true, false, has_other);
                        player.abort_pump().await;
                        player.shutdown().await;
                        break;
                    }
                }
            }
        })
    }
}

/// `spawn_emitter` の再生中 / 一時停止中モード遷移と送出・保存判定（Phase 2A / CORE-OPT-16）。
///
/// `MpvPlayer.state` の単調増加世代 `state_gen` を比較することで、未変更ティックの
/// `PlayerState` 複製と全フィールド比較を省きつつ 5 秒定期保存と一時停止時即フラッシュを維持する。
pub(super) struct EmitterState {
    last_sent_gen: Option<u64>,
    last_sent_position: Option<(String, f64)>,
    last_persist: Instant,
    pub(super) paused_mode: bool,
}

impl EmitterState {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            last_sent_gen: None,
            last_sent_position: None,
            last_persist: now,
            paused_mode: false,
        }
    }

    /// 再生中 300ms ティック時に `PlayerState` スナップショット取得が必要か判定する。
    pub(super) fn needs_snapshot_on_active_tick(&self, state_gen: u64, now: Instant) -> bool {
        self.last_sent_gen != Some(state_gen)
            || now.duration_since(self.last_persist) >= PERSIST_INTERVAL
    }

    /// 一時停止中の起床確認時に `PlayerState` スナップショット取得が必要か判定する。
    pub(super) fn needs_snapshot_on_paused_check(&self, state_gen: u64) -> bool {
        self.last_sent_gen != Some(state_gen)
    }

    /// 再生中 300ms ティック時の判定。`(emit, persist)` を返す。
    /// `pause == false` から `pause == true` へ遷移した直後は未保存位置を 1 回フラッシュし、
    /// 次周回から一時停止モード（300ms タイマー停止）へ入る。
    pub(super) fn on_active_tick(
        &mut self,
        snap: &PlayerState,
        state_gen: u64,
        now: Instant,
    ) -> (bool, bool) {
        let emit = self.last_sent_gen != Some(state_gen);
        let mut persist = false;
        if snap.pause {
            persist = true;
            self.last_persist = now;
            self.paused_mode = true;
        } else if now.duration_since(self.last_persist) >= PERSIST_INTERVAL {
            persist = true;
            self.last_persist = now;
        }
        if emit {
            self.last_sent_gen = Some(state_gen);
            self.last_sent_position = Some((snap.video_id.clone(), snap.position));
        }
        (emit, persist)
    }

    /// 一時停止中の `state_dirty` 起床時（または入室直後）の判定。
    /// `(emit, persist, resumed)` を返す。位置変化があるときのみ永続化する。
    pub(super) fn on_paused_check(
        &mut self,
        snap: &PlayerState,
        state_gen: u64,
        now: Instant,
    ) -> (bool, bool, bool) {
        let position_changed =
            self.last_sent_position
                .as_ref()
                .is_none_or(|(prev_vid, prev_pos)| {
                    (*prev_pos - snap.position).abs() > f64::EPSILON || prev_vid != &snap.video_id
                });
        let emit = self.last_sent_gen != Some(state_gen);
        let persist = emit && position_changed;
        if persist {
            self.last_persist = now;
        }
        if emit {
            self.last_sent_gen = Some(state_gen);
            self.last_sent_position = Some((snap.video_id.clone(), snap.position));
        }
        let resumed = !snap.pause;
        if resumed {
            self.paused_mode = false;
        }
        (emit, persist, resumed)
    }
}

pub(super) async fn persist_now(db: &Db, player: &MpvPlayer, completed: bool) {
    let snap = player.snapshot();
    persist_snapshot_async(db, &snap, completed).await;
}

/// 既存スナップショットから履歴保存に必要なスカラーのみを抽出し、
/// `spawn_blocking(...).await` で直列保存する（完了フラグ・最終位置の巻き戻り防止）。
pub(super) async fn persist_snapshot_async(db: &Db, snap: &PlayerState, completed: bool) {
    let db = db.clone();
    let video_id = snap.video_id.clone();
    // mpv はタイトル未取得時に URL 片（`watch?v=...` や `https://...`）を
    // media-title に置く。その値を履歴へ書くとライブラリ表示が壊れるため、
    // URL 形式のタイトルは空として保存しない（行は既存タイトルを維持する）。
    let sanitized_title = sanitize_media_title(&snap.media_title).to_string();
    let is_twitch_live = crate::mpv::is_twitch_live_media(&snap.video_id, snap.is_live);
    let position = if is_twitch_live { 0.0 } else { snap.position };
    let duration = if is_twitch_live {
        None
    } else {
        (snap.duration > 0.0).then_some(snap.duration as i64)
    };
    let completed = if is_twitch_live { false } else { completed };
    let _ = tokio::task::spawn_blocking(move || {
        persist_history_scalars(
            &db,
            &video_id,
            &sanitized_title,
            position,
            duration,
            completed,
        );
    })
    .await;
}

fn persist_history_scalars(
    db: &Db,
    video_id: &str,
    sanitized_title: &str,
    position: f64,
    duration: Option<i64>,
    completed: bool,
) {
    if let Err(e) =
        db.history_update_progress(video_id, sanitized_title, position, duration, completed)
    {
        tracing::warn!(video_id = %video_id, error = %e, "履歴の保存に失敗");
    }
}

#[cfg(test)]
pub(super) fn persist_snapshot(db: &Db, snap: &PlayerState, completed: bool) {
    let title = sanitize_media_title(&snap.media_title);
    let is_twitch_live = crate::mpv::is_twitch_live_media(&snap.video_id, snap.is_live);
    let position = if is_twitch_live { 0.0 } else { snap.position };
    let duration = if is_twitch_live {
        None
    } else {
        (snap.duration > 0.0).then_some(snap.duration as i64)
    };
    let completed = if is_twitch_live { false } else { completed };
    persist_history_scalars(db, &snap.video_id, title, position, duration, completed);
}

/// 履歴保存用に media-title を検証する。URL 形式の値はタイトル未取得の
/// フォールバックなので空文字へ潰す。
fn sanitize_media_title(title: &str) -> &str {
    let t = title.trim();
    if t.starts_with("watch?") || t.starts_with("http://") || t.starts_with("https://") {
        ""
    } else {
        t
    }
}

/// 稼働中のエントリ列に条件を満たす別インスタンスが残っているか判定する。
/// `exclude_instance` を指定すると、遷移直前や切替元の自インスタンスを除外できる。
pub(super) fn has_other_video_by<T>(
    entries: impl IntoIterator<Item = (u32, T)>,
    exclude_instance: Option<u32>,
    mut matches: impl FnMut(T) -> bool,
) -> bool {
    entries
        .into_iter()
        .any(|(id, item)| exclude_instance != Some(id) && matches(item))
}

/// 稼働中のプレイヤー群に同一動画を再生中の別インスタンスが残っているか判定する。
/// 遷移元自身を除外する場合は `exclude_instance` にそのインスタンス ID を渡す。
pub(super) fn has_other_player_for_video(
    players: &HashMap<u32, PlayerEntry>,
    video_id: &str,
    exclude_instance: Option<u32>,
) -> bool {
    has_other_video_by(
        players.iter().map(|(&id, entry)| (id, &entry.player)),
        exclude_instance,
        |player| player.is_playing_video(video_id),
    )
}
