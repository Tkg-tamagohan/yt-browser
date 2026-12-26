//! 動画ごとのチャットポーリング。利用者（consumer）管理と、
//! ライブ/リプレイの取得ループを `ChatPoller` にまとめる。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::db::Db;
use crate::filter::NgMatcher;
use crate::innertube::InnerTube;
use crate::model::{ChatEvent, ChatKind, ChatReset, ChatStatus};
use crate::mpv::PlayerManager;
use crate::ports::{emit_event, AppEvent, EventSink, PopupWindowPort};
use crate::util::lock;

use super::normalize::{commit_pending, filter_and_dedup_events, normalize_all};

/// 連続失敗がこの回数を超えたら `chat://status` に warn を出す。
const WARN_AFTER_FAILURES: u32 = 2;
/// ポーリング間隔の最小値（応答の timeoutMs が 0/欠落でも過剰に回さない）。
const MIN_POLL_MS: u64 = 300;
/// リプレイの送出ティック（再生位置との照合周期）。
const REPLAY_TICK_MS: u64 = 250;
/// リプレイの先読み幅（再生位置 + この先までバッファする）。
const REPLAY_LOOKAHEAD_MS: i64 = 120_000;
/// 1 ティックに流すメッセージの上限（通常再生の追従分には十分な幅）。
const REPLAY_BATCH_MAX: usize = 200;
/// 前方シーク等で一気に追い越したとき、近接時点の末尾だけ流す件数。
const REPLAY_FLUSH_TAIL: usize = 50;
/// 再生位置がこの幅より戻ったらシークとみなし再アンカーする。
const REPLAY_SEEK_BACK_MS: i64 = 2_000;
/// リプレイ取得の連続失敗上限。リプレイ未処理・無効な継続など
/// 恒久的な失敗で無限にポーリングしないための上限。
const REPLAY_MAX_FAILURES: u32 = 8;
/// リプレイの送出済み保持数（後方シークの巻き戻し窓）。超過分は
/// 古い順に捨て、長時間配信で items が肥大しないようにする。
/// 捨てた区間への後方シークではその区間のチャットは再送されない
/// （設計書 §6.2 の制約として明記）
const REPLAY_REWIND_KEEP: usize = 1_000;
/// リプレイの未送出先読み保持数。高頻度チャットでは LOOKAHEAD 窓だけでは
/// 収まらないため、超過時は送出が進むまで追加取得を休止する上限
const REPLAY_BUF_MAX: usize = 2_000;

/// ライブ配信の継続トークン応答からチャット終了かを判定する（FR-93、仕様決定 DV）。
/// ライブ継続（`ContinuationKind::Live`）のときだけ継続し、継続トークン欠落
/// またはリプレイ継続への切替（配信終了直後）は終了とみなす。
pub(crate) fn is_live_continuation_ended(next: Option<crate::innertube::ContinuationKind>) -> bool {
    !matches!(next, Some(crate::innertube::ContinuationKind::Live))
}

struct SessionEntry {
    gen: u64,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct PollerState {
    next_gen: u64,
    /// video_id -> 実行中タスクの世代・JoinHandle（停止は `abort()`）。
    sessions: HashMap<String, SessionEntry>,
    /// video_id -> チャット表示の利用者キー集合。埋め込みパネルと
    /// ポップアップ窓を同一動画の利用者として数え、空になった時点で
    /// ポーラーを止める（FR-27、仕様決定 AT。別ウィンドウの利用者は
    /// メイン窓のフロントが数えられないためバックエンドで参照保持する）。
    consumers: HashMap<String, HashSet<String>>,
}

/// `run` の終了・エラー・abort を問わず、自世代と一致する場合のみ `sessions` から外す Drop ガード。
struct SessionDropGuard {
    poller: Arc<ChatPoller>,
    video_id: String,
    gen: u64,
}

impl Drop for SessionDropGuard {
    fn drop(&mut self) {
        let mut st = lock(&self.poller.state);
        if st
            .sessions
            .get(&self.video_id)
            .is_some_and(|entry| entry.gen == self.gen)
        {
            st.sessions.remove(&self.video_id);
        }
    }
}

/// 動画ごとのチャットポーリングを管理する。ホスト側で `Arc` 共有する。
pub struct ChatPoller {
    events: Arc<dyn EventSink>,
    db: Db,
    players: Arc<PlayerManager>,
    popup_window: Arc<dyn PopupWindowPort>,
    innertube: Arc<InnerTube>,
    /// 共有の NG 評価器。所有者は `filter::NgMatcher`（chat 以外の
    /// コマンドも使うためここでは参照だけ持つ）。
    ng: Arc<NgMatcher>,
    /// `consumers`・`sessions`・世代番号を単一 Mutex で管理し、
    /// `acquire`/`release`/`run` 終了の TOCTOU を解消する。
    state: Mutex<PollerState>,
}

impl ChatPoller {
    pub fn new(
        events: Arc<dyn EventSink>,
        db: Db,
        players: Arc<PlayerManager>,
        popup_window: Arc<dyn PopupWindowPort>,
        innertube: Arc<InnerTube>,
        ng: Arc<NgMatcher>,
    ) -> Self {
        Self {
            events,
            db,
            players,
            popup_window,
            innertube,
            ng,
            state: Mutex::new(PollerState::default()),
        }
    }

    /// 利用者を 1 件登録して取得を開始する。既に動いていれば利用者の追加だけ行う。
    /// `instance_id` はリプレイの同期先を固定するためのパネル起票インスタンス。
    /// 既に同じ動画のセッションがある場合はそちらの同期先が維持される
    /// （セッションは動画 ID ごとに 1 本。仕様決定 AQ の制約として明記）
    pub fn acquire(self: &Arc<Self>, video_id: &str, consumer: &str, instance_id: Option<u32>) {
        let mut st = lock(&self.state);
        st.consumers
            .entry(video_id.to_string())
            .or_default()
            .insert(consumer.to_string());
        if st.sessions.contains_key(video_id) {
            return;
        }
        st.next_gen = st.next_gen.wrapping_add(1);
        let gen = st.next_gen;
        let poller = Arc::clone(self);
        let vid = video_id.to_string();
        let handle = tokio::spawn(async move { poller.run(&vid, instance_id, gen).await });
        st.sessions
            .insert(video_id.to_string(), SessionEntry { gen, handle });
    }

    /// 利用者を 1 件解除し、最後の利用者なら取得を止める。
    pub fn release(&self, video_id: &str, consumer: &str) {
        let handle = {
            let mut st = lock(&self.state);
            let empty = if let Some(set) = st.consumers.get_mut(video_id) {
                set.remove(consumer);
                if set.is_empty() {
                    st.consumers.remove(video_id);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if empty {
                st.sessions.remove(video_id).map(|entry| entry.handle)
            } else {
                None
            }
        };
        if let Some(h) = handle {
            h.abort();
        }
    }

    /// 全セッションを止めて利用者登録も消す（アプリ終了時）。
    pub fn stop_all(&self) {
        let handles: Vec<_> = {
            let mut st = lock(&self.state);
            st.consumers.clear();
            st.sessions.drain().map(|(_, entry)| entry.handle).collect()
        };
        for h in handles {
            h.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_consumer(&self, video_id: &str, consumer: &str) -> bool {
        lock(&self.state)
            .consumers
            .get(video_id)
            .is_some_and(|set| set.contains(consumer))
    }

    #[cfg(test)]
    pub(crate) fn consumer_count(&self, video_id: &str) -> usize {
        lock(&self.state)
            .consumers
            .get(video_id)
            .map_or(0, HashSet::len)
    }

    /// `chat://status` を発行する。
    fn status(&self, video_id: Option<&str>, level: &str, message: &str) {
        emit_event(
            self.events.as_ref(),
            AppEvent::ChatStatus(ChatStatus {
                video_id: video_id.map(|v| v.to_string()),
                level: level.to_string(),
                message: message.to_string(),
            }),
        );
    }

    /// ライブチャット終了時にチャットポップアップ窓を自動で閉じる（FR-93、仕様決定 DV）。
    /// `consumers` と `sessions` のロック外から呼ばれるため、`WindowEvent::Destroyed` 内の
    /// `release()` と競合・デッドロックしない。
    fn close_popup_on_live_end(&self, video_id: &str) {
        super::popup::close_popup_if_enabled(self.popup_window.as_ref(), &self.db, video_id);
    }

    /// 1 動画のポーリングループ。終了・エラー・中断のいずれでも
    /// `SessionDropGuard` により自世代一致時のみ `sessions` から自分を外して終わる。
    /// メディア ID の種別で YouTube（InnerTube）と Twitch ライブ（匿名 IRC）へ分岐する。
    async fn run(self: &Arc<Self>, video_id: &str, instance_id: Option<u32>, gen: u64) {
        let _session_guard = SessionDropGuard {
            poller: Arc::clone(self),
            video_id: video_id.to_string(),
            gen,
        };
        match crate::model::MediaId::parse(video_id) {
            Some(crate::model::MediaId::TwitchLive(login)) => {
                self.run_twitch(video_id, &login).await;
                return;
            }
            Some(crate::model::MediaId::YouTube(_)) => {}
            Some(crate::model::MediaId::TwitchVod(_) | crate::model::MediaId::TwitchClip(_))
            | None => {
                self.status(
                    Some(video_id),
                    "error",
                    "このメディアのライブチャットは未対応です",
                );
                return;
            }
        }
        let html = match self.innertube.watch_html(video_id).await {
            Ok(html) => html,
            Err(e) => {
                self.status(
                    Some(video_id),
                    "error",
                    &format!("watch ページの取得に失敗: {e}"),
                );
                return;
            }
        };
        // 放送窓はリプレイ経路の判定（is_ended）とプレミア補正の両方で使う
        let window = crate::innertube::extract_broadcast_window(&html);
        match crate::innertube::extract_initial_continuation(&html) {
            Some((cont, crate::innertube::ContinuationKind::Live)) if !window.is_ended() => {
                self.run_live(video_id, cont).await;
            }
            Some((cont, _)) => {
                // 初段がリプレイ継続、または放送窓から終了済みと判定できる
                // （watch の `reloadContinuationData` はライブ系キーだが、
                // 終了済みでは `get_live_chat_replay` へ投げるとリプレイが
                // 返る。実機確認 2026-10、仕様決定 AQ）
                // 補正量はリプレイ先頭メッセージが届いてから run_replay 内で
                // 決める（実測推定の入力にするため。FR-71、仕様決定 CV）
                self.run_replay(video_id, cont, window, instance_id).await;
            }
            None => {
                self.status(
                    Some(video_id),
                    "info",
                    "チャットが見つかりません（ライブ配信以外か、チャットが無効です）",
                );
            }
        }
    }

    /// Twitch ライブ配信の匿名 IRC 受信ループ（Issue #673）。
    async fn run_twitch(self: &Arc<Self>, video_id: &str, login: &str) {
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        let mut order: VecDeque<Arc<str>> = VecDeque::new();
        let mut pending: HashSet<Arc<str>> = HashSet::new();
        crate::twitch::irc::run_irc(login, video_id, |update| {
            self.handle_twitch_update(video_id, update, &mut seen, &mut order, &mut pending);
        })
        .await;
    }

    #[cfg(test)]
    async fn run_twitch_with_endpoint(
        self: &Arc<Self>,
        url: &str,
        video_id: &str,
        login: &str,
        timing: crate::twitch::irc::IrcTiming,
    ) {
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        let mut order: VecDeque<Arc<str>> = VecDeque::new();
        let mut pending: HashSet<Arc<str>> = HashSet::new();
        crate::twitch::irc::run_irc_with_endpoint(url, login, video_id, timing, |update| {
            self.handle_twitch_update(video_id, update, &mut seen, &mut order, &mut pending);
        })
        .await;
    }

    fn handle_twitch_update(
        &self,
        video_id: &str,
        update: crate::twitch::irc::IrcUpdate,
        seen: &mut HashSet<Arc<str>>,
        order: &mut VecDeque<Arc<str>>,
        pending: &mut HashSet<Arc<str>>,
    ) {
        match update {
            crate::twitch::irc::IrcUpdate::Events(raw_events) => {
                // matcher はバッチごとに取り直し、フィルタ変更を走行中にも反映する。
                let matcher = self.ng.get();
                pending.clear();
                let events = filter_and_dedup_events(&matcher, raw_events, seen, pending);
                if !events.is_empty() {
                    commit_pending(seen, order, pending);
                    emit_event(self.events.as_ref(), AppEvent::ChatMessage(events));
                } else {
                    pending.clear();
                }
            }
            crate::twitch::irc::IrcUpdate::Status { level, message } => {
                self.status(Some(video_id), level, &message);
            }
        }
    }

    /// ライブ配信のポーリングループ（FR-6）。
    /// 応答のアクションを `chat://message` に流し、
    /// timeoutMs 間隔で継続トークンを辿る。
    async fn run_live(self: &Arc<Self>, video_id: &str, mut cont: String) {
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        let mut order: VecDeque<Arc<str>> = VecDeque::new();
        let mut pending: HashSet<Arc<str>> = HashSet::new();
        let mut failures: u32 = 0;
        loop {
            match self.innertube.get_live_chat(&cont).await {
                Ok(v) => {
                    if failures >= WARN_AFTER_FAILURES {
                        self.status(Some(video_id), "info", "チャット取得が復帰しました");
                    }
                    failures = 0;
                    let lcc = v
                        .get("continuationContents")
                        .and_then(|c| c.get("liveChatContinuation"));
                    // dedup は「確定済み seen」と「この応答内の pending」の
                    // 2 段で行う。matcher は応答ごとに取り直し、
                    // フィルタ変更を走行中にも反映する。
                    let matcher = self.ng.get();
                    pending.clear();
                    let events = lcc
                        .and_then(|l| l.get("actions"))
                        .and_then(|a| a.as_array())
                        .map(|acts| normalize_all(&matcher, video_id, acts, &seen, &mut pending))
                        .unwrap_or_default();
                    if !events.is_empty() {
                        commit_pending(&mut seen, &mut order, &mut pending);
                        emit_event(self.events.as_ref(), AppEvent::ChatMessage(events));
                    } else {
                        pending.clear();
                    }
                    let next = lcc.and_then(crate::innertube::next_continuation);
                    if is_live_continuation_ended(next.as_ref().map(|(_, _, k)| *k)) {
                        self.status(
                            Some(video_id),
                            "info",
                            "チャットが終了しました（配信終了またはチャットクローズ）",
                        );
                        self.close_popup_on_live_end(video_id);
                        break;
                    } else if let Some((next_token, timeout, _)) = next {
                        cont = next_token;
                        tokio::time::sleep(Duration::from_millis(timeout.max(MIN_POLL_MS))).await;
                    }
                }
                Err(e) => {
                    failures += 1;
                    if failures == WARN_AFTER_FAILURES {
                        self.status(
                            Some(video_id),
                            "warn",
                            &format!("チャット取得に連続して失敗しています: {e}"),
                        );
                    }
                    // 1→2→4→8→16→30 秒で待ち直す（上限 30 秒）
                    let backoff = (1u64 << failures.min(5)).min(30);
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                }
            }
        }
    }

    /// 終了済み配信のリプレイ（FR-24、仕様決定 AQ）。
    /// 継続トークンを先読みしてオフセット付きバッファを作り、mpv の再生位置を
    /// 照合して `chat://message` へ流す。チャットは DB に保存しない（仕様決定 AV）。
    /// シーク（位置の後退・大きな前進）は近接時点へ再アンカーする。
    /// 末尾を通過してもポーラーは維持し、後方シークでの再送に備える
    /// （停止はパネル閉・プレイヤー終了時の `chat_stop` が担う）。
    /// `instance_id` 指定時はそのインスタンスの位置のみで同期する
    /// （同一動画の複数窓で位置がずれないよう固定。仕様決定 AQ）
    /// `window` はプレミアずれ補正量の決定に使う放送窓。補正量は
    /// リプレイ先頭メッセージが届いた時点で実測推定込みで決める
    /// （FR-71、仕様決定 CV）
    async fn run_replay(
        self: &Arc<Self>,
        video_id: &str,
        cont: String,
        window: crate::innertube::BroadcastWindow,
        instance_id: Option<u32>,
    ) {
        self.run_replay_with(
            video_id,
            Some(cont),
            window,
            instance_id,
            |c| {
                let innertube = Arc::clone(&self.innertube);
                async move { innertube.get_live_chat_replay(&c).await }
            },
            None,
        )
        .await;
    }

    /// リプレイ本体の実装。テストからフェッチ関数と起床カウンタを差し込めるよう分離している。
    async fn run_replay_with<F, Fut>(
        self: &Arc<Self>,
        video_id: &str,
        mut cont: Option<String>,
        window: crate::innertube::BroadcastWindow,
        instance_id: Option<u32>,
        mut fetch_replay: F,
        wakeup_counter: Option<Arc<std::sync::atomic::AtomicUsize>>,
    ) where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<
            Output = Result<serde_json::Value, crate::innertube::InnerTubeError>,
        >,
    {
        // プレミアずれの補正量（ms）。先頭メッセージ到着時に一度だけ決める
        let mut correction_ms = 0i64;
        let mut correction_decided = false;
        // オフセット昇順のリングバッファ。`emit_idx` は未送出の先頭。
        // `VecDeque` にすることで先頭剪定（`drain(..drop_n)`）を O(1) 償却で行う。
        let mut items: VecDeque<(i64, ChatEvent)> = VecDeque::new();
        let mut emit_idx = 0usize;
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        let mut order: VecDeque<Arc<str>> = VecDeque::new();
        let mut pending: HashSet<Arc<str>> = HashSet::new();
        // 後方シークで再アンカーした世代。世代毎に item_id へ接尾辞を付け、
        // 表示側の dedup を避けて同じメッセージを再度流せるようにする。
        let mut gen = 0u32;
        let mut last_pos: Option<i64> = None;
        let mut failures: u32 = 0;
        // 末尾通過の終了通知は 1 回だけ出す
        let mut end_notified = false;
        // drain で捨てた区間の末尾オフセット。この時点以前に捨てた
        // 発言があり得るため、その範囲への後方シークでだけ限界警告を出す
        let mut dropped_upto: Option<i64> = None;
        let players_changed = self.players.players_changed();

        loop {
            crate::util::perf::log_wakeup("chat_replay");
            if let Some(ref counter) = wakeup_counter {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            // ロストウェイクアップ防止のため、プレイヤー集合の参照より先に
            // `players_changed` を `pin! + enable()` で登録する。
            let players_changed_fut = players_changed.notified();
            tokio::pin!(players_changed_fut);
            players_changed_fut.as_mut().enable();

            // 同期対象プレイヤーを解決し、`is_paused` / `pos` 参照より先に
            // `state_dirty` の `pin! + enable()` と `ended_rx` 購読を登録する。
            let target_player = self.players.replay_target_player(video_id, instance_id);
            let had_target_player = target_player.is_some();
            let mut target_ended_rx = target_player.as_ref().map(|p| p.subscribe_ended());
            let target_dirty = target_player.as_ref().map(|p| p.state_dirty());
            let target_dirty_fut = target_dirty.as_ref().map(|n| n.notified());
            tokio::pin!(target_dirty_fut);
            if let Some(fut) = target_dirty_fut.as_mut().as_pin_mut() {
                fut.enable();
            }

            let target_state = target_player
                .as_ref()
                .and_then(|p| p.position_and_paused_if_video(video_id));
            // 待機中に強参照で `ended_tx` を生かし続けないよう、ここで `Arc<MpvPlayer>` を手放す
            drop(target_player);

            // 解決直後に別動画へ切り替わった場合は即座に再評価する
            if had_target_player && target_state.is_none() {
                continue;
            }

            let pos = target_state
                .map(|(sec, _)| (sec * 1000.0) as i64)
                .or(last_pos)
                .unwrap_or(0);
            // 先読みの追記前に後方シークを判定してカーソルを戻し、
            // シーク先〜旧送出位置の間の遅着チャットが誤って破棄されないようにする。
            let pre_rewind_emit_idx = emit_idx;
            let rewound = last_pos.is_some_and(|lp| pos < lp - REPLAY_SEEK_BACK_MS);
            if rewound {
                emit_idx = replay_partition_point(&items, pos);
            }
            // 位置 + LOOKAHEAD までバッファが無ければ継続を先読みする
            while cont.is_some() {
                // 未送出の先読みが上限なら、送出が進むまで追加取得を休む。
                // 高頻度チャットの LOOKAHEAD 窓でも items が肥大しないようにする。
                // 巻き戻し周回は再表示待ちに戻った既送出分を上限に数えず、
                // 巻き戻し前の未送出残量と絶対上限（2 倍）で取得可否を判定する。
                let cap_idx = if rewound {
                    pre_rewind_emit_idx
                } else {
                    emit_idx
                };
                if items.len().saturating_sub(cap_idx) >= REPLAY_BUF_MAX
                    || items.len() >= REPLAY_BUF_MAX.saturating_mul(2)
                {
                    break;
                }
                let tail = items.back().map(|(o, _)| *o).unwrap_or(i64::MIN);
                if tail >= pos + REPLAY_LOOKAHEAD_MS {
                    break;
                }
                let Some(c) = cont.take() else {
                    break;
                };
                match fetch_replay(c.clone()).await {
                    Ok(v) => {
                        if failures >= WARN_AFTER_FAILURES {
                            self.status(Some(video_id), "info", "チャット取得が復帰しました");
                        }
                        failures = 0;
                        let lcc = v
                            .get("continuationContents")
                            .and_then(|x| x.get("liveChatContinuation"));
                        let matcher = self.ng.get();
                        pending.clear();
                        let events = lcc
                            .and_then(|l| l.get("actions"))
                            .and_then(|a| a.as_array())
                            .map(|acts| {
                                normalize_all(&matcher, video_id, acts, &seen, &mut pending)
                            })
                            .unwrap_or_default();
                        commit_pending(&mut seen, &mut order, &mut pending);
                        // 補正量はリプレイ先頭メッセージが届いた時点で決める。
                        // 実測推定は先頭メッセージの投稿時刻を使い、従来値との
                        // 乖離が大きい場合は従来ヒューリスティックへ
                        // フォールバックする（FR-71、仕様決定 CV）
                        if !correction_decided && !events.is_empty() {
                            correction_decided = true;
                            let first_ms = first_replay_posted_ms(&events);
                            correction_ms = match premiere_correction_decide(&window, first_ms) {
                                PremiereCorrection::Measured(ms) => {
                                    self.status(
                                        Some(video_id),
                                        "info",
                                        &format!(
                                            "チャットリプレイを開始します（プレミアずれ {:.1} 秒を実測値で補正）",
                                            ms as f64 / 1000.0
                                        ),
                                    );
                                    ms
                                }
                                PremiereCorrection::Apply(ms) => {
                                    self.status(
                                        Some(video_id),
                                        "info",
                                        &format!(
                                            "チャットリプレイを開始します（プレミアずれ {:.1} 秒を補正）",
                                            ms as f64 / 1000.0
                                        ),
                                    );
                                    ms
                                }
                                PremiereCorrection::Unestimable => {
                                    self.status(
                                        Some(video_id),
                                        "warn",
                                        "プレミアずれの補正量を推定できないため、未補正でリプレイします",
                                    );
                                    0
                                }
                                PremiereCorrection::None => 0,
                            };
                        }
                        append_replay_events(
                            &mut items,
                            emit_idx,
                            &mut dropped_upto,
                            events,
                            correction_ms,
                        );
                        // リプレイ経路では `liveChatReplayContinuationData` のみを
                        // 辿る。併存する `playerSeekContinuationData`（シーク用）は
                        // バッファ方式では使わない（仕様決定 AQ）
                        cont = lcc
                            .and_then(crate::innertube::next_continuation)
                            .filter(|(_, _, k)| *k == crate::innertube::ContinuationKind::Replay)
                            .map(|(next, _, _)| next);
                        if cont.is_none() {
                            break;
                        }
                    }
                    Err(e) => {
                        cont = Some(c);
                        failures += 1;
                        if failures == WARN_AFTER_FAILURES {
                            self.status(
                                Some(video_id),
                                "warn",
                                &format!("チャット取得に連続して失敗しています: {e}"),
                            );
                        }
                        if failures >= REPLAY_MAX_FAILURES {
                            self.status(
                                Some(video_id),
                                "error",
                                "チャットリプレイを取得できませんでした（リプレイ未公開の可能性があります）",
                            );
                            return;
                        }
                        let backoff = (1u64 << failures.min(5)).min(30);
                        tokio::time::sleep(Duration::from_secs(backoff)).await;
                        break;
                    }
                }
            }
            // 先読み完了後にシーク先の境界を再計算し、世代更新と表示リセットは 1 回だけ行う。
            // 世代を進めるので、その時点より先の既送出分は新しい接尾辞で
            // 再度流れ、表示側では新しい行として再生される
            if rewound {
                emit_idx = replay_partition_point(&items, pos);
                gen += 1;
                // drain で捨てた区間の発言は再送できない。シーク先が
                // 実際に捨てた範囲（dropped_upto 以前）に入るときだけ
                // 巻き戻し限界であることを通知する（保持先頭より前でも
                // 最初の発言に達していないだけなら警告しない）
                if dropped_upto.is_some_and(|b| pos <= b) {
                    self.status(
                        Some(video_id),
                        "warn",
                        "巻き戻し可能な範囲を超えたため、それより前のチャットは再表示されません",
                    );
                }
                // パネルの既表示行を消してから再送する
                // （シーク先より未来の発言が残り続けないよう）
                emit_event(
                    self.events.as_ref(),
                    AppEvent::ChatReset(ChatReset {
                        video_id: video_id.to_string(),
                    }),
                );
            }
            // 再生位置までの未送出分を流す。前方への大きな追い越し
            // （シーク・早送り）は近接時点の末尾だけ流して中間を飛ばす。
            // ただし先読みが再生位置に追いついていない（未読の継続が
            // 残り、バッファ末尾が pos より手前の）間は、バッファ内の
            // 遠い過去の発言を送出せずスキップだけする。追いついてから
            // 近接時点の発言を流す
            let target = replay_partition_point(&items, pos);
            let covered = cont.is_none() || items.back().is_some_and(|(o, _)| *o >= pos);
            if !covered {
                // 追い越し中は遠い過去を送出しないが、現在位置直前の
                // 発言は未送出のまま残す。先読みが追いついた時点で
                // （または継続が尽きた時点で）近接分として送出する。
                // emit_idx は後退させない（送出済みを再送しない）
                emit_idx = emit_idx.max(target.saturating_sub(REPLAY_FLUSH_TAIL));
            } else if target > emit_idx {
                let start = if target - emit_idx > REPLAY_BATCH_MAX {
                    target.saturating_sub(REPLAY_FLUSH_TAIL)
                } else {
                    emit_idx
                };
                let batch: Vec<ChatEvent> = items
                    .range(start..target)
                    .map(|(_, e)| with_gen(e, gen))
                    .collect();
                if !batch.is_empty() {
                    emit_event(self.events.as_ref(), AppEvent::ChatMessage(batch));
                }
                emit_idx = target;
            }
            last_pos = Some(pos);
            if cont.is_none() && emit_idx >= items.len() && !end_notified {
                self.status(Some(video_id), "info", "チャットリプレイが終了しました");
                end_notified = true;
            }
            // 送出済みの保持は巻き戻し窓に限る。それより古い分は捨てて
            // 長時間配信でメモリが増え続けないようにする（捨てた区間への
            // 後方シークではその区間のチャットは再送されない）
            if emit_idx > REPLAY_REWIND_KEEP {
                let drop_n = emit_idx - REPLAY_REWIND_KEEP;
                if let Some((o, _)) = items.get(drop_n - 1) {
                    dropped_upto = Some(dropped_upto.map_or(*o, |prev| prev.max(*o)));
                }
                items.drain(..drop_n);
                emit_idx -= drop_n;
            }

            let tail = items.back().map(|(o, _)| *o).unwrap_or(i64::MIN);
            let lookahead_satisfied = cont.is_none()
                || tail >= pos + REPLAY_LOOKAHEAD_MS
                || items.len() - emit_idx >= REPLAY_BUF_MAX;

            match target_state {
                Some((_, true)) if lookahead_satisfied => {
                    // 対象プレイヤーが存在・一時停止中かつ先読み充足:
                    // 250ms ポーリングを停止し、状態変化・プレイヤー終了・プレイヤー集合変更まで無期限待機する
                    let mut dirty_fut = target_dirty_fut
                        .as_pin_mut()
                        .expect("target_state が Some なら target_dirty_fut も Some");
                    let mut ended_rx = target_ended_rx
                        .take()
                        .expect("target_state が Some なら target_ended_rx も Some");
                    tokio::select! {
                        _ = &mut dirty_fut => {}
                        _ = ended_rx.recv() => {}
                        _ = &mut players_changed_fut => {}
                    }
                }
                None if lookahead_satisfied => {
                    // 対象プレイヤー 0 台かつ先読み充足:
                    // 250ms 空転も永久待機も起こさず、プレイヤー新規起動・切替・終了で即再評価する
                    players_changed_fut.await;
                }
                _ => {
                    tokio::time::sleep(Duration::from_millis(REPLAY_TICK_MS)).await;
                }
            }
        }
    }
}

/// `VecDeque` の 2 分割スライス（`as_slices()`）上でオフセット `<= pos` の境界を O(log N) で求める。
fn replay_partition_point(items: &VecDeque<(i64, ChatEvent)>, pos: i64) -> usize {
    let (front, back) = items.as_slices();
    let idx = front.partition_point(|(o, _)| *o <= pos);
    if idx < front.len() {
        idx
    } else {
        front.len() + back.partition_point(|(o, _)| *o <= pos)
    }
}

/// 再アンカー世代の接尾辞を付けたイベント複製。
/// `gen=0`（初回通過）はそのまま返す。削除イベントは `message` の
/// 対象 ID にも同じ接尾辞を付け、再表示分の行と対応付ける。
pub(crate) fn with_gen(e: &ChatEvent, gen: u32) -> ChatEvent {
    if gen == 0 {
        return e.clone();
    }
    let mut out = e.clone();
    out.item_id = format!("{}#g{gen}", out.item_id);
    if out.kind == ChatKind::Deleted {
        out.message = format!("{}#g{gen}", out.message);
    }
    out
}

/// 実測推定値と従来ヒューリスティックの乖離を許容する上限（暫定 60 秒）。
/// 先頭メッセージの投稿時刻は映像開始とずれうるため、これを超える乖離は
/// 実測の前提が崩れたものとして従来値へフォールバックする
/// （FR-71、仕様決定 CV。閾値は暫定解釈）。
const PREMIERE_MEASURED_DEVIATION_MAX_MS: i64 = 60_000;

/// プレミアずれの補正量の推定結果（仕様決定 AQ・CV）。
pub(crate) enum PremiereCorrection {
    /// この補正量（ms）を videoOffsetTimeMsec から引く（従来ヒューリスティック）。
    Apply(i64),
    /// この補正量（ms）を videoOffsetTimeMsec から引く
    /// （リプレイ先頭メッセージからの実測推定。FR-71、仕様決定 CV）。
    Measured(i64),
    /// 補正不要（差が小さい、または放送が動画より短い）。
    None,
    /// 推定に必要な情報が無い、または差が大きすぎて前置きとは見做せない。
    Unestimable,
}

/// 放送窓と動画長からプレミアずれの補正量（ms）を推定する（暫定方式）。
/// 放送時間が動画長より長い分を前置き（カウントダウン等）とみなし、
/// 30 秒超・6 時間以内のときだけ補正に使う。通常のライブアーカイブは
/// 放送時間 ≒ 動画長なので自然に補正不要になる。
pub(crate) fn premiere_correction_ms(w: &crate::innertube::BroadcastWindow) -> PremiereCorrection {
    let (Some(start), Some(end), Some(len_secs)) = (w.start_ms, w.end_ms, w.length_secs) else {
        return PremiereCorrection::Unestimable;
    };
    let Some(diff) = len_secs
        .checked_mul(1000)
        .and_then(|len_ms| end.checked_sub(start).and_then(|d| d.checked_sub(len_ms)))
    else {
        return PremiereCorrection::Unestimable;
    };
    if diff > 30_000 && diff <= 6 * 3_600_000 {
        PremiereCorrection::Apply(diff)
    } else if diff > 6 * 3_600_000 {
        PremiereCorrection::Unestimable
    } else {
        PremiereCorrection::None
    }
}

/// プレミアずれ補正量の最終決定（FR-71、仕様決定 CV）。
/// 従来ヒューリスティック（`premiere_correction_ms`）が前置きを検出した
/// 場合に限り、リプレイ先頭メッセージの投稿時刻（`timestampUsec`）と
/// 動画開始（`liveBroadcastDetails.startTimestamp`、暫定解釈では放送開始を
/// 採用）の差を前置きの実測値として算出する。先頭メッセージの投稿時刻を
/// 映像開始の実測とみなす前提に立つ（暫定解釈は設計書 §6.2）。
/// 実測値と従来値の乖離が `PREMIERE_MEASURED_DEVIATION_MAX_MS` 以内なら
/// 実測値を採用し、0 以下なら補正なしとする。乖離が大きい場合や
/// 先頭メッセージの時刻が取れない場合は従来値へフォールバックする。
/// 従来方式の補正不要・推定不能は実測推定で覆さない（暫定解釈）。
pub(crate) fn premiere_correction_decide(
    w: &crate::innertube::BroadcastWindow,
    first_msg_posted_ms: Option<i64>,
) -> PremiereCorrection {
    let heuristic_ms = match premiere_correction_ms(w) {
        PremiereCorrection::Apply(ms) => ms,
        other => return other,
    };
    let (Some(first_ms), Some(start)) = (first_msg_posted_ms, w.start_ms) else {
        return PremiereCorrection::Apply(heuristic_ms);
    };
    let measured = first_ms - start;
    if (measured - heuristic_ms).abs() <= PREMIERE_MEASURED_DEVIATION_MAX_MS {
        if measured > 0 {
            PremiereCorrection::Measured(measured)
        } else {
            PremiereCorrection::None
        }
    } else {
        PremiereCorrection::Apply(heuristic_ms)
    }
}

/// リプレイバッファへイベント列を追記する。
/// 既送出区間（`items[..fixed_len]`）は固定不変とし、その末尾オフセットより前に
/// 遅着したイベントは破棄して `dropped_upto` を単調非減少（`max`）で更新する。
/// 未送出区間（`items[fixed_len..]`）で既存末尾より前または到着順が逆転した場合のみ
/// `fixed_len..` をソートする。
fn append_replay_events(
    items: &mut VecDeque<(i64, ChatEvent)>,
    emit_idx: usize,
    dropped_upto: &mut Option<i64>,
    events: Vec<ChatEvent>,
    correction_ms: i64,
) {
    let fixed_len = emit_idx.min(items.len());
    let fixed_tail = if fixed_len > 0 {
        items.get(fixed_len - 1).map(|(o, _)| *o)
    } else {
        None
    };
    let mut prev_off = items.back().map(|(o, _)| *o).unwrap_or(i64::MIN);
    let mut needs_sort = false;
    for e in events {
        // 補正後の動画内時刻。オフセットを持たない項目は 0 扱い
        let off = e.video_offset_ms.unwrap_or(0).saturating_sub(correction_ms);
        if fixed_tail.is_some_and(|ft| off < ft) {
            *dropped_upto = Some(dropped_upto.map_or(off, |prev| prev.max(off)));
            continue;
        }
        if off < prev_off {
            needs_sort = true;
        }
        prev_off = off;
        items.push_back((off, e));
    }
    if needs_sort {
        let contiguous = items.make_contiguous();
        contiguous[fixed_len..].sort_unstable_by_key(|(o, _)| *o);
    }
}

/// リプレイ先頭メッセージの投稿時刻（ms）。前置きの実測推定に使う
/// （FR-71、仕様決定 CV）。削除イベントは実投稿時刻を持たない
/// （正規化時に現在時刻を入れる）ため先頭メッセージから除外する。
pub(crate) fn first_replay_posted_ms(events: &[ChatEvent]) -> Option<i64> {
    events
        .iter()
        .find(|e| e.kind != ChatKind::Deleted)
        .map(|e| e.posted_at_usec / 1000)
}

#[cfg(test)]
#[path = "poller_tests.rs"]
mod tests;
