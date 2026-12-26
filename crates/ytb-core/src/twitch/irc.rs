//! Twitch 匿名 IRC over WebSocket TLS クライアント（Issue #673）。
//!
//! 認証なし（`justinfan<5桁乱数>`）で `wss://irc-ws.chat.twitch.tv:443` に接続し、
//! `PRIVMSG`（通常・Bits）・`USERNOTICE`（サブスク系）・`CLEARMSG` を既存の
//! [`ChatEvent`] へ正規化する。NG・ハイライト判定と重複除去は呼び出し元
//! （`chat::poller`）が既存 `NgMatcher` を用いて行う。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};

use crate::model::{ChannelKey, ChatEvent, ChatKind, MediaId, MAX_TWITCH_NUMERIC_ID_LEN};
use crate::util::http::ensure_rustls_provider;

/// 本番接続先（Twitch IRC WebSocket TLS）。非テストビルドでは定数固定。
pub const TWITCH_IRC_WSS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";

/// 連続失敗がこの回数に達したら `warn` ステータスを発行する（YouTube 経路と同基準）。
const WARN_AFTER_FAILURES: u32 = 2;
/// 1 WebSocket メッセージの受信上限（バイト、CWE-400 対策）。
const MAX_WS_MESSAGE_BYTES: usize = 1024 * 1024;
/// 1 WebSocket フレームの受信上限（バイト、CWE-400 対策）。
const MAX_WS_FRAME_BYTES: usize = 256 * 1024;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_PONG_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_BACKOFF_BASE: Duration = Duration::from_secs(1);
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Twitch IRC ループから呼び出し元へ通知する更新イベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrcUpdate {
    /// 正規化済みチャットイベント列（`ng` / `hl` は未評価）。
    Events(Vec<ChatEvent>),
    /// 接続状態・警告・復帰等の通知。
    Status {
        level: &'static str,
        message: String,
    },
}

/// 接続・ハートビート・再接続バックオフの時間設定。
#[derive(Debug, Clone, Copy)]
pub(crate) struct IrcTiming {
    connect_timeout: Duration,
    send_timeout: Duration,
    heartbeat_interval: Duration,
    pong_timeout: Duration,
    backoff_base: Duration,
    backoff_max: Duration,
}

impl Default for IrcTiming {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            send_timeout: DEFAULT_SEND_TIMEOUT,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            pong_timeout: DEFAULT_PONG_TIMEOUT,
            backoff_base: DEFAULT_BACKOFF_BASE,
            backoff_max: DEFAULT_BACKOFF_MAX,
        }
    }
}

#[cfg(test)]
impl IrcTiming {
    pub(crate) fn for_test(
        connect_timeout: Duration,
        send_timeout: Duration,
        heartbeat_interval: Duration,
        pong_timeout: Duration,
        backoff_base: Duration,
        backoff_max: Duration,
    ) -> Self {
        Self {
            connect_timeout,
            send_timeout,
            heartbeat_interval,
            pong_timeout,
            backoff_base,
            backoff_max,
        }
    }
}

/// 本番エンドポイント（[`TWITCH_IRC_WSS_URL`]）へ匿名 IRC 接続し、キャンセル（`abort`）まで受信を続ける。
pub async fn run_irc<F>(login: &str, video_id: &str, on_update: F)
where
    F: FnMut(IrcUpdate) + Send,
{
    run_irc_inner(
        TWITCH_IRC_WSS_URL,
        login,
        video_id,
        IrcTiming::default(),
        on_update,
    )
    .await;
}

/// テスト専用: ローカルのモック WebSocket URL と短縮タイムアウトを差し込んでループを実行する。
#[cfg(test)]
pub(crate) async fn run_irc_with_endpoint<F>(
    url: &str,
    login: &str,
    video_id: &str,
    timing: IrcTiming,
    on_update: F,
) where
    F: FnMut(IrcUpdate) + Send,
{
    run_irc_inner(url, login, video_id, timing, on_update).await;
}

enum SessionEnd {
    ReconnectRequested,
    PongTimeout,
    Disconnected(String),
}

async fn run_irc_inner<F>(
    url: &str,
    login: &str,
    video_id: &str,
    timing: IrcTiming,
    mut on_update: F,
) where
    F: FnMut(IrcUpdate) + Send,
{
    if !is_valid_login(login) {
        on_update(IrcUpdate::Status {
            level: "error",
            message: format!("不正な Twitch チャンネル識別子です: {login}"),
        });
        return;
    }

    ensure_rustls_provider();

    let mut health = SessionHealth::default();
    loop {
        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
        ws_config.max_frame_size = Some(MAX_WS_FRAME_BYTES);

        let connect_res = tokio::time::timeout(
            timing.connect_timeout,
            connect_async_with_config(url, Some(ws_config), false),
        )
        .await;

        let mut ws = match connect_res {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(e)) => {
                handle_failure_wait(
                    &mut health,
                    timing,
                    &format!("Twitch チャットへの接続に失敗: {e}"),
                    &mut on_update,
                )
                .await;
                continue;
            }
            Err(_) => {
                handle_failure_wait(
                    &mut health,
                    timing,
                    "Twitch チャットへの接続がタイムアウトしました",
                    &mut on_update,
                )
                .await;
                continue;
            }
        };

        if let Err(reason) = send_login_sequence(&mut ws, login, timing.send_timeout).await {
            drop(ws);
            handle_failure_wait(&mut health, timing, &reason, &mut on_update).await;
            continue;
        }

        let end = drive_session(&mut ws, video_id, timing, &mut health, &mut on_update).await;
        // 再接続バックオフ待機前に Close を試行してソケットと TLS バッファを即時解放する
        // （abort 時は Future drop で即破棄される）。
        let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(None)).await;
        drop(ws);

        match end {
            SessionEnd::ReconnectRequested => {
                // 正常なサーバー側 RECONNECT 要求は連続失敗回数へ加算せず、
                // 無トラフィックの RECONNECT 連打のみ専用カウンタでバックオフを伸ばす。
                // UI には通知しない（YouTube `run_live` と同じく、通常再接続のたびに
                // 警告色ステータスがチャット欄に残留するのを防ぐ）。
                let backoff_step = health.record_reconnect_request();
                let delay = equal_jitter_backoff(
                    timing.backoff_base,
                    timing.backoff_max,
                    backoff_step,
                    random_u64(),
                );
                tracing::debug!(
                    backoff_step,
                    reconnect_streak = health.reconnect_streak,
                    failures = health.failures,
                    delay_ms = delay.as_millis() as u64,
                    "Twitch IRC サーバー要求の再接続待機"
                );
                tokio::time::sleep(delay).await;
            }
            SessionEnd::PongTimeout => {
                handle_failure_wait(
                    &mut health,
                    timing,
                    "チャットサーバーの PING 応答がタイムアウトしました",
                    &mut on_update,
                )
                .await;
            }
            SessionEnd::Disconnected(reason) => {
                handle_failure_wait(&mut health, timing, &reason, &mut on_update).await;
            }
        }
    }
}

#[derive(Default)]
struct SessionHealth {
    failures: u32,
    reconnect_streak: u32,
    warned: bool,
    /// 現在の連続失敗エピソード内で、`001` 等の接続応答（トラフィック未確認）による
    /// 即時復帰通知を既に発行したかどうか。
    ack_recovery_used: bool,
}

impl SessionHealth {
    fn record_failure<F>(&mut self, reason: &str, on_update: &mut F) -> u32
    where
        F: FnMut(IrcUpdate),
    {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= WARN_AFTER_FAILURES && !self.warned {
            self.warned = true;
            on_update(IrcUpdate::Status {
                level: "warn",
                message: format!("チャット接続に連続して失敗しています（再接続中）: {reason}"),
            });
        } else {
            tracing::debug!(failures = self.failures, reason, "Twitch IRC 再接続待機");
        }
        self.failures.max(self.reconnect_streak)
    }

    fn record_connected_ack<F>(&mut self, on_update: &mut F)
    where
        F: FnMut(IrcUpdate),
    {
        // トラフィック未確認のまま `001` 等だけ返して即切断されるループに備え、
        // `failures` はリセットせず、静かな正規チャンネル向けの即時復帰通知は
        // 連続失敗エピソードごとに 1 回まで許可する。
        if self.warned && !self.ack_recovery_used {
            self.warned = false;
            self.ack_recovery_used = true;
            on_update(IrcUpdate::Status {
                level: "info",
                message: "チャット取得が復帰しました".to_string(),
            });
        }
    }

    fn record_traffic<F>(&mut self, on_update: &mut F)
    where
        F: FnMut(IrcUpdate),
    {
        if self.warned {
            on_update(IrcUpdate::Status {
                level: "info",
                message: "チャット取得が復帰しました".to_string(),
            });
        }
        self.failures = 0;
        self.reconnect_streak = 0;
        self.warned = false;
        self.ack_recovery_used = false;
    }

    fn record_reconnect_request(&mut self) -> u32 {
        self.reconnect_streak = self.reconnect_streak.saturating_add(1);
        // 連続失敗後の RECONNECT でバックオフを縮めさせない（failures 自体は加算しない）。
        self.failures.max(self.reconnect_streak)
    }
}

async fn handle_failure_wait<F>(
    health: &mut SessionHealth,
    timing: IrcTiming,
    reason: &str,
    on_update: &mut F,
) where
    F: FnMut(IrcUpdate),
{
    let step = health.record_failure(reason, on_update);
    let delay = equal_jitter_backoff(timing.backoff_base, timing.backoff_max, step, random_u64());
    tokio::time::sleep(delay).await;
}

async fn send_login_sequence(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    login: &str,
    send_timeout: Duration,
) -> Result<(), String> {
    let nick = generate_anon_nick();
    let lines = [
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\n".to_string(),
        "PASS SCHMOOPIIE\r\n".to_string(),
        format!("NICK {nick}\r\n"),
        format!("JOIN #{login}\r\n"),
    ];
    for line in lines {
        send_text(ws, line, send_timeout).await?;
    }
    Ok(())
}

async fn send_text(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    text: String,
    send_timeout: Duration,
) -> Result<(), String> {
    match tokio::time::timeout(send_timeout, ws.send(Message::Text(text.into()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("Twitch チャット送信エラー: {e}")),
        Err(_) => Err("Twitch チャット送信がタイムアウトしました".to_string()),
    }
}

async fn drive_session<F>(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    video_id: &str,
    timing: IrcTiming,
    health: &mut SessionHealth,
    on_update: &mut F,
) -> SessionEnd
where
    F: FnMut(IrcUpdate),
{
    let mut ping_interval = tokio::time::interval_at(
        Instant::now() + timing.heartbeat_interval,
        timing.heartbeat_interval,
    );
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pong_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let mut events = Vec::new();
                        let mut pongs = Vec::new();
                        let mut reconnect = false;
                        let mut connected_ack = false;
                        let mut got_traffic = false;
                        let mut notices = Vec::new();

                        for raw_line in text.split('\n') {
                            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                            if line.is_empty() {
                                continue;
                            }
                            match classify_irc_line(line, video_id) {
                                LineAction::Event(ev) => {
                                    got_traffic = true;
                                    events.push(ev);
                                }
                                LineAction::Pong(payload) => {
                                    pongs.push(payload);
                                }
                                LineAction::HeartbeatAck => {
                                    // 送信済み PING :ytb の応答待ち中のみ有効とし、
                                    // 未要求 PONG による failures リセットやタイムアウト回避を防ぐ。
                                    if pong_deadline.is_some() {
                                        got_traffic = true;
                                        pong_deadline = None;
                                    }
                                }
                                LineAction::ConnectedAck => {
                                    connected_ack = true;
                                }
                                LineAction::Reconnect => {
                                    reconnect = true;
                                    break;
                                }
                                LineAction::Notice(note) => {
                                    if !note.is_empty() {
                                        notices.push(note);
                                    }
                                }
                                LineAction::Ignore => {}
                            }
                        }

                        if got_traffic {
                            health.record_traffic(on_update);
                        } else if connected_ack && !reconnect {
                            health.record_connected_ack(on_update);
                        }
                        if !events.is_empty() {
                            on_update(IrcUpdate::Events(events));
                        }
                        for note in notices {
                            on_update(IrcUpdate::Status {
                                level: "warn",
                                message: note,
                            });
                        }
                        if reconnect {
                            return SessionEnd::ReconnectRequested;
                        }
                        for payload in pongs {
                            let pong_line = format_pong_line(&payload);
                            if let Err(e) = send_text(ws, pong_line, timing.send_timeout).await {
                                return SessionEnd::Disconnected(e);
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(e) = tokio::time::timeout(
                            timing.send_timeout,
                            ws.send(Message::Pong(payload)),
                        )
                        .await
                        .map_err(|_| "WebSocket Pong 送信がタイムアウトしました".to_string())
                        .and_then(|r| r.map_err(|e| format!("WebSocket Pong 送信エラー: {e}")))
                        {
                            return SessionEnd::Disconnected(e);
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        // 本クライアントは WS Ping を送らないため、未要求の WS Pong で
                        // IRC PING :ytb のタイムアウト監視や連続失敗回数を解除しない。
                        tracing::trace!("Twitch IRC 未要求の WebSocket Pong を無視");
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let detail = frame
                            .map(|f| f.reason.to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "サーバーが接続を閉じました".to_string());
                        return SessionEnd::Disconnected(detail);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        return SessionEnd::Disconnected(format!("WebSocket 受信エラー: {e}"));
                    }
                    None => {
                        return SessionEnd::Disconnected("WebSocket 接続が終了しました".to_string());
                    }
                }
            }
            _ = ping_interval.tick(), if pong_deadline.is_none() => {
                if let Err(e) = send_text(ws, "PING :ytb\r\n".to_string(), timing.send_timeout).await {
                    return SessionEnd::Disconnected(e);
                }
                pong_deadline = Some(Instant::now() + timing.pong_timeout);
            }
            _ = async {
                match pong_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                return SessionEnd::PongTimeout;
            }
        }
    }
}

/// `MediaId::parse` と同一規則で小文字 login 名と予約語・CRLF 混入を検証する。
pub(crate) fn is_valid_login(login: &str) -> bool {
    MediaId::parse(&format!("tw:live:{login}")).is_some()
}

/// `justinfan<5桁乱数>` 形式の匿名ニックネームを生成する（10000..=99999）。
pub(crate) fn generate_anon_nick() -> String {
    format_anon_nick(random_u64() as u32)
}

fn format_anon_nick(rnd: u32) -> String {
    format!("justinfan{}", 10_000 + (rnd % 90_000))
}

fn random_u64() -> u64 {
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);
    let rng = ring::rand::SystemRandom::new();
    let mut bytes = [0u8; 8];
    if ring::rand::SecureRandom::fill(&rng, &mut bytes).is_ok() {
        u64::from_ne_bytes(bytes)
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

/// Equal jitter 付き指数バックオフ。戻り値は常に `[min(exp, max)/2, min(exp, max)]` に収まる。
pub(crate) fn equal_jitter_backoff(
    base: Duration,
    max: Duration,
    failures: u32,
    rand_val: u64,
) -> Duration {
    if max.is_zero() || base.is_zero() {
        return Duration::ZERO;
    }
    let shift = failures.saturating_sub(1).min(16);
    let factor = 1u32 << shift;
    let exp = base.saturating_mul(factor).min(max);
    let half = exp / 2;
    let rem = exp.saturating_sub(half);
    let rem_nanos = rem.as_nanos().min(u64::MAX as u128) as u64;
    let jitter_nanos = if rem_nanos == 0 {
        0
    } else {
        rem_nanos.checked_add(1).map_or(rand_val, |m| rand_val % m)
    };
    half.saturating_add(Duration::from_nanos(jitter_nanos))
        .min(max)
}

/// サーバーからの `PING` ペイロードから CRLF を除いて `PONG` 応答行を組み立てる。
fn format_pong_line(payload: &str) -> String {
    let clean: String = payload
        .chars()
        .filter(|&c| c != '\r' && c != '\n')
        .collect();
    if clean.is_empty() {
        "PONG\r\n".to_string()
    } else {
        format!("PONG :{clean}\r\n")
    }
}

/// IRCv3 タグ値のエスケープを単一パスで解除する（`\\s` 等の二重展開を防ぐ）。
pub(crate) fn unescape_tag_value(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(':') => out.push(';'),
                Some('s') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedIrcMessage<'a> {
    pub(crate) tags: Vec<(&'a str, &'a str)>,
    pub(crate) prefix: Option<&'a str>,
    pub(crate) command: &'a str,
    pub(crate) params: Vec<&'a str>,
    pub(crate) trailing: Option<&'a str>,
}

impl<'a> ParsedIrcMessage<'a> {
    fn tag_raw(&self, key: &str) -> Option<&'a str> {
        self.tags.iter().find_map(|&(k, v)| (k == key).then_some(v))
    }

    fn tag_unescaped(&self, key: &str) -> Option<String> {
        self.tag_raw(key).map(unescape_tag_value)
    }

    fn prefix_nick(&self) -> Option<&'a str> {
        // `:tmi.twitch.tv` 等のサーバーホスト名（`!` を含まない）を投稿者名へ誤採用しない。
        self.prefix
            .and_then(|p| p.split_once('!').map(|(nick, _)| nick))
            .filter(|n| !n.is_empty())
    }
}

/// 1 行の IRC メッセージ（末尾 CRLF 除去済み）をタグ・プレフィックス・コマンド・引数へ分解する。
pub(crate) fn parse_irc_line(line: &str) -> Option<ParsedIrcMessage<'_>> {
    let mut rest = line.strip_suffix('\n').unwrap_or(line);
    rest = rest.strip_suffix('\r').unwrap_or(rest);
    if rest.is_empty() {
        return None;
    }

    let mut tags = Vec::new();
    if let Some(after_at) = rest.strip_prefix('@') {
        let (raw_tags, after_tags) = after_at.split_once(' ')?;
        for entry in raw_tags.split(';') {
            if entry.is_empty() {
                continue;
            }
            let (k, v) = entry.split_once('=').unwrap_or((entry, ""));
            if !k.is_empty() {
                tags.push((k, v));
            }
        }
        rest = after_tags.trim_start_matches(' ');
    }

    let prefix = if let Some(after_colon) = rest.strip_prefix(':') {
        let (pfx, after_pfx) = after_colon.split_once(' ')?;
        rest = after_pfx.trim_start_matches(' ');
        (!pfx.is_empty()).then_some(pfx)
    } else {
        None
    };

    if rest.is_empty() {
        return None;
    }
    let (command, after_cmd) = rest.split_once(' ').unwrap_or((rest, ""));
    if command.is_empty() {
        return None;
    }
    rest = after_cmd;

    let mut params = Vec::new();
    let mut trailing = None;
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            break;
        }
        if let Some(t) = rest.strip_prefix(':') {
            trailing = Some(t);
            break;
        }
        match rest.split_once(' ') {
            Some((param, tail)) => {
                params.push(param);
                rest = tail;
            }
            None => {
                params.push(rest);
                break;
            }
        }
    }

    Some(ParsedIrcMessage {
        tags,
        prefix,
        command,
        params,
        trailing,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineAction {
    Event(ChatEvent),
    Pong(String),
    HeartbeatAck,
    ConnectedAck,
    Reconnect,
    Notice(String),
    Ignore,
}

/// 1 行の Twitch IRC メッセージを分類し、対象コマンドは [`ChatEvent`] へ正規化する。
pub(crate) fn classify_irc_line(line: &str, video_id: &str) -> LineAction {
    let Some(msg) = parse_irc_line(line) else {
        return LineAction::Ignore;
    };

    if msg.command.eq_ignore_ascii_case("PING") {
        let payload = msg
            .trailing
            .or_else(|| msg.params.first().copied())
            .unwrap_or_default();
        return LineAction::Pong(payload.to_string());
    }
    if msg.command.eq_ignore_ascii_case("PONG") {
        return LineAction::HeartbeatAck;
    }
    if msg.command.eq_ignore_ascii_case("RECONNECT") {
        return LineAction::Reconnect;
    }
    if msg.command.eq_ignore_ascii_case("001")
        || msg.command.eq_ignore_ascii_case("366")
        || msg.command.eq_ignore_ascii_case("ROOMSTATE")
        || msg.command.eq_ignore_ascii_case("JOIN")
    {
        return LineAction::ConnectedAck;
    }
    if msg.command.eq_ignore_ascii_case("NOTICE") {
        // 部屋モード切替等の通常 NOTICE（`subs_on` 等）は閲覧専用クライアントでは無視し、
        // 全体通知（`NOTICE *`）と視聴不能を示す致命的 msg-id のみ UI 警告へ昇格する。
        let is_global = msg.params.first() == Some(&"*");
        let is_fatal_msg_id = matches!(
            msg.tag_raw("msg-id"),
            Some("msg_channel_suspended" | "tos_ban" | "msg_room_not_found" | "msg_banned")
        );
        if is_global || is_fatal_msg_id {
            return LineAction::Notice(msg.trailing.unwrap_or_default().to_string());
        }
        tracing::debug!(
            target_param = ?msg.params.first(),
            msg_id = ?msg.tag_raw("msg-id"),
            "Twitch IRC 通常 NOTICE を無視"
        );
        return LineAction::Ignore;
    }
    if msg.command.eq_ignore_ascii_case("PRIVMSG") {
        let Some(raw_text) = msg.trailing else {
            return LineAction::Ignore;
        };
        let bits = msg
            .tag_raw("bits")
            .and_then(|b| b.parse::<u64>().ok())
            .filter(|&b| b > 0);
        let (kind, amount_display) = match bits {
            Some(b) => (ChatKind::Superchat, Some(format!("{b} Bits"))),
            None => (ChatKind::Text, None),
        };
        let author_channel_id = parse_author_channel_id(&msg);
        let author_name = msg
            .tag_unescaped("display-name")
            .filter(|s| !s.is_empty())
            .or_else(|| msg.prefix_nick().map(str::to_string));
        return LineAction::Event(ChatEvent {
            item_id: msg.tag_unescaped("id").unwrap_or_default(),
            video_id: video_id.to_string(),
            posted_at_usec: parse_tmi_sent_ts_usec(&msg),
            author_channel_id,
            author_name,
            kind,
            message: strip_ctcp_action(raw_text).to_string(),
            amount_display,
            ng: false,
            hl: false,
            video_offset_ms: None,
        });
    }
    if msg.command.eq_ignore_ascii_case("USERNOTICE") {
        let Some(msg_id) = msg.tag_raw("msg-id") else {
            return LineAction::Ignore;
        };
        if !matches!(msg_id, "sub" | "resub" | "subgift" | "submysterygift") {
            return LineAction::Ignore;
        }
        let author_channel_id = parse_author_channel_id(&msg);
        let author_name = msg
            .tag_unescaped("display-name")
            .filter(|s| !s.is_empty())
            .or_else(|| msg.tag_unescaped("login").filter(|s| !s.is_empty()))
            .or_else(|| msg.prefix_nick().map(str::to_string));
        let message = msg
            .trailing
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| msg.tag_unescaped("system-msg"))
            .unwrap_or_default();
        return LineAction::Event(ChatEvent {
            item_id: msg.tag_unescaped("id").unwrap_or_default(),
            video_id: video_id.to_string(),
            posted_at_usec: parse_tmi_sent_ts_usec(&msg),
            author_channel_id,
            author_name,
            kind: ChatKind::Membership,
            message,
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        });
    }
    if msg.command.eq_ignore_ascii_case("CLEARMSG") {
        let Some(target_id) = msg.tag_unescaped("target-msg-id").filter(|s| !s.is_empty()) else {
            return LineAction::Ignore;
        };
        return LineAction::Event(ChatEvent {
            item_id: format!("del:{target_id}"),
            video_id: video_id.to_string(),
            posted_at_usec: parse_tmi_sent_ts_usec(&msg),
            author_channel_id: None,
            author_name: None,
            kind: ChatKind::Deleted,
            message: target_id,
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        });
    }

    LineAction::Ignore
}

fn parse_author_channel_id(msg: &ParsedIrcMessage<'_>) -> Option<String> {
    let uid = msg.tag_raw("user-id")?;
    if uid.is_empty() || uid.len() > MAX_TWITCH_NUMERIC_ID_LEN {
        return None;
    }
    let candidate = format!("tw:u:{uid}");
    ChannelKey::parse(&candidate).map(|_| candidate)
}

fn parse_tmi_sent_ts_usec(msg: &ParsedIrcMessage<'_>) -> i64 {
    msg.tag_raw("tmi-sent-ts")
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&ms| ms >= 0)
        .map(|ms| ms.saturating_mul(1_000))
        .unwrap_or_else(now_usec)
}

fn strip_ctcp_action(text: &str) -> &str {
    if text.len() >= 9 && text.starts_with("\x01ACTION ") && text.ends_with('\x01') {
        &text[8..text.len() - 1]
    } else {
        text
    }
}

fn now_usec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "irc_tests.rs"]
mod tests;
