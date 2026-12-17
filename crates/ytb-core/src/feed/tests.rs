use super::*;

const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015"
  xmlns:media="http://search.yahoo.com/mrss/"
  xmlns="http://www.w3.org/2005/Atom">
  <link rel="self" href="http://www.youtube.com/feeds/videos.xml?channel_id=UCXuqSBlHAE6Xw-yeJA0Tunw"/>
  <id>yt:channel:UCXuqSBlHAE6Xw-yeJA0Tunw</id>
  <yt:channelId>UCXuqSBlHAE6Xw-yeJA0Tunw</yt:channelId>
  <title>Linus Tech Tips</title>
  <link rel="alternate" href="https://www.youtube.com/channel/UCXuqSBlHAE6Xw-yeJA0Tunw"/>
  <icon>https://yt3.example/icon.jpg</icon>
  <author>
<name>Linus Tech Tips</name>
<uri>https://www.youtube.com/channel/UCXuqSBlHAE6Xw-yeJA0Tunw</uri>
  </author>
  <published>2013-11-25T17:58:16+00:00</published>
  <entry>
<id>yt:video:dQw4w9WgXcQ</id>
<yt:videoId>dQw4w9WgXcQ</yt:videoId>
<yt:channelId>UCXuqSBlHAE6Xw-yeJA0Tunw</yt:channelId>
<title>テスト動画1</title>
<link rel="alternate" href="https://www.youtube.com/watch?v=dQw4w9WgXcQ"/>
<author><name>Linus Tech Tips</name></author>
<published>2026-10-06T12:00:00+00:00</published>
<updated>2026-10-06T13:00:00+00:00</updated>
<media:group>
  <media:title>テスト動画1</media:title>
  <media:thumbnail url="https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg" width="480" height="360"/>
</media:group>
  </entry>
  <entry>
<id>yt:video:abc123def45</id>
<yt:videoId>abc123def45</yt:videoId>
<yt:channelId>UCXuqSBlHAE6Xw-yeJA0Tunw</yt:channelId>
<title>テスト動画2</title>
<published>2026-10-05T00:00:00+00:00</published>
<updated>2026-10-05T00:00:00+00:00</updated>
  </entry>
</feed>"#;

#[test]
fn parse_atom_extracts_entries() {
    let feed = parse_atom(SAMPLE).unwrap();
    assert_eq!(feed.channel_id, "UCXuqSBlHAE6Xw-yeJA0Tunw");
    assert_eq!(feed.channel_title, "Linus Tech Tips");
    assert_eq!(feed.entries.len(), 2);
    let e = &feed.entries[0];
    assert_eq!(e.video_id, "dQw4w9WgXcQ");
    assert_eq!(e.title, "テスト動画1");
    assert_eq!(e.published_at.as_deref(), Some("2026-10-06T12:00:00+00:00"));
    assert_eq!(
        e.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
    );
    // media:group が無いエントリはサムネイルなし
    assert!(feed.entries[1].thumbnail_url.is_none());
}

#[test]
fn parse_atom_rejects_non_feed() {
    assert!(parse_atom("<html></html>").is_err());
    assert!(parse_atom("not xml").is_err());
}

/// golden fixture: 実際に取得した YouTube チャンネル RSS（技術方針 O）。
/// この実応答ではフィード直下の yt:channelId が `UC` プレフィックスなしで
/// 返っているのに対し、entry 直下は `UC` 付き — その差異の回帰テスト。
#[test]
fn parse_atom_golden_fixture() {
    let xml = include_str!("../../tests/fixtures/youtube_channel_feed.xml");
    let feed = parse_atom(xml).unwrap();
    assert_eq!(feed.channel_id, "UCXuqSBlHAE6Xw-yeJA0Tunw");
    assert_eq!(feed.channel_title, "Linus Tech Tips");
    assert!(!feed.entries.is_empty());
    assert!(feed
        .entries
        .iter()
        .all(|e| !e.video_id.is_empty() && !e.title.is_empty()));
    // サムネイルは許可ホスト（ytimg.com / ggpht.com）のみ採用される
    assert!(feed
        .entries
        .iter()
        .filter_map(|e| e.thumbnail_url.as_deref())
        .all(is_allowed_thumbnail));
}

#[test]
fn parse_atom_normalizes_published_at_to_utc() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns="http://www.w3.org/2005/Atom">
  <yt:channelId>UCXuqSBlHAE6Xw-yeJA0Tunw</yt:channelId>
  <entry>
    <yt:videoId>vid_zulu001</yt:videoId>
    <title>Zulu</title>
    <published>2026-10-01T00:00:00.456Z</published>
  </entry>
  <entry>
    <yt:videoId>vid_jst0001</yt:videoId>
    <title>JST</title>
    <published>2026-10-01T09:00:00+09:00</published>
  </entry>
  <entry>
    <yt:videoId>vid_pdt0001</yt:videoId>
    <title>PDT</title>
    <published>2026-09-30T17:00:00-07:00</published>
  </entry>
  <entry>
    <yt:videoId>vid_lowz001</yt:videoId>
    <title>LowerZ</title>
    <published>2026-10-01T00:00:00z</published>
  </entry>
  <entry>
    <yt:videoId>vid_bad0001</yt:videoId>
    <title>InvalidPublished</title>
    <published>not-a-timestamp</published>
  </entry>
</feed>"#;
    let feed = parse_atom(xml).unwrap();
    assert_eq!(feed.entries.len(), 5);
    for entry in &feed.entries[..4] {
        assert_eq!(
            entry.published_at.as_deref(),
            Some("2026-10-01T00:00:00+00:00"),
            "{}",
            entry.video_id
        );
    }
    assert_eq!(feed.entries[4].published_at, None);
}

#[test]
fn normalize_channel_id_restores_uc_prefix() {
    assert_eq!(
        normalize_channel_id("XuqSBlHAE6Xw-yeJA0Tunw"),
        "UCXuqSBlHAE6Xw-yeJA0Tunw"
    );
    assert_eq!(
        normalize_channel_id("UCXuqSBlHAE6Xw-yeJA0Tunw"),
        "UCXuqSBlHAE6Xw-yeJA0Tunw"
    );
}

#[test]
fn thumbnail_rejects_foreign_origin() {
    assert!(is_allowed_thumbnail(
        "https://i.ytimg.com/vi/abc/hqdefault.jpg"
    ));
    assert!(is_allowed_thumbnail("https://yt3.ggpht.com/abc/photo.jpg"));
    assert!(!is_allowed_thumbnail("https://evil.example/x.png"));
    assert!(!is_allowed_thumbnail(
        "http://i.ytimg.com/vi/abc/hqdefault.jpg"
    ));
}

#[test]
fn next_interval_grows_on_idle() {
    let d = next_interval(BASE_INTERVAL, 0, false);
    assert_eq!(d, Duration::from_secs(22 * 60 + 30)); // 15 * 1.5
    let d = next_interval(IDLE_MAX, 0, false);
    assert_eq!(d, IDLE_MAX);
}

#[test]
fn next_interval_resets_on_new() {
    assert_eq!(next_interval(IDLE_MAX, 0, true), BASE_INTERVAL);
}

#[test]
fn feed_show_shorts_enabled_values() {
    for on in ["on", "true", "1", "yes", "ON", " on "] {
        assert!(
            feed_show_shorts_enabled(Some(on.to_string())),
            "{on} は表示"
        );
    }
    for off in ["off", "false", "0", "no", "", "invalid"] {
        assert!(
            !feed_show_shorts_enabled(Some(off.to_string())),
            "{off} は非表示"
        );
    }
    assert!(!feed_show_shorts_enabled(None));
}

/// DB-NT-01: `feed.notify_new` の解釈（FR-58、仕様決定 CI）。
/// on 系の値だけデスクトップ通知を許可し、未設定・その他の値は
/// 既定の off（通知しない）。通知は新着検出（count > 0）のときだけ
/// 出すため、off 判定の網羅が通知抑止の条件になる。
#[test]
fn feed_notify_new_enabled_values() {
    for on in ["on", "true", "1", "yes", "ON", " on "] {
        assert!(
            feed_notify_new_enabled(Some(on.to_string())),
            "{on} は通知する"
        );
    }
    for off in ["off", "false", "0", "no", "", "invalid"] {
        assert!(
            !feed_notify_new_enabled(Some(off.to_string())),
            "{off} は通知しない"
        );
    }
    assert!(!feed_notify_new_enabled(None));
}

/// DB-NT-02: `feed.auto_read_played` の解釈（FR-64、仕様決定 CO）。
/// 受理集合は `feed.notify_new` と同じ on 系のみで、未設定・
/// その他の値は既定の off。
#[test]
fn feed_auto_read_played_enabled_values() {
    for on in ["on", "true", "1", "yes", "ON", " on "] {
        assert!(
            feed_auto_read_played_enabled(Some(on.to_string())),
            "{on} は自動既読あり"
        );
    }
    for off in ["off", "false", "0", "no", "", "invalid"] {
        assert!(
            !feed_auto_read_played_enabled(Some(off.to_string())),
            "{off} は自動既読なし"
        );
    }
    assert!(!feed_auto_read_played_enabled(None));
}

/// DB-NT-03: `feed.auto_read_days` の解釈（FR-64、仕様決定 CO）。
/// 1 以上の整数だけを経過日数として受理し、未設定・空・非数・
/// 0 以下・小数は 0（無効）へ正規化する。
#[test]
fn feed_auto_read_days_values() {
    assert_eq!(feed_auto_read_days(None), 0);
    for invalid in ["", "0", "-3", "abc", "2.5", "1e3"] {
        assert_eq!(
            feed_auto_read_days(Some(invalid.to_string())),
            0,
            "{invalid} は無効"
        );
    }
    assert_eq!(feed_auto_read_days(Some("7".to_string())), 7);
    assert_eq!(feed_auto_read_days(Some(" 30 ".to_string())), 30);
}

#[test]
fn next_interval_backs_off_on_failures() {
    assert_eq!(next_interval(BASE_INTERVAL, 1, false), FAIL_BASE);
    assert_eq!(
        next_interval(BASE_INTERVAL, 2, false),
        Duration::from_secs(600)
    );
    assert_eq!(
        next_interval(BASE_INTERVAL, 3, false),
        Duration::from_secs(1200)
    );
    assert_eq!(next_interval(BASE_INTERVAL, 10, false), FAIL_MAX);
}

/// P2A-03: `FeedPoller` の 0 件無期限待機、0→1 件追加での即時起床、および上限スリープ（15 分）到達を決定論的に検証する。
#[tokio::test(start_paused = true)]
async fn p2a_03_feed_poller_idle_wake_and_max_sleep_cap() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let poller = FeedPoller::new_test(db.clone());
    let shutdown = ShutdownToken::new();
    let handle = tokio::spawn(poller.clone().run(shutdown.clone()));

    // 初回周回を完了させ、0 件無期限待機へ入らせる
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 0);
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 0);

    // 0 件時は 2 時間進めても 1 回も起床しない
    tokio::time::advance(Duration::from_secs(2 * 3600)).await;
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 0);

    // 0 件 -> 1 件追加 + wake_now() で即時起床してポーリングされる
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: "UCp2a030000000000000001",
        title: "Test Ch",
        thumbnail_url: None,
        category_id: None,
        entries: &[],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    poller.wake_now();
    tokio::task::yield_now().await;
    assert_eq!(poller.test_wake_count.load(Ordering::SeqCst), 1);
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 1);

    // 次回予定を 60 分後（> MAX_SLEEP 15 分）に設定し、上限スリープ到達を検証する
    {
        let mut sched = lock(&poller.sched);
        let entry = sched
            .entry("UCp2a030000000000000001".to_string())
            .or_default();
        entry.next_at = Instant::now() + Duration::from_secs(60 * 60);
    }
    poller.wake_now();
    tokio::task::yield_now().await;
    let wakes_after_rearm = poller.test_wake_count.load(Ordering::SeqCst);

    // 14 分 59 秒時点ではまだ起床しない
    tokio::time::advance(MAX_SLEEP - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        poller.test_wake_count.load(Ordering::SeqCst),
        wakes_after_rearm
    );

    // 残り 1 秒進めて上限 15 分に到達すると起床する
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        poller.test_wake_count.load(Ordering::SeqCst),
        wakes_after_rearm + 1
    );

    shutdown.cancel();
    handle.await.unwrap();
}

/// B-3 回帰テスト: RSS 応答が 4 MiB 上限を超える場合は `FeedError::ResponseTooLarge` を返す。
#[tokio::test]
async fn fetch_feed_rejects_oversized_response() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4194305\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });

    let clients = crate::util::http::HttpClients::new().unwrap();
    let err = match fetch_feed_from_url(
        &clients.standard,
        &format!("http://{addr}/feeds/videos.xml"),
        "UCtest000000000000000001",
        None,
        None,
    )
    .await
    {
        Ok(_) => panic!("expected ResponseTooLarge error"),
        Err(e) => e,
    };
    assert!(matches!(
        err,
        FeedError::ResponseTooLarge {
            limit: MAX_FEED_BODY_BYTES
        }
    ));
}

/// B-10 回帰テスト: `channel_get` の一時 DB `Err` 時に `sched` を削除せず `next_at` を
/// `DB_RETRY_WAIT` 先送りし、`next_sleep_duration` が 0 ビジーループにならないことを検証する。
#[tokio::test(start_paused = true)]
async fn b10_feed_db_err_defers_next_at_and_avoids_busy_loop() {
    use std::sync::atomic::Ordering;

    let db = Db::connect_in_memory().unwrap();
    let ch = "UCb10feed000000000000001";
    db.feed_subscribe(&crate::db::SubscribeArgs {
        channel_id: ch,
        title: "Test Ch",
        thumbnail_url: None,
        category_id: None,
        entries: &[],
        etag: None,
        last_modified: None,
    })
    .unwrap();

    let poller = FeedPoller::new_test(db);
    poller.test_fail_channel_get.store(true, Ordering::SeqCst);

    // 失敗時は sched へエントリを保持したまま next_at を DB_RETRY_WAIT へ先送りする
    poller.poll_due().await;
    assert_eq!(poller.test_poll_count.load(Ordering::SeqCst), 0);
    assert!(lock(&poller.sched).contains_key(ch));
    let wait = poller
        .next_sleep_duration(Instant::now())
        .expect("target should still be scheduled");
    assert!(
        wait > Duration::from_secs(20) && wait <= DB_RETRY_WAIT,
        "expected deferred wait around DB_RETRY_WAIT, got {wait:?}"
    );
}
