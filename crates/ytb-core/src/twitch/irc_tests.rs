use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

use crate::model::{ChatKind, MediaId};

use super::{
    classify_irc_line, equal_jitter_backoff, format_anon_nick, is_valid_login, parse_irc_line,
    run_irc_with_endpoint, unescape_tag_value, IrcTiming, IrcUpdate, LineAction,
};

fn fast_timing() -> IrcTiming {
    IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_millis(80),
        Duration::from_millis(120),
        Duration::from_millis(20),
        Duration::from_millis(80),
    )
}

async fn spawn_mock_ws<F, Fut>(handler: F) -> String
where
    F: FnOnce(TcpListener) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(handler(listener));
    format!("ws://127.0.0.1:{}", addr.port())
}

/// TWIRC-01: 匿名ログインシーケンスの順序と `justinfan<5桁>` 形式を検証する。
#[tokio::test]
async fn twirc_01_anonymous_login_sequence_order_and_nick_format() {
    for sample in [0u32, 1, 42, 89_999, 90_000, u32::MAX] {
        let nick = format_anon_nick(sample);
        let digits = nick.strip_prefix("justinfan").expect("justinfan prefix");
        assert_eq!(digits.len(), 5, "nick={nick}");
        assert!(digits.bytes().all(|b| b.is_ascii_digit()), "nick={nick}");
    }

    let (lines_tx, lines_rx) = oneshot::channel::<Vec<String>>();
    let url = spawn_mock_ws(move |listener| async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = accept_async(stream).await.expect("ws accept");
        let mut received = Vec::new();
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                received.push(txt.to_string());
            }
        }
        let _ = lines_tx.send(received);
        // キャンセルされるまで保持
        let _ = ws.next().await;
    })
    .await;

    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", fast_timing(), move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    let login_lines = tokio::time::timeout(Duration::from_secs(3), lines_rx)
        .await
        .expect("login timeout")
        .expect("login recv");
    assert_eq!(login_lines.len(), 4);
    assert_eq!(
        login_lines[0],
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\n"
    );
    assert_eq!(login_lines[1], "PASS SCHMOOPIIE\r\n");
    let nick_line = login_lines[2]
        .strip_prefix("NICK justinfan")
        .and_then(|s| s.strip_suffix("\r\n"))
        .expect("NICK justinfan line");
    assert_eq!(nick_line.len(), 5);
    assert!(nick_line.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(login_lines[3], "JOIN #shroud\r\n");

    handle.abort();
    let _ = handle.await;
}

/// TWIRC-02: 通常 `PRIVMSG` の正規化（`display-name` 優先・prefix フォールバック・CTCP ACTION・時刻フォールバック）。
#[test]
fn twirc_02_privmsg_normalizes_to_chat_text() {
    let line = "@badge-info=;badges=;color=#1E90FF;display-name=Alice\\sWonder;emotes=;id=msg-001;tmi-sent-ts=1700000000123;user-id=987654 :alice!alice@alice.tmi.twitch.tv PRIVMSG #shroud :hello world :smile:";
    let LineAction::Event(ev) = classify_irc_line(line, "tw:live:shroud") else {
        panic!("expected ChatEvent");
    };
    assert_eq!(ev.item_id, "msg-001");
    assert_eq!(ev.video_id, "tw:live:shroud");
    assert_eq!(ev.posted_at_usec, 1_700_000_000_123_000);
    assert_eq!(ev.author_channel_id.as_deref(), Some("tw:u:987654"));
    assert_eq!(ev.author_name.as_deref(), Some("Alice Wonder"));
    assert_eq!(ev.kind, ChatKind::Text);
    assert_eq!(ev.message, "hello world :smile:");
    assert_eq!(ev.amount_display, None);
    assert!(!ev.ng);
    assert!(!ev.hl);
    assert_eq!(ev.video_offset_ms, None);

    // display-name 空時は prefix nick へフォールバックし、CTCP ACTION の制御文字を剥がす
    let action_line = "@display-name=;id=msg-002;tmi-sent-ts=notanumber;user-id=111 :bob_jp!bob_jp@bob_jp.tmi.twitch.tv PRIVMSG #shroud :\x01ACTION waves 👋\x01";
    let LineAction::Event(ev2) = classify_irc_line(action_line, "tw:live:shroud") else {
        panic!("expected ChatEvent");
    };
    assert_eq!(ev2.author_name.as_deref(), Some("bob_jp"));
    assert_eq!(ev2.message, "waves 👋");
    assert!(ev2.posted_at_usec > 0);

    // trailing 欠落の不正 PRIVMSG は無視する
    let malformed = "@id=bad :bob!bob@bob.tmi.twitch.tv PRIVMSG #shroud";
    assert_eq!(
        classify_irc_line(malformed, "tw:live:shroud"),
        LineAction::Ignore
    );

    // 実機 Twitch IRC で観測した形式（emotes の `:` や空 user-type 等を含む）
    let real_wire = "@badge-info=subscriber/59;badges=subscriber/54,mouseathon/1;client-nonce=0tep90efb7ql;color=#000000;display-name=Anubis497;emotes=emotesv2_1ced64cd951f4521829f8ba8224572d4:35-47;first-msg=0;flags=;id=45bb8926-9e94-4da3-a168-4f883542c57d;mod=0;returning-chatter=0;room-id=175831187;subscriber=1;tmi-sent-ts=1798265940404;turbo=0;user-id=253208871;user-type= :anubis497!anubis497@anubis497.tmi.twitch.tv PRIVMSG #ironmouse :Your voice brings me peace of mind ironmouseLOVE";
    let LineAction::Event(ev_real) = classify_irc_line(real_wire, "tw:live:ironmouse") else {
        panic!("expected ChatEvent for real wire line");
    };
    assert_eq!(ev_real.item_id, "45bb8926-9e94-4da3-a168-4f883542c57d");
    assert_eq!(ev_real.video_id, "tw:live:ironmouse");
    assert_eq!(ev_real.posted_at_usec, 1_798_265_940_404_000);
    assert_eq!(ev_real.author_channel_id.as_deref(), Some("tw:u:253208871"));
    assert_eq!(ev_real.author_name.as_deref(), Some("Anubis497"));
    assert_eq!(ev_real.kind, ChatKind::Text);
    assert_eq!(
        ev_real.message,
        "Your voice brings me peace of mind ironmouseLOVE"
    );

    // 不正 user-id（非数字・エスケープ・33桁超過）は None に倒し、32桁上限は受理する
    let uid_32 = "1".repeat(32);
    let uid_33 = "1".repeat(33);
    for (bad_uid, expected) in [
        ("abc", None),
        ("12\\s3", None),
        (uid_33.as_str(), None),
        ("", None),
        (uid_32.as_str(), Some(format!("tw:u:{uid_32}"))),
    ] {
        let line = format!(
            "@display-name=U;id=u-chk;tmi-sent-ts=1700000000000;user-id={bad_uid} :u!u@u.tmi.twitch.tv PRIVMSG #shroud :hi"
        );
        let LineAction::Event(ev) = classify_irc_line(&line, "tw:live:shroud") else {
            panic!("expected PRIVMSG event for user-id={bad_uid:?}");
        };
        assert_eq!(ev.author_channel_id, expected, "user-id={bad_uid:?}");
    }
}

/// TWIRC-03: `bits` タグ付き `PRIVMSG` は `Superchat` となり、`bits=0`・不正値は通常 `Text` のまま。
#[test]
fn twirc_03_privmsg_bits_maps_to_superchat() {
    let bits_line = "@bits=500;display-name=CheerUser;id=bit-1;tmi-sent-ts=1700000001000;user-id=42 :cheeruser!cheeruser@cheeruser.tmi.twitch.tv PRIVMSG #shroud :Cheer500 nice!";
    let LineAction::Event(ev) = classify_irc_line(bits_line, "tw:live:shroud") else {
        panic!("expected Superchat event");
    };
    assert_eq!(ev.kind, ChatKind::Superchat);
    assert_eq!(ev.amount_display.as_deref(), Some("500 Bits"));
    assert_eq!(ev.message, "Cheer500 nice!");

    for bad_bits in ["0", "abc", "-10", ""] {
        let line = format!(
            "@bits={bad_bits};display-name=U;id=bit-bad;tmi-sent-ts=1700000001000;user-id=42 :u!u@u.tmi.twitch.tv PRIVMSG #shroud :msg"
        );
        let LineAction::Event(ev) = classify_irc_line(&line, "tw:live:shroud") else {
            panic!("expected Text event for bits={bad_bits}");
        };
        assert_eq!(ev.kind, ChatKind::Text, "bits={bad_bits}");
        assert_eq!(ev.amount_display, None, "bits={bad_bits}");
    }
}

/// TWIRC-04: `USERNOTICE` は `sub` / `resub` / `subgift` / `submysterygift` のみ `Membership` 化し、他は除外する。
#[test]
fn twirc_04_usernotice_subscription_variants_and_exclusions() {
    for msg_id in ["sub", "resub", "subgift", "submysterygift"] {
        let line = format!(
            "@display-name=SubUser;id=un-{msg_id};msg-id={msg_id};system-msg=Sub\\sUser\\ssubscribed!;tmi-sent-ts=1700000002000;user-id=77 :tmi.twitch.tv USERNOTICE #shroud :Thanks for the stream"
        );
        let LineAction::Event(ev) = classify_irc_line(&line, "tw:live:shroud") else {
            panic!("expected Membership for msg-id={msg_id}");
        };
        assert_eq!(ev.kind, ChatKind::Membership);
        assert_eq!(ev.item_id, format!("un-{msg_id}"));
        assert_eq!(ev.author_channel_id.as_deref(), Some("tw:u:77"));
        assert_eq!(ev.author_name.as_deref(), Some("SubUser"));
        assert_eq!(ev.message, "Thanks for the stream");
        assert_eq!(ev.posted_at_usec, 1_700_000_002_000_000);
    }

    // trailing 無し / 空のときは unescape 済み system-msg を使う
    let sys_only = "@display-name=;login=gifter;id=un-sys;msg-id=subgift;system-msg=gifter\\sgifted\\sa\\sTier\\s1\\ssub!;tmi-sent-ts=1700000003000;user-id=88 :tmi.twitch.tv USERNOTICE #shroud :";
    let LineAction::Event(ev) = classify_irc_line(sys_only, "tw:live:shroud") else {
        panic!("expected Membership with system-msg fallback");
    };
    assert_eq!(ev.author_name.as_deref(), Some("gifter"));
    assert_eq!(ev.message, "gifter gifted a Tier 1 sub!");

    // display-name・login 双方欠落時は `:tmi.twitch.tv` を投稿者名へ誤採用しない
    let no_author = "@id=un-noauth;msg-id=sub;system-msg=Subscribed;tmi-sent-ts=1700000003000 :tmi.twitch.tv USERNOTICE #shroud";
    let LineAction::Event(ev_no_author) = classify_irc_line(no_author, "tw:live:shroud") else {
        panic!("expected Membership without author");
    };
    assert_eq!(ev_no_author.author_name, None);
    assert_eq!(ev_no_author.message, "Subscribed");

    // USERNOTICE でも不正 user-id は ChannelKey 制約で None に倒す
    let bad_uid_un = "@id=un-baduid;msg-id=sub;system-msg=Subscribed;tmi-sent-ts=1700000003000;user-id=not_numeric :tmi.twitch.tv USERNOTICE #shroud";
    let LineAction::Event(ev_bad_uid) = classify_irc_line(bad_uid_un, "tw:live:shroud") else {
        panic!("expected Membership with invalid user-id");
    };
    assert_eq!(ev_bad_uid.author_channel_id, None);

    for ignored in ["raid", "ritual", "announcement", "viewermilestone", ""] {
        let line = format!(
            "@id=un-ig;msg-id={ignored};tmi-sent-ts=1700000003000 :tmi.twitch.tv USERNOTICE #shroud :hi"
        );
        assert_eq!(
            classify_irc_line(&line, "tw:live:shroud"),
            LineAction::Ignore,
            "msg-id={ignored}"
        );
    }
}

/// TWIRC-05: `CLEARMSG` は `del:<target-msg-id>` 形式の `Deleted` イベントへ正規化し、欠落時は無視する。
#[test]
fn twirc_05_clearmsg_maps_to_deleted_event() {
    let line = "@login=spammer;room-id=123;target-msg-id=uuid-abc-123;tmi-sent-ts=1700000004000 :tmi.twitch.tv CLEARMSG #shroud :deleted text";
    let LineAction::Event(ev) = classify_irc_line(line, "tw:live:shroud") else {
        panic!("expected Deleted event");
    };
    assert_eq!(ev.kind, ChatKind::Deleted);
    assert_eq!(ev.item_id, "del:uuid-abc-123");
    assert_eq!(ev.message, "uuid-abc-123");
    assert_eq!(ev.author_channel_id, None);
    assert_eq!(ev.author_name, None);
    assert_eq!(ev.posted_at_usec, 1_700_000_004_000_000);

    for bad in [
        "@room-id=123 :tmi.twitch.tv CLEARMSG #shroud :x",
        "@target-msg-id= :tmi.twitch.tv CLEARMSG #shroud :x",
    ] {
        assert_eq!(classify_irc_line(bad, "tw:live:shroud"), LineAction::Ignore);
    }
}

/// TWIRC-06: IRCv3 タグエスケープの単一パス解除（二重展開なし）と複数行解析。
#[test]
fn twirc_06_tag_unescape_single_pass_and_multiline_parse() {
    assert_eq!(unescape_tag_value(r"a\sb\:c\\d\re\nf"), "a b;c\\d\re\nf");
    // `\\s` は `\` + `s` に留まり、空白へ二重展開されない
    assert_eq!(unescape_tag_value(r"\\s"), r"\s");
    assert_eq!(unescape_tag_value(r"\\:"), r"\:");
    assert_eq!(unescape_tag_value(r"\\\\"), r"\\");
    // 未定義エスケープはバックスラッシュのみ落とし、末尾孤立 `\` も捨てる
    assert_eq!(unescape_tag_value(r"\xabc\"), "xabc");

    let parsed = parse_irc_line(
        "@display-name=A\\:B\\sC;empty=;flag :nick!u@h PRIVMSG #room :text with spaces\r\n",
    )
    .expect("parse line");
    assert_eq!(parsed.command, "PRIVMSG");
    assert_eq!(parsed.prefix, Some("nick!u@h"));
    assert_eq!(parsed.params, vec!["#room"]);
    assert_eq!(parsed.trailing, Some("text with spaces"));
    assert_eq!(
        parsed.tag_unescaped("display-name").as_deref(),
        Some("A;B C")
    );
    assert_eq!(parsed.tag_raw("empty"), Some(""));
    assert_eq!(parsed.tag_raw("flag"), Some(""));
    assert!(parse_irc_line("").is_none());
    assert!(parse_irc_line("\r\n").is_none());
    assert!(parse_irc_line("@onlytags").is_none());
}

/// TWIRC-07: 不正 login（大文字・予約語・CRLF 混入・空・超過長）は接続前にエラー終了する。
#[tokio::test]
async fn twirc_07_invalid_login_rejected_before_connect() {
    let over_max = "a".repeat(65);
    for bad in [
        "",
        "Shroud",
        "settings",
        "shroud\r\nPRIVMSG #x :inj",
        "bad login",
        over_max.as_str(),
    ] {
        assert!(!is_valid_login(bad), "should reject {bad:?}");
        let mut updates = Vec::new();
        run_irc_with_endpoint("ws://127.0.0.1:1", bad, "tw:live:bad", fast_timing(), |u| {
            updates.push(u)
        })
        .await;
        assert!(
            matches!(
                updates.first(),
                Some(IrcUpdate::Status { level: "error", .. })
            ),
            "expected error status for {bad:?}, got {updates:?}"
        );
    }
}

/// TWIRC-08: サーバー `PING` への `PONG` 応答、クライアント `PING :ytb` への `PONG` 生存維持、無応答タイムアウト再接続、および `u64` 全域バックオフ境界。
#[tokio::test]
async fn twirc_08_ping_pong_heartbeat_timeout_and_backoff_bounds() {
    // equal jitter バックオフ境界検証（0 にならない・max を超えない・4.29 秒超の上側も届く）
    let base = Duration::from_secs(1);
    let max = Duration::from_secs(30);
    for fail in 1..=10 {
        let exp = base.saturating_mul(1u32 << (fail - 1).min(16)).min(max);
        let half = exp / 2;
        let rem_nanos = exp.saturating_sub(half).as_nanos() as u64;
        let low = equal_jitter_backoff(base, max, fail, 0);
        let high = equal_jitter_backoff(base, max, fail, rem_nanos);
        let capped = equal_jitter_backoff(base, max, fail, u64::MAX);
        assert_eq!(low, half, "fail={fail} low={low:?}");
        assert_eq!(high, exp, "fail={fail} high={high:?}");
        assert!(
            capped >= half && capped <= exp,
            "fail={fail} capped={capped:?}"
        );
    }
    // u32::MAX ns (~4.29s) を超えるジッターが exp=30s の上側レンジまで到達すること
    assert_eq!(
        equal_jitter_backoff(base, max, 6, 15_000_000_000),
        Duration::from_secs(30)
    );
    assert!(
        equal_jitter_backoff(base, max, 6, 10_000_000_000) == Duration::from_secs(25),
        "expected full u64 jitter range at exp=30s"
    );
    // rand 値に応じて jitter が変動すること
    let a = equal_jitter_backoff(base, max, 3, 1);
    let b = equal_jitter_backoff(base, max, 3, 2500);
    assert_ne!(a, b);

    let (pong_tx, pong_rx) = oneshot::channel::<String>();
    let (hb_ok_tx, hb_ok_rx) = oneshot::channel::<usize>();
    let (reconn_tx, reconn_rx) = oneshot::channel::<()>();

    let url = spawn_mock_ws(move |listener| async move {
        // 接続 1: サーバー PING 応答確認 → クライアント PING :ytb に 2 回 PONG を返して生存維持 → 3 回目を無視してタイムアウト再接続させる
        let (stream1, _) = listener.accept().await.expect("accept 1");
        let mut ws1 = accept_async(stream1).await.expect("ws accept 1");
        for _ in 0..4 {
            let _ = ws1.next().await;
        }
        ws1.send(Message::Text("PING :tmi.twitch.tv\r\n".into()))
            .await
            .expect("send ping");
        let mut got_server_pong = None;
        while let Some(Ok(Message::Text(txt))) = ws1.next().await {
            if txt.starts_with("PONG ") {
                got_server_pong = Some(txt.to_string());
                break;
            }
        }
        let _ = pong_tx.send(got_server_pong.unwrap_or_default());

        let mut hb_ok_tx = Some(hb_ok_tx);
        let mut client_pings = 0usize;
        while let Some(Ok(msg)) = ws1.next().await {
            match msg {
                Message::Text(txt) if txt == "PING :ytb\r\n" => {
                    client_pings += 1;
                    if client_pings <= 2 {
                        ws1.send(Message::Text(
                            ":tmi.twitch.tv PONG tmi.twitch.tv :ytb\r\n".into(),
                        ))
                        .await
                        .expect("send pong");
                        if client_pings == 2 {
                            if let Some(tx) = hb_ok_tx.take() {
                                let _ = tx.send(client_pings);
                            }
                        }
                    }
                    // 3 回目は無視して PongTimeout を発生させる
                }
                Message::Close(_) => break,
                _ => {}
            }
        }

        // 接続 2: タイムアウト後の再接続到達を通知
        let (stream2, _) = listener.accept().await.expect("accept 2");
        let mut ws2 = accept_async(stream2).await.expect("ws accept 2");
        let _ = ws2.next().await;
        let _ = reconn_tx.send(());
        let _ = ws2.next().await;
    })
    .await;

    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", fast_timing(), move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    let pong = tokio::time::timeout(Duration::from_secs(3), pong_rx)
        .await
        .expect("pong timeout")
        .expect("pong recv");
    assert_eq!(pong, "PONG :tmi.twitch.tv\r\n");

    let hb_count = tokio::time::timeout(Duration::from_secs(3), hb_ok_rx)
        .await
        .expect("heartbeat ack timeout")
        .expect("heartbeat ack recv");
    assert_eq!(hb_count, 2);

    tokio::time::timeout(Duration::from_secs(3), reconn_rx)
        .await
        .expect("reconnect after pong timeout")
        .expect("reconnect signal");

    handle.abort();
    let _ = handle.await;
}

/// TWIRC-09: 切断・`RECONNECT` 要求・連続失敗 warn/復帰通知・`RECONNECT` 直後の単発失敗非誤警告・`abort` 時のソケット解放。
#[tokio::test]
async fn twirc_09_disconnect_reconnect_warn_recovery_and_abort_cleanup() {
    let (closed_tx, closed_rx) = oneshot::channel::<()>();
    let (msg_done_tx, msg_done_rx) = oneshot::channel::<()>();

    let url = spawn_mock_ws(move |listener| async move {
        // 接続 1: 何も返さず即クローズ（failures=1）
        let (s1, _) = listener.accept().await.expect("accept 1");
        let mut ws1 = accept_async(s1).await.expect("ws 1");
        let _ = ws1.close(None).await;
        drop(ws1);

        // 接続 2: 再び何も返さず即クローズ（failures=2 → warn 発行 1 回目）
        let (s2, _) = listener.accept().await.expect("accept 2");
        let mut ws2 = accept_async(s2).await.expect("ws 2");
        let _ = ws2.close(None).await;
        drop(ws2);

        // 接続 3: 001 + PRIVMSG + RECONNECT を 1 フレームで送り、復帰 info と再接続を確認
        let (s3, _) = listener.accept().await.expect("accept 3");
        let mut ws3 = accept_async(s3).await.expect("ws 3");
        for _ in 0..4 {
            let _ = ws3.next().await;
        }
        ws3.send(Message::Text(
            ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\n\
             @display-name=Rec;id=r1;tmi-sent-ts=1700000005000;user-id=9 :rec!rec@rec.tmi.twitch.tv PRIVMSG #shroud :back online\r\n\
             RECONNECT\r\n"
                .into(),
        ))
        .await
        .expect("send batch");
        let _ = ws3.next().await;

        // 接続 4: RECONNECT 直後の単発失敗（failures=1 のみで warn を再発しない）
        let (s4, _) = listener.accept().await.expect("accept 4");
        let mut ws4 = accept_async(s4).await.expect("ws 4");
        let _ = ws4.close(None).await;
        drop(ws4);

        // 接続 5: abort 時にサーバー側で切断（None / Err）を検知できること
        let (s5, _) = listener.accept().await.expect("accept 5");
        let mut ws5 = accept_async(s5).await.expect("ws 5");
        for _ in 0..4 {
            let _ = ws5.next().await;
        }
        let _ = msg_done_tx.send(());
        loop {
            match ws5.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => {
                    let _ = closed_tx.send(());
                    break;
                }
                Some(Ok(_)) => {}
            }
        }
    })
    .await;

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", fast_timing(), move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    // 接続 5 到達まで待機
    tokio::time::timeout(Duration::from_secs(5), msg_done_rx)
        .await
        .expect("reached conn 5")
        .expect("conn 5 signal");

    let mut updates = Vec::new();
    while let Ok(u) = ev_rx.try_recv() {
        updates.push(u);
    }

    let warn_count = updates
        .iter()
        .filter(|u| matches!(u, IrcUpdate::Status { level: "warn", .. }))
        .count();
    assert_eq!(
        warn_count, 1,
        "expected exactly 1 warn (RECONNECT must not inflate failure count): {updates:?}"
    );
    assert!(
        updates.iter().any(|u| matches!(
            u,
            IrcUpdate::Status { level: "info", message } if message.contains("復帰")
        )),
        "expected recovery info status: {updates:?}"
    );
    assert!(
        !updates.iter().any(|u| matches!(
            u,
            IrcUpdate::Status { message, .. } if message.contains("再接続要求")
        )),
        "routine RECONNECT must not emit sticky UI status: {updates:?}"
    );
    assert!(
        updates.iter().any(|u| matches!(
            u,
            IrcUpdate::Events(evs) if evs.len() == 1 && evs[0].item_id == "r1"
        )),
        "expected PRIVMSG r1 before RECONNECT: {updates:?}"
    );

    // abort でソケットが即座に閉じられ、タスクもクリーンに終わる
    handle.abort();
    let join_res = handle.await;
    assert!(join_res.is_err() && join_res.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(3), closed_rx)
        .await
        .expect("server saw disconnect after abort")
        .expect("closed signal");
}

/// TWIRC-11: 無トラフィックの `001` + `RECONNECT` 連打でも `reconnect_streak` がリセットされずバックオフが伸長する。
#[tokio::test]
async fn twirc_11_repeated_001_reconnect_escalates_backoff() {
    let (intervals_tx, intervals_rx) = oneshot::channel::<Vec<Duration>>();

    let url = spawn_mock_ws(move |listener| async move {
        let mut prev = tokio::time::Instant::now();
        let mut gaps = Vec::new();
        for i in 0..5 {
            let (s, _) = listener.accept().await.expect("accept");
            let now = tokio::time::Instant::now();
            if i > 0 {
                gaps.push(now.duration_since(prev));
            }
            let mut ws = accept_async(s).await.expect("ws");
            for _ in 0..4 {
                let _ = ws.next().await;
            }
            ws.send(Message::Text(
                ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\nRECONNECT\r\n".into(),
            ))
            .await
            .expect("send 001+reconnect");
            prev = tokio::time::Instant::now();
            let _ = ws.next().await;
        }
        let _ = intervals_tx.send(gaps);
    })
    .await;

    let timing = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(20),
        Duration::from_millis(120),
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", timing, move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    let gaps = tokio::time::timeout(Duration::from_secs(5), intervals_rx)
        .await
        .expect("intervals timeout")
        .expect("intervals recv");
    handle.abort();
    let _ = handle.await;

    // step 4 は base=20ms * 2^3 = 160ms → max=120ms 固定のため下限は必ず 60ms 以上
    assert!(
        gaps[3] >= Duration::from_millis(55),
        "expected escalated backoff on 4th 001+RECONNECT loop, got gaps={gaps:?}"
    );
    let mut updates = Vec::new();
    while let Ok(u) = ev_rx.try_recv() {
        updates.push(u);
    }
    assert!(
        updates.is_empty(),
        "001+RECONNECT alone must not emit any UI status: {updates:?}"
    );
}

/// TWIRC-12: `001` 応答後に無トラフィックで即 TCP 切断を繰り返す場合、`failures` がリセットされず
/// `warn` 発行・バックオフ伸長・最終状態の `warn` 維持が行われ、誤復帰通知も連発しない。
#[tokio::test]
async fn twirc_12_repeated_001_drop_warns_and_escalates_backoff() {
    let (intervals_tx, intervals_rx) = oneshot::channel::<Vec<Duration>>();

    let url = spawn_mock_ws(move |listener| async move {
        let mut prev = tokio::time::Instant::now();
        let mut gaps = Vec::new();
        for i in 0..5 {
            let (s, _) = listener.accept().await.expect("accept");
            let now = tokio::time::Instant::now();
            if i > 0 {
                gaps.push(now.duration_since(prev));
            }
            let mut ws = accept_async(s).await.expect("ws");
            for _ in 0..4 {
                let _ = ws.next().await;
            }
            ws.send(Message::Text(
                ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\n".into(),
            ))
            .await
            .expect("send 001");
            prev = tokio::time::Instant::now();
            // `RECONNECT` も close フレームも送らず TCP 書き込み側を閉じて即切断する。
            let _ = ws.get_mut().shutdown().await;
            drop(ws);
        }
        let _ = intervals_tx.send(gaps);
    })
    .await;

    let timing = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(20),
        Duration::from_millis(120),
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", timing, move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    let gaps = tokio::time::timeout(Duration::from_secs(5), intervals_rx)
        .await
        .expect("intervals timeout")
        .expect("intervals recv");
    handle.abort();
    let _ = handle.await;

    // step 4 は base=20ms * 2^3 = 160ms → max=120ms 固定のため下限は必ず 60ms 以上
    assert!(
        gaps[3] >= Duration::from_millis(55),
        "expected escalated backoff on 4th 001+drop loop, got gaps={gaps:?}"
    );

    let mut statuses = Vec::new();
    while let Ok(u) = ev_rx.try_recv() {
        if let IrcUpdate::Status { level, message } = u {
            statuses.push((level, message));
        }
    }
    let warn_count = statuses.iter().filter(|(lvl, _)| *lvl == "warn").count();
    let recovery_count = statuses
        .iter()
        .filter(|(lvl, msg)| *lvl == "info" && msg.contains("復帰"))
        .count();
    // 接続 2 切断で warn #1、接続 3 の `001` で即時復帰通知 1 回のみ、
    // 接続 3 切断で warn #2 へ戻し、接続 4 以降は warn/info とも連発しない。
    assert_eq!(
        warn_count, 2,
        "expected bounded warns (initial + post-ack drop): {statuses:?}"
    );
    assert_eq!(
        recovery_count, 1,
        "expected at most 1 optimistic 001 recovery notice per failure episode: {statuses:?}"
    );
    assert_eq!(
        statuses.last().map(|(lvl, _)| *lvl),
        Some("warn"),
        "final status must remain warn while 001+drop persists: {statuses:?}"
    );
}

/// TWIRC-13: 連続失敗後の静かな正規チャンネルでは `001` で即時復帰通知が出て、
/// その後の `HeartbeatAck` で `failures` が解消され重複通知や単発切断の再警告が起きない。
#[tokio::test]
async fn twirc_13_quiet_channel_recovers_on_001_and_heals_on_heartbeat() {
    let (ack_tx, ack_rx) = oneshot::channel::<()>();
    let (allow_pong_tx, allow_pong_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();

    let url = spawn_mock_ws(move |listener| async move {
        // 接続 1・2: 即クローズ（failures=2 → warn）
        for _ in 0..2 {
            let (s, _) = listener.accept().await.expect("accept fail");
            let mut ws = accept_async(s).await.expect("ws fail");
            let _ = ws.close(None).await;
            drop(ws);
        }

        // 接続 3: `001` のみ送って沈黙し、即時復帰通知が PONG 前に届くことを確認する。
        let (s3, _) = listener.accept().await.expect("accept 3");
        let mut ws3 = accept_async(s3).await.expect("ws 3");
        for _ in 0..4 {
            let _ = ws3.next().await;
        }
        ws3.send(Message::Text(
            ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\n".into(),
        ))
        .await
        .expect("send 001");
        let _ = ack_tx.send(());

        // テスト本体が即時復帰通知を確認してから最初の PING へ PONG を返す。
        let _ = allow_pong_rx.await;
        let mut ping_count = 0;
        while let Some(Ok(msg)) = ws3.next().await {
            if let Message::Text(text) = msg {
                if text.starts_with("PING ") {
                    ping_count += 1;
                    if ping_count == 1 {
                        ws3.send(Message::Text(
                            ":tmi.twitch.tv PONG tmi.twitch.tv :ytb\r\n".into(),
                        ))
                        .await
                        .expect("send PONG");
                    } else {
                        // 2 回目の PING 到着により、1 回目の PONG 処理完了が保証される。
                        break;
                    }
                }
            }
        }
        let _ = ws3.close(None).await;
        drop(ws3);

        // 接続 4: HeartbeatAck で failures=0 に解消済みのため、直前の単発切断では再警告されない。
        let (s4, _) = listener.accept().await.expect("accept 4");
        let mut ws4 = accept_async(s4).await.expect("ws 4");
        for _ in 0..4 {
            let _ = ws4.next().await;
        }
        let _ = done_tx.send(());
        let _ = ws4.next().await;
    })
    .await;

    let timing = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_millis(100),
        Duration::from_secs(2),
        Duration::from_millis(20),
        Duration::from_millis(80),
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", timing, move |u| {
            let _ = ev_tx.send(u);
        })
        .await;
    });

    tokio::time::timeout(Duration::from_secs(5), ack_rx)
        .await
        .expect("ack timeout")
        .expect("ack recv");

    let mut statuses = Vec::new();
    let got_immediate_recovery = tokio::time::timeout(Duration::from_millis(80), async {
        loop {
            match ev_rx.recv().await {
                Some(IrcUpdate::Status { level, message }) => {
                    let is_recovery = level == "info" && message.contains("復帰");
                    statuses.push((level, message));
                    if is_recovery {
                        break true;
                    }
                }
                Some(_) => {}
                None => break false,
            }
        }
    })
    .await
    .expect("expected immediate recovery notice on 001 before heartbeat");
    assert!(got_immediate_recovery, "statuses={statuses:?}");

    let _ = allow_pong_tx.send(());
    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("conn 4 timeout")
        .expect("conn 4 recv");
    handle.abort();
    let _ = handle.await;

    while let Ok(u) = ev_rx.try_recv() {
        if let IrcUpdate::Status { level, message } = u {
            statuses.push((level, message));
        }
    }
    let warn_count = statuses.iter().filter(|(lvl, _)| *lvl == "warn").count();
    let recovery_count = statuses
        .iter()
        .filter(|(lvl, msg)| *lvl == "info" && msg.contains("復帰"))
        .count();
    assert_eq!(
        warn_count, 1,
        "heartbeat should heal failures before single close: {statuses:?}"
    );
    assert_eq!(
        recovery_count, 1,
        "heartbeat after 001 recovery must not duplicate recovery info: {statuses:?}"
    );
}

/// TWIRC-14: 未要求の WS `Pong`・IRC `PONG` は `failures` 解除や `PongTimeout` 回避に使われず、
/// 連続失敗後の同一フレーム `001`+`RECONNECT` は `warn` 状態とバックオフ下限を維持する。
#[tokio::test]
async fn twirc_14_unsolicited_pong_and_reconnect_after_failures() {
    for ack_line in [
        ":tmi.twitch.tv 001 justinfan12345 :Welcome",
        ":justinfan12345.tmi.twitch.tv 366 justinfan12345 #shroud :End of /NAMES list",
        "@emote-only=0 :tmi.twitch.tv ROOMSTATE #shroud",
        ":justinfan12345!justinfan12345@justinfan12345.tmi.twitch.tv JOIN #shroud",
    ] {
        assert_eq!(
            classify_irc_line(ack_line, "tw:live:shroud"),
            LineAction::ConnectedAck,
            "ack_line={ack_line}"
        );
    }

    // パート A: 未要求 WS Pong / 未要求 IRC PONG 連打では failures がリセットされず、
    // PING :ytb 送信後の未要求 WS Pong でも PongTimeout が回避されない。
    let (pong_timeout_reconn_tx, pong_timeout_reconn_rx) = oneshot::channel::<Duration>();
    let url_a = spawn_mock_ws(move |listener| async move {
        // 接続 1・2: 001 + 未要求 WS Pong + 未要求 IRC PONG の直後に TCP 切断（failures=2 → warn）
        for _ in 0..2 {
            let (s, _) = listener.accept().await.expect("accept a");
            let mut ws = accept_async(s).await.expect("ws a");
            for _ in 0..4 {
                let _ = ws.next().await;
            }
            ws.send(Message::Pong(vec![1, 2, 3].into()))
                .await
                .expect("send unsolicited ws pong");
            ws.send(Message::Text(
                ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\n\
                 :tmi.twitch.tv PONG tmi.twitch.tv :ytb\r\n"
                    .into(),
            ))
            .await
            .expect("send unsolicited irc pong");
            let _ = ws.get_mut().shutdown().await;
            drop(ws);
        }

        // 接続 3: クライアント PING :ytb に対し WS Pong のみ返し、PongTimeout による再接続を待つ。
        let (s3, _) = listener.accept().await.expect("accept a3");
        let mut ws3 = accept_async(s3).await.expect("ws a3");
        for _ in 0..4 {
            let _ = ws3.next().await;
        }
        let mut ping_sent_at = tokio::time::Instant::now();
        while let Some(Ok(msg)) = ws3.next().await {
            if let Message::Text(txt) = msg {
                if txt == "PING :ytb\r\n" {
                    ping_sent_at = tokio::time::Instant::now();
                    let _ = ws3.send(Message::Pong(vec![9].into())).await;
                    break;
                }
            }
        }
        // close せずに待機し、PongTimeout でのみ接続 4 が来ることを保証する。
        let (s4, _) = listener.accept().await.expect("accept a4");
        let elapsed = tokio::time::Instant::now().duration_since(ping_sent_at);
        let mut ws4 = accept_async(s4).await.expect("ws a4");
        for _ in 0..4 {
            let _ = ws4.next().await;
        }
        let _ = pong_timeout_reconn_tx.send(elapsed);
        drop(ws3);
        let _ = ws4.next().await;
    })
    .await;

    let timing_a = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_millis(80),
        Duration::from_millis(120),
        Duration::from_millis(20),
        Duration::from_millis(80),
    );
    let (ev_tx_a, mut ev_rx_a) = mpsc::unbounded_channel();
    let handle_a = tokio::spawn(async move {
        run_irc_with_endpoint(&url_a, "shroud", "tw:live:shroud", timing_a, move |u| {
            let _ = ev_tx_a.send(u);
        })
        .await;
    });
    let elapsed_a = tokio::time::timeout(Duration::from_secs(5), pong_timeout_reconn_rx)
        .await
        .expect("pong timeout reconnect after unsolicited ws pong")
        .expect("signal a");
    handle_a.abort();
    let _ = handle_a.await;

    assert!(
        elapsed_a >= Duration::from_millis(100),
        "expected reconnect only after pong_timeout=120ms, got {elapsed_a:?}"
    );
    let mut statuses_a = Vec::new();
    while let Ok(u) = ev_rx_a.try_recv() {
        if let IrcUpdate::Status { level, message } = u {
            statuses_a.push((level, message));
        }
    }
    assert_eq!(
        statuses_a.iter().filter(|(lvl, _)| *lvl == "warn").count(),
        1,
        "unsolicited pongs must not prevent single warn at failures=2: {statuses_a:?}"
    );
    assert!(
        !statuses_a
            .iter()
            .any(|(lvl, msg)| *lvl == "info" && msg.contains("復帰")),
        "unsolicited ws pong must not emit recovery notice: {statuses_a:?}"
    );

    // パート B: 連続失敗後の同一フレーム `001`+`RECONNECT` は warn を info で上書きせず、
    // バックオフも failures 下限を維持する。別フレーム `001` -> `RECONNECT` 後の単発切断は warn へ戻る。
    let (done_b_tx, done_b_rx) = oneshot::channel::<Vec<Duration>>();
    let url_b = spawn_mock_ws(move |listener| async move {
        let mut gaps = Vec::new();
        // 接続 1〜3: 即切断（failures=3 → warn、base=40ms で step=3 は 160ms → max=160ms, 下限 80ms）
        for _ in 0..3 {
            let (s, _) = listener.accept().await.expect("accept b fail");
            let mut ws = accept_async(s).await.expect("ws b fail");
            let _ = ws.close(None).await;
            drop(ws);
        }

        // 接続 4: 同一フレームで 001 + RECONNECT（warn 中なので info 上書き禁止、step=3 で下限 80ms）
        let (s4, _) = listener.accept().await.expect("accept b4");
        let mut ws4 = accept_async(s4).await.expect("ws b4");
        for _ in 0..4 {
            let _ = ws4.next().await;
        }
        ws4.send(Message::Text(
            ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\nRECONNECT\r\n".into(),
        ))
        .await
        .expect("send 001+reconnect");
        let t4 = tokio::time::Instant::now();
        let _ = ws4.next().await;

        // 接続 5: 別フレームで 001 のあと RECONNECT（001 復帰通知 1 回、step=3 で下限 80ms）
        let (s5, _) = listener.accept().await.expect("accept b5");
        gaps.push(tokio::time::Instant::now().duration_since(t4));
        let mut ws5 = accept_async(s5).await.expect("ws b5");
        for _ in 0..4 {
            let _ = ws5.next().await;
        }
        ws5.send(Message::Text(
            ":tmi.twitch.tv 001 justinfan12345 :Welcome\r\n".into(),
        ))
        .await
        .expect("send 001 frame");
        ws5.send(Message::Text("RECONNECT\r\n".into()))
            .await
            .expect("send reconnect frame");
        let t5 = tokio::time::Instant::now();
        let _ = ws5.next().await;

        // 接続 6: 単発切断で warn 復帰
        let (s6, _) = listener.accept().await.expect("accept b6");
        gaps.push(tokio::time::Instant::now().duration_since(t5));
        let mut ws6 = accept_async(s6).await.expect("ws b6");
        let _ = ws6.close(None).await;
        drop(ws6);

        let (s7, _) = listener.accept().await.expect("accept b7");
        let mut ws7 = accept_async(s7).await.expect("ws b7");
        for _ in 0..4 {
            let _ = ws7.next().await;
        }
        let _ = done_b_tx.send(gaps);
        let _ = ws7.next().await;
    })
    .await;

    let timing_b = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(40),
        Duration::from_millis(160),
    );
    let (ev_tx_b, mut ev_rx_b) = mpsc::unbounded_channel();
    let handle_b = tokio::spawn(async move {
        run_irc_with_endpoint(&url_b, "shroud", "tw:live:shroud", timing_b, move |u| {
            let _ = ev_tx_b.send(u);
        })
        .await;
    });
    let gaps_b = tokio::time::timeout(Duration::from_secs(5), done_b_rx)
        .await
        .expect("done b timeout")
        .expect("done b recv");
    handle_b.abort();
    let _ = handle_b.await;

    // failures=3 での equal jitter は [80ms, 160ms] のため、step=1 へ縮んでいないことを確認
    assert!(
        gaps_b[0] >= Duration::from_millis(75) && gaps_b[1] >= Duration::from_millis(75),
        "RECONNECT after failures=3 must keep backoff >= failures floor: gaps={gaps_b:?}"
    );
    let mut statuses_b = Vec::new();
    while let Ok(u) = ev_rx_b.try_recv() {
        if let IrcUpdate::Status { level, message } = u {
            statuses_b.push((level, message));
        }
    }
    let warn_count = statuses_b.iter().filter(|(lvl, _)| *lvl == "warn").count();
    let recovery_count = statuses_b
        .iter()
        .filter(|(lvl, msg)| *lvl == "info" && msg.contains("復帰"))
        .count();
    // 接続 2 で warn #1、接続 4 の同一フレーム 001+RECONNECT では info 上書きなし、
    // 接続 5 の別フレーム 001 で復帰 info #1、接続 6 切断で warn #2。
    assert_eq!(warn_count, 2, "statuses_b={statuses_b:?}");
    assert_eq!(recovery_count, 1, "statuses_b={statuses_b:?}");
    assert_eq!(
        statuses_b.get(1).map(|(lvl, msg)| (*lvl, msg.as_str())),
        Some(("info", "チャット取得が復帰しました")),
        "same-frame 001+RECONNECT must not emit info before separate 001: {statuses_b:?}"
    );
    assert_eq!(
        statuses_b.last().map(|(lvl, _)| *lvl),
        Some("warn"),
        "final status must return to warn after post-001 close: {statuses_b:?}"
    );
}

/// TWIRC-10: `MediaId::supports_live_chat` / `model::supports_live_chat` の対応境界。
#[test]
fn twirc_10_supports_live_chat_matrix() {
    assert!(MediaId::YouTube("jNQXAC9IVRw".to_string()).supports_live_chat());
    assert!(MediaId::TwitchLive("shroud".to_string()).supports_live_chat());
    assert!(!MediaId::TwitchVod("123456789".to_string()).supports_live_chat());
    assert!(!MediaId::TwitchClip("FunSlug-1".to_string()).supports_live_chat());

    assert!(crate::model::supports_live_chat("jNQXAC9IVRw"));
    assert!(crate::model::supports_live_chat("tw:live:shroud"));
    assert!(!crate::model::supports_live_chat("tw:live:Shroud"));
    assert!(!crate::model::supports_live_chat("tw:vod:123456789"));
    assert!(!crate::model::supports_live_chat("tw:clip:FunSlug-1"));
    assert!(!crate::model::supports_live_chat("invalid"));
}

/// TWIRC-15: 部屋モード変更等の通常 `NOTICE` は無視し、全体通知（`*`）と致命的 `msg-id` のみ警告へ昇格する。
#[test]
fn twirc_15_notice_filtering_ignores_room_modes_and_surfaces_fatal() {
    for msg_id in [
        "subs_on",
        "subs_off",
        "followers_on",
        "followers_off",
        "slow_on",
        "slow_off",
        "emote_only_on",
        "emote_only_off",
        "r9k_on",
        "r9k_off",
        "host_on",
    ] {
        let line = format!("@msg-id={msg_id} :tmi.twitch.tv NOTICE #shroud :Room mode changed.");
        assert_eq!(
            classify_irc_line(&line, "tw:live:shroud"),
            LineAction::Ignore,
            "msg-id={msg_id}"
        );
    }
    assert_eq!(
        classify_irc_line(
            ":tmi.twitch.tv NOTICE #shroud :Your message was not sent.",
            "tw:live:shroud"
        ),
        LineAction::Ignore
    );

    assert_eq!(
        classify_irc_line(
            ":tmi.twitch.tv NOTICE * :Improperly formatted auth",
            "tw:live:shroud"
        ),
        LineAction::Notice("Improperly formatted auth".to_string())
    );
    for fatal_id in [
        "msg_channel_suspended",
        "tos_ban",
        "msg_room_not_found",
        "msg_banned",
    ] {
        let line =
            format!("@msg-id={fatal_id} :tmi.twitch.tv NOTICE #shroud :Channel unavailable.");
        assert_eq!(
            classify_irc_line(&line, "tw:live:shroud"),
            LineAction::Notice("Channel unavailable.".to_string()),
            "fatal_id={fatal_id}"
        );
    }
}

/// TWIRC-16: `RECONNECT` 後のバックオフ待機中に旧 `WebSocketStream` / 下層 TCP ソケットが即時解放される。
#[tokio::test]
async fn twirc_16_ws_dropped_before_backoff_wait() {
    let (eof_elapsed_tx, eof_elapsed_rx) = oneshot::channel::<Duration>();
    let (reconn_gap_tx, reconn_gap_rx) = oneshot::channel::<Duration>();

    let url = spawn_mock_ws(move |listener| async move {
        let (s1, _) = listener.accept().await.expect("accept 1");
        let mut ws1 = accept_async(s1).await.expect("ws 1");
        for _ in 0..4 {
            let _ = ws1.next().await;
        }
        ws1.send(Message::Text("RECONNECT\r\n".into()))
            .await
            .expect("send reconnect");
        let sent_at = tokio::time::Instant::now();
        // Close フレームを受信したのち TCP ソケット自体は閉じずに EOF 到達までの時間を測る
        while let Some(Ok(msg)) = ws1.next().await {
            if matches!(msg, Message::Close(_)) {
                let _ = ws1.send(Message::Close(None)).await;
                break;
            }
        }
        let mut tcp1 = ws1.into_inner();
        let mut buf = [0u8; 16];
        let _ = tokio::io::AsyncReadExt::read(&mut tcp1, &mut buf).await;
        let _ = eof_elapsed_tx.send(sent_at.elapsed());

        let (_s2, _) = listener.accept().await.expect("accept 2");
        let _ = reconn_gap_tx.send(sent_at.elapsed());
    })
    .await;

    // equal jitter は [300ms, 600ms] の待機を強制する
    let timing = IrcTiming::for_test(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(600),
        Duration::from_millis(600),
    );
    let handle = tokio::spawn(async move {
        run_irc_with_endpoint(&url, "shroud", "tw:live:shroud", timing, |_| {}).await;
    });

    let eof_elapsed = tokio::time::timeout(Duration::from_secs(3), eof_elapsed_rx)
        .await
        .expect("eof timeout")
        .expect("eof recv");
    let reconn_gap = tokio::time::timeout(Duration::from_secs(3), reconn_gap_rx)
        .await
        .expect("reconn timeout")
        .expect("reconn recv");
    handle.abort();
    let _ = handle.await;

    assert!(
        reconn_gap >= Duration::from_millis(280),
        "expected backoff delay >= 300ms, got {reconn_gap:?}"
    );
    assert!(
        eof_elapsed < Duration::from_millis(200),
        "expected TCP EOF before backoff sleep completes (eof={eof_elapsed:?}, reconn={reconn_gap:?})"
    );
}
