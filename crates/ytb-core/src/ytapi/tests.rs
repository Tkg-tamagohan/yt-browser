use super::*;
use crate::util::{iso8601_ms, iso_utc, parse_iso8601_duration};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockReply {
    status: u16,
    body: String,
    delay: Duration,
}

#[derive(Clone)]
struct RecordedReq {
    request_line: String,
    headers_lower: String,
}

async fn spawn_mock_server(replies: Vec<MockReply>) -> (String, Arc<StdMutex<Vec<RecordedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(StdMutex::new(Vec::new()));
    let rec_clone = Arc::clone(&recorded);
    let queue = Arc::new(StdMutex::new(std::collections::VecDeque::from(replies)));

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let rec = Arc::clone(&rec_clone);
            let q = Arc::clone(&queue);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut raw = Vec::new();
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw).to_string();
                let request_line = text.lines().next().unwrap_or_default().to_string();
                rec.lock().unwrap().push(RecordedReq {
                    request_line,
                    headers_lower: text.to_ascii_lowercase(),
                });

                let reply = q.lock().unwrap().pop_front().unwrap_or(MockReply {
                    status: 200,
                    body: r#"{"items":[]}"#.to_string(),
                    delay: Duration::ZERO,
                });
                if !reply.delay.is_zero() {
                    tokio::time::sleep(reply.delay).await;
                }
                let reason = match reply.status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reason,
                    reply.body.len(),
                    reply.body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

/// DB-YA-01: HTTP 衛生規約（`X-Goog-Api-Key` ヘッダのみを使用し `?key=` クエリを付けない、
/// `Debug` 出力がキー値を伏せる、`reqwest::Error::without_url()` が URL を落とす）を検証する。
#[tokio::test]
async fn http_hygiene_header_only_debug_redacted_and_without_url() {
    let secret = "AIzaSyHYGIENE_01";
    let (base, recorded) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: r#"{"items":[{"id":"dQw4w9WgXcQ"}]}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;

    let api = YtApi::with_test_base_url(Some(secret.to_string()), base);
    let dbg = format!("{api:?}");
    assert!(!dbg.contains(secret), "Debug leaked API key: {dbg}");
    assert!(dbg.contains("<redacted>"), "{dbg}");

    let out = api.test_connection(None).await;
    assert!(out.ok, "{out:?}");

    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(
            !reqs[0].request_line.contains("key="),
            "query leaked key: {}",
            reqs[0].request_line
        );
        assert!(
            reqs[0]
                .headers_lower
                .contains(&format!("x-goog-api-key: {}", secret.to_ascii_lowercase())),
            "missing X-Goog-Api-Key header: {}",
            reqs[0].headers_lower
        );
    }

    // 接続不能ポートへ送った通信エラーでも URL（クエリ含む）がエラー表示に含まれない
    let dead_api = YtApi::with_test_base_url(Some(secret.to_string()), "http://127.0.0.1:1");
    let err = dead_api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("127.0.0.1:1"), "without_url failed: {msg}");
    assert!(!msg.contains(secret), "error leaked key: {msg}");
}

/// DB-YA-02: `400 keyInvalid` / `401` / `403 keyExpired|accessNotConfigured|ipRefererBlocked` で
/// `key_invalid` がラッチされ、`on_key_changed` はトリム後キー文字列が実際に変化した時だけ
/// ラッチと遮断器と `session_epoch` をリセットすることを検証する。
#[tokio::test]
async fn key_invalid_latch_and_hot_reload_only_on_trimmed_change() {
    let cases = [
        (400, r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#),
        (
            400,
            r#"{"error":{"errors":[{"reason":"badRequest"}],"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID"}]}}"#,
        ),
        (401, r#"{"error":{"errors":[{"reason":"authError"}]}}"#),
        (403, r#"{"error":{"errors":[{"reason":"keyExpired"}]}}"#),
        (
            403,
            r#"{"error":{"errors":[{"reason":"accessNotConfigured"}]}}"#,
        ),
        (
            403,
            r#"{"error":{"errors":[{"reason":"ipRefererBlocked"}]}}"#,
        ),
    ];

    for (status, body) in cases {
        let (base, recorded) = spawn_mock_server(vec![MockReply {
            status,
            body: body.to_string(),
            delay: Duration::ZERO,
        }])
        .await;
        let api = YtApi::with_test_base_url(Some("  AIzaSyKEY_A  ".to_string()), base);
        let err = api
            .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
            .await
            .unwrap_err();
        assert!(
            matches!(err, YtApiError::KeyInvalid),
            "case {status}: {err}"
        );
        assert_eq!(api.status().state, YtApiAvailability::KeyInvalid);
        assert!(!api.can_use(QuotaBucket::Shared));

        // 既にラッチ済みのため追加の HTTP リクエストは発火しない
        let err2 = api
            .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
            .await
            .unwrap_err();
        assert!(matches!(err2, YtApiError::KeyInvalid));
        assert_eq!(recorded.lock().unwrap().len(), 1);

        let epoch_before = lock(&api.state).session_epoch;
        // 空白違いの同一キーではリセットされない
        api.on_key_changed(Some("AIzaSyKEY_A"));
        assert_eq!(api.status().state, YtApiAvailability::KeyInvalid);
        assert_eq!(lock(&api.state).session_epoch, epoch_before);

        // 別キーへ変更したときだけリセットされる
        api.on_key_changed(Some("AIzaSyKEY_B"));
        assert_eq!(api.status().state, YtApiAvailability::Active);
        assert!(api.can_use(QuotaBucket::Shared));
        assert_eq!(lock(&api.state).session_epoch, epoch_before + 1);
    }
}

/// DB-YA-03: 共通枠（`shared_quota_until`）と検索枠（`search_quota_until`）が独立した
/// サーキットブレーカーとして動作し、一方の枯渇が他方を遮断しないこと、および期限到来で解除されることを検証する。
#[tokio::test]
async fn dual_quota_breakers_are_independent_and_expire() {
    let quota_body = r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string();
    let (base, _) = spawn_mock_server(vec![
        MockReply {
            status: 403,
            body: quota_body.clone(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"dQw4w9WgXcQ"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyQUOTA_TEST".to_string()), base);
    let err = api
        .get_json(QuotaBucket::Search, "/search", &[("part", "snippet")])
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        YtApiError::QuotaExhausted(QuotaBucket::Search)
    ));

    let st = api.status();
    assert_eq!(st.state, YtApiAvailability::SearchQuota);
    assert!(st.search_quota_exhausted);
    assert!(!st.shared_quota_exhausted);
    assert!(st.search_reset_ms.is_some());
    assert!(st.shared_reset_ms.is_none());

    // Search 枠枯渇中でも Shared 枠は利用可能
    assert!(!api.can_use(QuotaBucket::Search));
    assert!(api.can_use(QuotaBucket::Shared));
    let ok = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await;
    assert!(ok.is_ok(), "{ok:?}");

    // リセット時刻を過ぎると Search 枠が遅延クリアされる
    let reset_sec = lock(&api.state).search_quota_until_sec.unwrap();
    assert!(api.can_use_at(QuotaBucket::Search, reset_sec));
    assert_eq!(api.status_at(reset_sec).state, YtApiAvailability::Active);

    // 逆に Shared 枠を枯渇させても Search 枠は独立して利用可能
    let (base2, _) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: quota_body,
        delay: Duration::ZERO,
    }])
    .await;
    let api2 = YtApi::with_test_base_url(Some("AIzaSyQUOTA_TEST2".to_string()), base2);
    let err2 = api2
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(
        err2,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert_eq!(api2.status().state, YtApiAvailability::SharedQuota);
    assert!(!api2.can_use(QuotaBucket::Shared));
    assert!(api2.can_use(QuotaBucket::Search));
}

/// DB-YA-04: `next_la_midnight_plus_60s` が冬時間（PST）、夏時間（PDT）、
/// 3 月第 2 日曜の春切替日、11 月第 1 日曜の秋切替日で正しく次回 `00:00 America/Los_Angeles (+60s)` を返すことを検証する。
#[test]
fn la_midnight_reset_handles_us_dst_boundaries() {
    // 冬時間 (PST = UTC-8): 2026-01-15 12:00:00 UTC (= 2026-01-15 04:00 PST)
    // -> 次回 LA 00:01 PST = 2026-01-16 08:01:00 UTC
    let jan = iso8601_ms("2026-01-15T12:00:00Z").unwrap() / 1_000;
    assert_eq!(
        iso_utc(next_la_midnight_plus_60s(jan) * 1_000),
        "2026-01-16T08:01:00+00:00"
    );

    // 夏時間 (PDT = UTC-7): 2026-07-15 12:00:00 UTC (= 2026-07-15 05:00 PDT)
    // -> 次回 LA 00:01 PDT = 2026-07-16 07:01:00 UTC
    let jul = iso8601_ms("2026-07-15T12:00:00Z").unwrap() / 1_000;
    assert_eq!(
        iso_utc(next_la_midnight_plus_60s(jul) * 1_000),
        "2026-07-16T07:01:00+00:00"
    );

    // 2026-03-08 は 3 月第 2 日曜（春切替日）: 09:00 UTC = 01:00 PST
    // -> 翌日 2026-03-09 00:01 PDT = 2026-03-09 07:01:00 UTC
    let mar_dst = iso8601_ms("2026-03-08T09:00:00Z").unwrap() / 1_000;
    assert_eq!(
        iso_utc(next_la_midnight_plus_60s(mar_dst) * 1_000),
        "2026-03-09T07:01:00+00:00"
    );

    // 2026-03-07 20:00 PST (= 2026-03-08 04:00 UTC) -> 翌日 2026-03-08 00:01 PST = 08:01 UTC
    let mar_pre = iso8601_ms("2026-03-08T04:00:00Z").unwrap() / 1_000;
    assert_eq!(
        iso_utc(next_la_midnight_plus_60s(mar_pre) * 1_000),
        "2026-03-08T08:01:00+00:00"
    );

    // 2026-11-01 は 11 月第 1 日曜（秋切替日）: 08:00 UTC = 01:00 PDT
    // -> 翌日 2026-11-02 00:01 PST = 2026-11-02 08:01:00 UTC
    let nov_dst = iso8601_ms("2026-11-01T08:00:00Z").unwrap() / 1_000;
    assert_eq!(
        iso_utc(next_la_midnight_plus_60s(nov_dst) * 1_000),
        "2026-11-02T08:01:00+00:00"
    );
}

/// DB-YA-05: `429` / `5xx` が `30s -> 60s -> 300s` のクールダウンを取り、
/// `200` 成功で streak がリセットされること、および `404` が遮断器もクールダウンも開かないことを検証する。
#[tokio::test]
async fn transient_cooldown_steps_and_404_non_breaker() {
    let (base, _) = spawn_mock_server(vec![
        MockReply {
            status: 404,
            body: r#"{"error":{"code":404}}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 429,
            body: "rate limit".to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 503,
            body: "unavailable".to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 500,
            body: "internal".to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyTRANSIENT".to_string()), base);

    // 404 は非遮断
    let err404 = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(err404, YtApiError::NotFound));
    assert!(api.can_use(QuotaBucket::Shared));
    assert_eq!(lock(&api.state).transient_streak, 0);

    // 1 回目 (429): +30s
    let t0 = now_utc_sec();
    let err1 = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(err1, YtApiError::Status(429)));
    {
        let st = lock(&api.state);
        assert_eq!(st.transient_streak, 1);
        let until = st.transient_cooldown_until_sec.unwrap();
        assert!(
            (t0 + 29..=t0 + 35).contains(&until),
            "until={until}, t0={t0}"
        );
    }
    assert!(!api.can_use(QuotaBucket::Shared));

    // クールダウン期限をクリアして 2 回目 (503): +60s
    lock(&api.state).transient_cooldown_until_sec = None;
    let t1 = now_utc_sec();
    let err2 = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(err2, YtApiError::Status(503)));
    {
        let st = lock(&api.state);
        assert_eq!(st.transient_streak, 2);
        let until = st.transient_cooldown_until_sec.unwrap();
        assert!(
            (t1 + 59..=t1 + 65).contains(&until),
            "until={until}, t1={t1}"
        );
    }

    // クールダウン期限をクリアして 3 回目 (500): +300s
    lock(&api.state).transient_cooldown_until_sec = None;
    let t2 = now_utc_sec();
    let err3 = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(err3, YtApiError::Status(500)));
    {
        let st = lock(&api.state);
        assert_eq!(st.transient_streak, 3);
        let until = st.transient_cooldown_until_sec.unwrap();
        assert!(
            (t2 + 299..=t2 + 305).contains(&until),
            "until={until}, t2={t2}"
        );
    }

    // 200 成功で streak とクールダウンがリセットされる
    lock(&api.state).transient_cooldown_until_sec = None;
    assert!(api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .is_ok());
    assert_eq!(lock(&api.state).transient_streak, 0);
    assert!(lock(&api.state).transient_cooldown_until_sec.is_none());
}

/// DB-YA-06: `parse_iso8601_duration` がライブ用 `"P0D"` / `"PT0S"` および `"P#DT#H#M#S"` を解釈し、
/// 空形式・日付単位 `Y`/`M`/`W`・負数・逆順・オーバーフローを拒否することを検証する。
#[test]
fn parse_iso8601_duration_valid_and_invalid() {
    assert_eq!(parse_iso8601_duration("P0D"), Some(0));
    assert_eq!(parse_iso8601_duration("PT0S"), Some(0));
    assert_eq!(parse_iso8601_duration("P0DT0H0M0S"), Some(0));
    assert_eq!(parse_iso8601_duration("PT45S"), Some(45));
    assert_eq!(parse_iso8601_duration("PT15M33S"), Some(933));
    assert_eq!(parse_iso8601_duration("PT1H"), Some(3_600));
    assert_eq!(parse_iso8601_duration("P2D"), Some(172_800));
    assert_eq!(parse_iso8601_duration("P1DT2H3M4S"), Some(93_784));
    assert_eq!(parse_iso8601_duration("P1DT2S"), Some(86_402));

    for invalid in [
        "",
        "P",
        "PT",
        "P1DT",
        "15M33S",
        "P1Y",
        "P1M",
        "P1W",
        "P1Y2D",
        "PT-5S",
        "-PT5S",
        "PT5S10M",
        "PT1H2H",
        "PT1.5S",
        "PT15M33",
        "P999999999999999999D",
    ] {
        assert_eq!(
            parse_iso8601_duration(invalid),
            None,
            "expected None for {invalid:?}"
        );
    }
}

/// DB-YA-07: `test_connection` が `GET /videos?part=id&id=dQw4w9WgXcQ`（1 unit）を送り、
/// 未保存の候補キーテストでは保存済みキー状態を汚さず、保存済みキーの失敗時は
/// キー値を漏らさず `YtApiStatus` へ反映することを検証する。
#[tokio::test]
async fn test_connection_isolated_candidate_and_saved_key_outcomes() {
    let saved_key = "AIzaSySAVED_VALID_KEY";
    let candidate_bad = "AIzaSyCANDIDATE_BAD_KEY";
    let (base, recorded) = spawn_mock_server(vec![
        MockReply {
            status: 400,
            body: r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"dQw4w9WgXcQ"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 401,
            body: "unauthorized".to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some(saved_key.to_string()), base);

    // 未保存の不正候補キーをテストしても保存済みキーは Active のまま
    let cand_res = api.test_connection(Some(candidate_bad)).await;
    assert!(!cand_res.ok);
    let cand_reason = cand_res.reason.unwrap();
    assert!(!cand_reason.contains(candidate_bad), "{cand_reason}");
    assert_eq!(api.status().state, YtApiAvailability::Active);

    // 保存済みキーのテスト成功
    let ok_res = api.test_connection(None).await;
    assert!(ok_res.ok, "{ok_res:?}");
    assert!(ok_res.reason.is_none());

    // 保存済みキー（一致する文字列経由）で 401 が返ると KeyInvalid が記録され、キー文字列は漏れない
    let fail_res = api.test_connection(Some(saved_key)).await;
    assert!(!fail_res.ok);
    let fail_reason = fail_res.reason.unwrap();
    assert!(!fail_reason.contains(saved_key), "{fail_reason}");
    assert_eq!(api.status().state, YtApiAvailability::KeyInvalid);

    // リクエストパス検証
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        for req in reqs.iter() {
            assert!(
                req.request_line
                    .starts_with("GET /videos?part=id&id=dQw4w9WgXcQ "),
                "{}",
                req.request_line
            );
        }
    }

    // 未設定キーはネットワーク呼び出しなしで即失敗
    let unset_api = YtApi::new(None);
    let unset_res = unset_api.test_connection(None).await;
    assert!(!unset_res.ok);
    assert_eq!(unset_api.status().state, YtApiAvailability::Unset);
}

/// DB-YA-08: `iso8601_ms` / `iso_utc` の `+00:00` 正規化とタイムアウト時のフォールバック安全性を検証する。
#[tokio::test]
async fn iso_normalization_and_client_timeout() {
    let ms = iso8601_ms("2026-05-01T21:00:00.750+09:00").unwrap();
    assert_eq!(iso_utc(ms), "2026-05-01T12:00:00+00:00");
    assert_eq!(
        iso8601_ms("2026-05-01T12:00:00Z").map(iso_utc).as_deref(),
        Some("2026-05-01T12:00:00+00:00")
    );

    let key = "AIzaSyTIMEOUT_KEY";
    let (base, _) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: r#"{"items":[]}"#.to_string(),
        delay: Duration::from_millis(350),
    }])
    .await;
    let api = YtApi::with_test_base_url(Some(key.to_string()), base)
        .with_test_timeouts(Duration::from_millis(100), Duration::from_millis(100));

    let out = api.test_connection(None).await;
    assert!(!out.ok);
    let reason = out.reason.unwrap();
    assert!(!reason.contains(key), "{reason}");
    assert!(lock(&api.state).transient_streak >= 1);

    // ヘッダー到着後に本文受信でタイムアウト・中途切断した場合も、
    // 日次クォータ超過に化けず一過性失敗（YtApiError::Http）となる
    for (status_line, truncate_immediately) in [
        ("200 OK", false),
        ("403 Forbidden", false),
        ("403 Forbidden", true),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_owned = status_line.to_string();
        let body_started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let body_started_srv = std::sync::Arc::clone(&body_started);
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 {status_owned}\r\nContent-Type: application/json\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{{\"error\":"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.flush().await;
                body_started_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                if !truncate_immediately {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                let _ = stream.shutdown().await;
            }
        });

        let body_api = YtApi::with_test_base_url(Some(key.to_string()), format!("http://{addr}"))
            .with_test_timeouts(Duration::from_millis(100), Duration::from_millis(100));
        let err = body_api
            .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
            .await
            .unwrap_err();
        assert!(
            body_started.load(std::sync::atomic::Ordering::SeqCst),
            "server did not reach body phase: {status_line}"
        );
        match &err {
            YtApiError::Http(e) => {
                if truncate_immediately {
                    assert!(
                        e.is_body() || e.is_decode(),
                        "expected body read/decode error, got: {e}"
                    );
                    assert!(!e.is_timeout(), "unexpected timeout on EOF: {e}");
                } else {
                    assert!(e.is_timeout(), "expected body timeout error, got: {e}");
                }
            }
            other => panic!("expected YtApiError::Http for {status_line}, got: {other:?}"),
        }
        assert_eq!(
            body_api.status().state,
            YtApiAvailability::Active,
            "body error must not trip quota breaker: {status_line}"
        );
        let st = lock(&body_api.state);
        assert!(st.shared_quota_until_sec.is_none());
        assert!(st.transient_streak >= 1);
        assert!(st.transient_cooldown_until_sec.is_some());
    }
}

/// DB-YA-09: `videos_list` が空入力を無通信で処理し、重複除去と 50 件チャンク分割を行って全件を返すことを検証する。
#[tokio::test]
async fn videos_list_dedup_and_50_item_chunking() {
    let key = "AIzaSyVIDEOS_BATCH_09";
    let make_item = |id: &str| {
        format!(
            r#"{{"id":"{id}","snippet":{{"title":"Title {id}","channelId":"UC000000000000000000001","channelTitle":"CH","publishedAt":"2026-11-27T10:00:00Z","description":"desc {id}","liveBroadcastContent":"none"}},"contentDetails":{{"duration":"PT3M20S"}}}}"#
        )
    };
    let chunk1: Vec<String> = (0..50).map(|i| make_item(&format!("vid_{i:03}"))).collect();
    let chunk2: Vec<String> = (50..55)
        .map(|i| make_item(&format!("vid_{i:03}")))
        .collect();
    let (base, recorded) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, chunk1.join(",")),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, chunk2.join(",")),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some(key.to_string()), base);

    // 空配列・空白のみは通信 0 回
    let empty = api.videos_list(&["", "   "]).await.unwrap();
    assert!(empty.is_empty());
    assert_eq!(recorded.lock().unwrap().len(), 0);

    // 重複・空白混在の 55 件を 50 + 5 の 2 回で取得
    let mut ids: Vec<String> = (0..55).map(|i| format!("vid_{i:03}")).collect();
    ids.push("vid_000".to_string());
    ids.push(" vid_054 ".to_string());
    ids.push("   ".to_string());

    let map = api.videos_list(&ids).await.unwrap();
    assert_eq!(map.len(), 55);
    assert_eq!(map["vid_000"].video_ref.title, "Title vid_000");
    assert_eq!(map["vid_054"].duration_sec, Some(200));

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0]
        .request_line
        .contains("part=snippet%2CcontentDetails%2CliveStreamingDetails%2Cstatistics"));
    assert!(reqs[0]
        .headers_lower
        .contains(&format!("x-goog-api-key: {key}").to_ascii_lowercase()));
    assert!(!reqs[0].request_line.contains("key="));
    // 50 ID（%2C 49 個）と 5 ID（%2C 4 個）の 2 リクエストに分かれる（並列実行のため順序は不問）
    let mut comma_counts: Vec<usize> = reqs
        .iter()
        .map(|req| {
            req.request_line
                .split("id=")
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .matches("%2C")
                .count()
        })
        .collect();
    comma_counts.sort_unstable();
    assert_eq!(comma_counts, vec![4, 49]);
}

/// DB-YA-10: `videos_list` が `publishedAt` を `+00:00` へ正規化し、`duration_sec`・サムネイル優先順・説明文を正しく変換することを検証する。
#[tokio::test]
async fn videos_list_normalizes_timestamps_duration_and_thumbnails() {
    let body = r#"{
        "items": [
            {
                "id": "norm_vid_01",
                "snippet": {
                    "title": "  Normal Video  ",
                    "channelId": "UCnorm00000000000000001",
                    "channelTitle": "Norm CH",
                    "publishedAt": "2026-11-27T21:05:09.123+09:00",
                    "description": "hello world",
                    "liveBroadcastContent": "none",
                    "thumbnails": {
                        "default": {"url": "https://i.ytimg.com/vi/norm_vid_01/default.jpg"},
                        "high": {"url": "https://i.ytimg.com/vi/norm_vid_01/hqdefault.jpg"},
                        "maxres": {"url": "https://i.ytimg.com/vi/norm_vid_01/maxresdefault.jpg"}
                    }
                },
                "contentDetails": {"duration": "PT1H2M3S"}
            },
            {
                "id": "norm_vid_02",
                "snippet": {
                    "title": "Fallback Thumb",
                    "publishedAt": "2026-11-27T12:00:00Z",
                    "liveBroadcastContent": "none"
                },
                "contentDetails": {"duration": "P1DT0S"}
            }
        ]
    }"#;
    let (base, _) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: body.to_string(),
        delay: Duration::ZERO,
    }])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyNORM_10".to_string()), base);
    let map = api
        .videos_list(&["norm_vid_01", "norm_vid_02"])
        .await
        .unwrap();

    let v1 = &map["norm_vid_01"];
    assert_eq!(v1.video_ref.title, "Normal Video");
    assert_eq!(
        v1.video_ref.channel_id.as_deref(),
        Some("UCnorm00000000000000001")
    );
    assert_eq!(v1.video_ref.channel_title.as_deref(), Some("Norm CH"));
    assert_eq!(
        v1.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/norm_vid_01/maxresdefault.jpg")
    );
    assert_eq!(
        v1.meta.published_at.as_deref(),
        Some("2026-11-27T12:05:09+00:00")
    );
    assert_eq!(v1.meta.description, "hello world");
    assert_eq!(v1.duration_sec, Some(3723));
    assert_eq!(v1.meta.is_live_content, Some(false));
    assert_eq!(v1.classify_kind_for_initial("video"), None);

    let v2 = &map["norm_vid_02"];
    assert_eq!(
        v2.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/norm_vid_02/hqdefault.jpg")
    );
    assert_eq!(
        v2.meta.published_at.as_deref(),
        Some("2026-11-27T12:00:00+00:00")
    );
    assert_eq!(v2.duration_sec, Some(86_400));
}

/// DB-YA-11: ガード 4（`P0D`/`PT0S` は `live`、尺 > 0 は `premiere`、尺欠落ライブ中は `live`、`actualEndTime` 時は `is_live_content = None` と `premiere` 保護）を検証する。
#[tokio::test]
async fn videos_list_guard4_live_premiere_and_ended_preservation() {
    let body = r#"{
        "items": [
            {
                "id": "live_p0d",
                "snippet": {"title": "Live P0D", "liveBroadcastContent": "live"},
                "contentDetails": {"duration": "P0D"},
                "liveStreamingDetails": {"actualStartTime": "2026-11-27T10:00:00Z"}
            },
            {
                "id": "live_nodur",
                "snippet": {"title": "Live NoDur", "liveBroadcastContent": "live"},
                "liveStreamingDetails": {"actualStartTime": "2026-11-27T10:00:00Z"}
            },
            {
                "id": "prem_live",
                "snippet": {"title": "Premiere Live", "liveBroadcastContent": "live"},
                "contentDetails": {"duration": "PT5M30S"},
                "liveStreamingDetails": {"actualStartTime": "2026-11-27T10:00:00Z"}
            },
            {
                "id": "prem_up",
                "snippet": {"title": "Premiere Upcoming", "liveBroadcastContent": "upcoming"},
                "contentDetails": {"duration": "PT5M30S"},
                "liveStreamingDetails": {"scheduledStartTime": "2026-11-27T11:00:00Z"}
            },
            {
                "id": "ended_arc",
                "snippet": {"title": "Ended Stream", "liveBroadcastContent": "none"},
                "contentDetails": {"duration": "PT1H10M"},
                "liveStreamingDetails": {
                    "actualStartTime": "2026-11-27T08:00:00Z",
                    "actualEndTime": "2026-11-27T09:10:00Z"
                }
            }
        ]
    }"#;
    let (base, _) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: body.to_string(),
        delay: Duration::ZERO,
    }])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyGUARD4_11".to_string()), base);
    let map = api
        .videos_list(&[
            "live_p0d",
            "live_nodur",
            "prem_live",
            "prem_up",
            "ended_arc",
        ])
        .await
        .unwrap();

    assert_eq!(map["live_p0d"].meta.is_live_content, Some(true));
    assert_eq!(
        map["live_p0d"].classify_kind_for_initial("video"),
        Some("live")
    );
    assert_eq!(map["live_p0d"].classify_kind_for_refresh(), Some("live"));

    // 尺が欠落した配信中ライブも premiere に誤分類されず live になる
    assert_eq!(map["live_nodur"].meta.is_live_content, None);
    assert_eq!(
        map["live_nodur"].classify_kind_for_initial("video"),
        Some("live")
    );
    assert_eq!(map["live_nodur"].classify_kind_for_refresh(), Some("live"));

    assert_eq!(map["prem_live"].meta.is_live_content, Some(false));
    assert_eq!(
        map["prem_live"].classify_kind_for_initial("video"),
        Some("premiere")
    );
    assert_eq!(
        map["prem_live"].classify_kind_for_refresh(),
        Some("premiere")
    );

    assert_eq!(map["prem_up"].meta.is_live_content, Some(false));
    assert_eq!(
        map["prem_up"].classify_kind_for_initial("video"),
        Some("upcoming")
    );
    assert_eq!(map["prem_up"].classify_kind_for_refresh(), Some("upcoming"));

    // 終了後（actualEndTime あり）は is_live_content = None で、
    // refresh は None（既存保持）、initial は未確定なら live / 既存 premiere は None
    let ended = &map["ended_arc"];
    assert_eq!(ended.meta.is_live_content, None);
    assert_eq!(ended.classify_kind_for_refresh(), None);
    assert_eq!(ended.classify_kind_for_initial("video"), Some("live"));
    assert_eq!(ended.classify_kind_for_initial("premiere"), None);
}

/// DB-YA-12: 未設定・`keyInvalid`・日次クォータ超過・一時エラー（429）・HTTP 404 における `should_fallback()` と `can_use(Shared)` 遷移を検証する。
#[tokio::test]
async fn videos_list_error_and_fallback_signalling() {
    // 未設定
    let unset = YtApi::new(None);
    assert!(!unset.can_use(QuotaBucket::Shared));
    let err_unset = unset.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(err_unset, YtApiError::Unset));
    assert!(err_unset.should_fallback());

    // 404 は遮断器を開かず個別フォールバックのみ通知
    let (base_404, _) = spawn_mock_server(vec![MockReply {
        status: 404,
        body: r#"{"error":{"code":404}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_404 = YtApi::with_test_base_url(Some("AIzaSyERR_404".to_string()), base_404);
    assert!(api_404.can_use(QuotaBucket::Shared));
    let err_404 = api_404.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(err_404, YtApiError::NotFound));
    assert!(err_404.should_fallback());
    assert!(api_404.can_use(QuotaBucket::Shared));

    // 429 でクールダウンに入り can_use(Shared) == false
    let (base_429, _) = spawn_mock_server(vec![MockReply {
        status: 429,
        body: r#"{"error":{"code":429}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_429 = YtApi::with_test_base_url(Some("AIzaSyERR_429".to_string()), base_429);
    let err_429 = api_429.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(err_429, YtApiError::Status(429)));
    assert!(err_429.should_fallback());
    assert!(!api_429.can_use(QuotaBucket::Shared));

    // 403 quotaExceeded で Shared クォータ遮断に入り can_use(Shared) == false
    let (base_q, _) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_q = YtApi::with_test_base_url(Some("AIzaSyERR_Q".to_string()), base_q);
    let err_q = api_q.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(
        err_q,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(err_q.should_fallback());
    assert!(!api_q.can_use(QuotaBucket::Shared));

    // 400 keyInvalid でラッチに入り can_use(Shared) == false
    let (base_k, _) = spawn_mock_server(vec![MockReply {
        status: 400,
        body: r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_k = YtApi::with_test_base_url(Some("AIzaSyERR_K".to_string()), base_k);
    let err_k = api_k.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(err_k, YtApiError::KeyInvalid));
    assert!(err_k.should_fallback());
    assert!(!api_k.can_use(QuotaBucket::Shared));
}

/// CORE-OPT-08: 複数チャンクの `videos_list` が上限 3 並列で実行され、
/// `QuotaExhausted` / `KeyInvalid` 発生時に残チャンクを即時キャンセルすることを検証する。
#[tokio::test]
async fn videos_list_parallel_bounded_to_3_and_cancels_on_quota_or_key_invalid() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let total_reqs = Arc::new(AtomicUsize::new(0));

    let active_srv = Arc::clone(&active);
    let max_srv = Arc::clone(&max_active);
    let total_srv = Arc::clone(&total_reqs);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let active = Arc::clone(&active_srv);
            let max_active = Arc::clone(&max_srv);
            let total = Arc::clone(&total_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut raw = Vec::new();
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let seq = total.fetch_add(1, Ordering::SeqCst);
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(cur, Ordering::SeqCst);

                // 1 件目だけ即座に quotaExceeded を返し、他ワーカーは長く待たせてキャンセルを確認する
                let (status, body) = if seq == 0 {
                    (
                        403,
                        r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
                    )
                } else {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    (200, r#"{"items":[]}"#.to_string())
                };
                active.fetch_sub(1, Ordering::SeqCst);

                let reason = if status == 200 { "OK" } else { "Forbidden" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let test_key = format!("AIzaSy{}", "CANCEL_TEST_KEY");
    let api = YtApi::with_test_base_url(Some(test_key), format!("http://{addr}"));
    // 250 件 = 5 チャンク（上限 3 並列なら初期同時接続 <= 3）
    let ids: Vec<String> = (0..250).map(|i| format!("c_vid_{i:04}")).collect();
    let started = std::time::Instant::now();
    let err = api.videos_list(&ids).await.unwrap_err();
    let elapsed = started.elapsed();

    assert!(matches!(
        err,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(
        !api.can_use(QuotaBucket::Shared),
        "QuotaExhausted 後は Shared 遮断器が有効のまま維持されること"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "QuotaExhausted 後に残チャンクの完了を待たず即時復帰すること: {elapsed:?}"
    );
    assert!(
        max_active.load(Ordering::SeqCst) <= 3,
        "同時実行数は上限 3 以下であること: {}",
        max_active.load(Ordering::SeqCst)
    );
    assert!(
        total_reqs.load(Ordering::SeqCst) <= 3,
        "5 チャンク中 4・5 チャンク目は開始されないこと: {}",
        total_reqs.load(Ordering::SeqCst)
    );
    srv.abort();
}

/// PR #502 回帰: 並列 `videos_list` で 200 OK と 403(quota/keyInvalid) が同時完了しても遮断器が
/// 誤解除されないこと、および 3 チャンク同時一時障害（503）で `transient_streak` が 1 のみ進むことを検証する。
#[tokio::test]
async fn videos_list_parallel_preserves_breaker_on_mixed_200_and_limits_transient_streak() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn spawn_barrier_server(
        expected: usize,
        replies: Vec<(u16, String)>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(expected));
        let seq = Arc::new(AtomicUsize::new(0));
        let replies = Arc::new(replies);
        let h = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let barrier = Arc::clone(&barrier);
                let seq = Arc::clone(&seq);
                let replies = Arc::clone(&replies);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut raw = Vec::new();
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let idx = seq.fetch_add(1, Ordering::SeqCst);
                    // 全ワーカーが HTTP 応答前に同時待機し、並列完了レースを再現する
                    barrier.wait().await;
                    let (status, body) = replies
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| (200, r#"{"items":[]}"#.to_string()));
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, h)
    }

    // Case 1: 2 チャンク同時完了で 200 OK と 403 quotaExceeded が混在 -> QuotaExhausted かつ遮断維持
    let (addr1, srv1) = spawn_barrier_server(
        2,
        vec![
            (
                200,
                r#"{"items":[{"id":"dQw4w9WgXcQ","snippet":{"title":"ok"}}]}"#.to_string(),
            ),
            (
                403,
                r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
            ),
        ],
    )
    .await;
    let api1 = YtApi::with_test_base_url(
        Some(format!("AIzaSy{}", "RACE_Q_KEY")),
        format!("http://{addr1}"),
    );
    let ids2: Vec<String> = (0..60).map(|i| format!("r_vid_{i:04}")).collect();
    let err1 = api1.videos_list(&ids2).await.unwrap_err();
    assert!(matches!(
        err1,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(!api1.can_use(QuotaBucket::Shared));
    srv1.abort();

    // Case 2: 2 チャンク同時完了で 200 OK と 400 keyInvalid が混在 -> KeyInvalid かつ遮断維持
    let (addr2, srv2) = spawn_barrier_server(
        2,
        vec![
            (
                200,
                r#"{"items":[{"id":"dQw4w9WgXcQ","snippet":{"title":"ok"}}]}"#.to_string(),
            ),
            (
                400,
                r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#.to_string(),
            ),
        ],
    )
    .await;
    let api2 = YtApi::with_test_base_url(
        Some(format!("AIzaSy{}", "RACE_K_KEY")),
        format!("http://{addr2}"),
    );
    let err2 = api2.videos_list(&ids2).await.unwrap_err();
    assert!(matches!(err2, YtApiError::KeyInvalid));
    assert!(!api2.can_use(QuotaBucket::Shared));
    srv2.abort();

    // Case 3: 3 チャンク同時 503 一時障害 -> transient_streak が 1 のみ進み（30 秒ステップ）、3 にはならない
    let (addr3, srv3) = spawn_barrier_server(
        3,
        vec![
            (503, r#"{"error":{"message":"unavailable"}}"#.to_string()),
            (503, r#"{"error":{"message":"unavailable"}}"#.to_string()),
            (503, r#"{"error":{"message":"unavailable"}}"#.to_string()),
        ],
    )
    .await;
    let api3 = YtApi::with_test_base_url(
        Some(format!("AIzaSy{}", "RACE_T_KEY")),
        format!("http://{addr3}"),
    );
    let ids3: Vec<String> = (0..120).map(|i| format!("t_vid_{i:04}")).collect();
    let err3 = api3.videos_list(&ids3).await.unwrap_err();
    assert!(matches!(err3, YtApiError::Status(503)));
    assert!(!api3.can_use(QuotaBucket::Shared));
    {
        let st = lock(&api3.state);
        assert_eq!(
            st.transient_streak, 1,
            "並列バッチ内の同時一時障害でも streak は 1 のみ増加すること"
        );
    }
    srv3.abort();
}

/// DB-YA-13: `channels.list(part=id, forHandle)` による `@handle` 解決（`@` あり/なしの `%40` 送信、
/// `X-Goog-Api-Key` ヘッダ確認、正常 `UC...` 抽出、空 `items` / `items` 欠落で `Ok(None)`、
/// HTTP 404 非遮断、`KeyInvalid`/`QuotaExhausted`/`500` の `should_fallback()`）を検証する。
#[tokio::test]
async fn channels_list_for_handle_resolution() {
    let (base, recorded) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"UC0123456789abcdefghijkl"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"UCabcdefghijklmnopqrstuv"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 404,
            body: r#"{"error":{"code":404}}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 500,
            body: r#"{"error":{"code":500}}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyHANDLE_13".to_string()), base);

    // 空文字や `@` のみは通信せず Ok(None)
    assert_eq!(api.resolve_channel_handle("  ").await.unwrap(), None);
    assert_eq!(api.resolve_channel_handle("@@ ").await.unwrap(), None);
    assert!(recorded.lock().unwrap().is_empty());

    // @ なし / @ あり双方で forHandle=%40... を送り、X-Goog-Api-Key のみ付与する
    assert_eq!(
        api.resolve_channel_handle("my_handle").await.unwrap(),
        Some("UC0123456789abcdefghijkl".to_string())
    );
    assert_eq!(
        api.resolve_channel_handle(" @second_handle ")
            .await
            .unwrap(),
        Some("UCabcdefghijklmnopqrstuv".to_string())
    );
    assert_eq!(api.resolve_channel_handle("missing").await.unwrap(), None);
    assert_eq!(api.resolve_channel_handle("no_items").await.unwrap(), None);

    // HTTP 404 は NotFound だが Shared 遮断器は開かない
    let err_404 = api.resolve_channel_handle("not_found").await.unwrap_err();
    assert!(matches!(err_404, YtApiError::NotFound));
    assert!(err_404.should_fallback());
    assert!(api.can_use(QuotaBucket::Shared));

    // 500 はクールダウンに入り should_fallback()
    let err_500 = api.resolve_channel_handle("server_err").await.unwrap_err();
    assert!(matches!(err_500, YtApiError::Status(500)));
    assert!(err_500.should_fallback());
    assert!(!api.can_use(QuotaBucket::Shared));

    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 6);
        assert!(reqs[0].request_line.contains("/channels?"));
        assert!(reqs[0].request_line.contains("part=id"));
        assert!(reqs[0].request_line.contains("forHandle=%40my_handle"));
        assert!(!reqs[0].request_line.contains("key="));
        assert!(reqs[0].headers_lower.contains("x-goog-api-key: aiza"));
        assert!(reqs[1].request_line.contains("forHandle=%40second_handle"));
    }

    // 未設定・KeyInvalid・QuotaExhausted の should_fallback()
    assert!(YtApi::new(None)
        .resolve_channel_handle("abc")
        .await
        .unwrap_err()
        .should_fallback());
    let (base_k, _) = spawn_mock_server(vec![MockReply {
        status: 400,
        body: r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let err_k = YtApi::with_test_base_url(Some("AIzaSyBAD_13".to_string()), base_k)
        .resolve_channel_handle("abc")
        .await
        .unwrap_err();
    assert!(matches!(err_k, YtApiError::KeyInvalid));
    assert!(err_k.should_fallback());

    let (base_q, _) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let err_q = YtApi::with_test_base_url(Some("AIzaSyQ_13".to_string()), base_q)
        .resolve_channel_handle("abc")
        .await
        .unwrap_err();
    assert!(matches!(
        err_q,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(err_q.should_fallback());
}

/// DB-YA-14: `playlists.list` + `playlistItems.list` の複数ページ結合（`nextPageToken` 追従・
/// 同一トークン無限ループ防止、`part=snippet,contentDetails,status`・`maxResults=50` 検証）および
/// `fetch_title = false` 時の `playlists.list` スキップを検証する。
#[tokio::test]
async fn playlist_items_pagination_and_skip_title() {
    let (base, recorded) = spawn_mock_server(vec![
        // fetch_title = true: 1) playlists.list
        MockReply {
            status: 200,
            body: r#"{"items":[{"snippet":{"title":"  My Playlist Title  "}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 2) playlistItems.list page 1 -> nextPageToken=tok2
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"tok2","items":[{"snippet":{"title":"V1","resourceId":{"videoId":"vid00000001"}},"status":{"privacyStatus":"public"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 3) playlistItems.list page 2 -> duplicate nextPageToken=tok2 (must break loop)
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"tok2","items":[{"snippet":{"title":"V2","resourceId":{"videoId":"vid00000002"}},"status":{"privacyStatus":"unlisted"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // fetch_title = false: 4) playlistItems.list directly (no /playlists call)
        MockReply {
            status: 200,
            body: r#"{"items":[{"snippet":{"title":"V3","resourceId":{"videoId":"vid00000003"}},"status":{"privacyStatus":"public"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyPL_14".to_string()), base);

    let pl1 = api.playlist_items("PLtest001", true).await.unwrap();
    assert_eq!(pl1.title.as_deref(), Some("My Playlist Title"));
    assert_eq!(pl1.items.len(), 2);
    assert_eq!(pl1.items[0].video_ref.video_id, "vid00000001");
    assert_eq!(pl1.items[1].video_ref.video_id, "vid00000002");

    let pl2 = api.playlist_items("PLtest001", false).await.unwrap();
    assert_eq!(pl2.title, None);
    assert_eq!(pl2.items.len(), 1);
    assert_eq!(pl2.items[0].video_ref.video_id, "vid00000003");

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    assert!(reqs[0].request_line.contains("/playlists?"));
    assert!(reqs[0].request_line.contains("part=snippet"));
    assert!(reqs[0].request_line.contains("id=PLtest001"));

    assert!(reqs[1].request_line.contains("/playlistItems?"));
    assert!(reqs[1]
        .request_line
        .contains("part=snippet%2CcontentDetails%2Cstatus"));
    assert!(reqs[1].request_line.contains("playlistId=PLtest001"));
    assert!(reqs[1].request_line.contains("maxResults=50"));
    assert!(!reqs[1].request_line.contains("pageToken="));

    assert!(reqs[2].request_line.contains("/playlistItems?"));
    assert!(reqs[2].request_line.contains("pageToken=tok2"));

    // fetch_title = false では /playlists をスキップして 1 通信のみ
    assert!(reqs[3].request_line.contains("/playlistItems?"));
}

/// DB-YA-15: `playlistItems.list` の項目パース（`privacyStatus` フィルタ、`videoOwnerChannelId` 抽出と
/// `snippet.channelId` 非混入、`videoPublishedAt` の `+00:00` 正規化）を検証する。
#[tokio::test]
async fn playlist_items_item_parsing_and_privacy_filter() {
    let body = r#"{
        "items": [
            {
                "snippet": {
                    "title": "  Public Video  ",
                    "channelId": "UCplaylistOwner000000001",
                    "channelTitle": "Playlist Owner",
                    "publishedAt": "2026-01-01T00:00:00Z",
                    "videoOwnerChannelId": "UCvideoOwner000000000001",
                    "videoOwnerChannelTitle": "  Video Author  ",
                    "resourceId": { "videoId": "pubVid00001" },
                    "thumbnails": { "high": { "url": "https://i.ytimg.com/vi/pubVid00001/hq.jpg" } }
                },
                "contentDetails": {
                    "videoId": "pubVid00001",
                    "videoPublishedAt": "2025-12-20T15:30:00Z"
                },
                "status": { "privacyStatus": "public" }
            },
            {
                "snippet": {
                    "title": "Unlisted No Owner",
                    "channelId": "UCplaylistOwner000000001",
                    "videoOwnerChannelId": "not-a-uc-id",
                    "videoOwnerChannelTitle": "   "
                },
                "contentDetails": {
                    "videoId": "unlVid00002",
                    "videoPublishedAt": "2025-11-10T01:02:03+09:00"
                },
                "status": { "privacyStatus": "unlisted" }
            },
            {
                "snippet": {
                    "title": "Private video",
                    "resourceId": { "videoId": "prvVid00003" }
                },
                "status": { "privacyStatus": "private" }
            },
            {
                "snippet": {
                    "title": "Deleted video",
                    "resourceId": { "videoId": "delVid00004" }
                },
                "status": { "privacyStatus": "privacyStatusUnspecified" }
            },
            {
                "snippet": {
                    "title": "Missing status",
                    "resourceId": { "videoId": "misVid00005" }
                }
            }
        ]
    }"#;
    let (base, _) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: body.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api = YtApi::with_test_base_url(Some("AIzaSyPARSE_15".to_string()), base);
    let pl = api.playlist_items("PLparse001", false).await.unwrap();
    assert_eq!(pl.items.len(), 2);

    let first = &pl.items[0];
    assert_eq!(first.video_ref.video_id, "pubVid00001");
    assert_eq!(first.video_ref.title, "Public Video");
    assert_eq!(
        first.video_ref.channel_id.as_deref(),
        Some("UCvideoOwner000000000001")
    );
    assert_eq!(
        first.video_ref.channel_title.as_deref(),
        Some("Video Author")
    );
    assert_eq!(
        first.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/pubVid00001/hq.jpg")
    );
    assert_eq!(
        first.published_at.as_deref(),
        Some("2025-12-20T15:30:00+00:00")
    );

    let second = &pl.items[1];
    assert_eq!(second.video_ref.video_id, "unlVid00002");
    assert_eq!(second.video_ref.channel_id, None);
    assert_eq!(second.video_ref.channel_title, None);
    assert_eq!(
        second.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/unlVid00002/hqdefault.jpg")
    );
    assert_eq!(
        second.published_at.as_deref(),
        Some("2025-11-09T16:02:03+00:00")
    );
}

/// DB-YA-16: `playlist_items` の異常系（`playlists.list` 空 `items` / `404` による `Err(NotFound)` かつ
/// `playlistItems.list` 未呼出・非遮断、ならびに `Unset`/`KeyInvalid`/`QuotaExhausted`/`429` の
/// フォールバック判定）を検証する。
#[tokio::test]
async fn playlist_items_error_cases_and_not_found() {
    // 空プレイリストメタ（HTTP 200 で items: []）は playlistItems.list を呼ばず NotFound
    let (base_empty, rec_empty) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 404,
            body: r#"{"error":{"code":404}}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;
    let api_empty = YtApi::with_test_base_url(Some("AIzaSyNF_16".to_string()), base_empty);

    let err_empty = api_empty
        .playlist_items("PLmissing1", true)
        .await
        .unwrap_err();
    assert!(matches!(err_empty, YtApiError::NotFound));
    assert!(api_empty.can_use(QuotaBucket::Shared));

    let err_404 = api_empty
        .playlist_items("PLmissing2", false)
        .await
        .unwrap_err();
    assert!(matches!(err_404, YtApiError::NotFound));
    assert!(api_empty.can_use(QuotaBucket::Shared));

    {
        let reqs = rec_empty.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].request_line.contains("/playlists?"));
        assert!(reqs[1].request_line.contains("/playlistItems?"));
    }

    // 空 ID は通信せず NotFound
    let err_blank = api_empty.playlist_items("   ", true).await.unwrap_err();
    assert!(matches!(err_blank, YtApiError::NotFound));
    assert_eq!(rec_empty.lock().unwrap().len(), 2);

    // Unset
    let err_unset = YtApi::new(None)
        .playlist_items("PLx", true)
        .await
        .unwrap_err();
    assert!(matches!(err_unset, YtApiError::Unset));
    assert!(err_unset.should_fallback());

    // KeyInvalid
    let (base_k, _) = spawn_mock_server(vec![MockReply {
        status: 400,
        body: r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_k = YtApi::with_test_base_url(Some("AIzaSyK_16".to_string()), base_k);
    let err_k = api_k.playlist_items("PLx", false).await.unwrap_err();
    assert!(matches!(err_k, YtApiError::KeyInvalid));
    assert!(err_k.should_fallback());

    // QuotaExhausted
    let (base_q, _) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_q = YtApi::with_test_base_url(Some("AIzaSyQ_16".to_string()), base_q);
    let err_q = api_q.playlist_items("PLx", false).await.unwrap_err();
    assert!(matches!(
        err_q,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(err_q.should_fallback());

    // 429 Cooldown
    let (base_429, _) = spawn_mock_server(vec![MockReply {
        status: 429,
        body: r#"{"error":{"code":429}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_429 = YtApi::with_test_base_url(Some("AIzaSy429_16".to_string()), base_429);
    let err_429 = api_429.playlist_items("PLx", false).await.unwrap_err();
    assert!(matches!(err_429, YtApiError::Status(429)));
    assert!(err_429.should_fallback());
    assert!(!api_429.can_use(QuotaBucket::Shared));
}

/// DB-YA-17: `search_videos` の基本動作（`part=id`・`type=video`・`maxResults=50`・`q=` 送信、`?key=` 不使用、
/// `X-Goog-Api-Key` ヘッダ付与、`relatedToVideoId` 非送信、続く `videos.list` からの非エスケープ文字列・
/// `duration_sec`・`view_count`・`+00:00` 正規化 `published_at`・正規 `UC...`・`search.list` 順位保持）を検証する。
#[tokio::test]
async fn search_videos_basic_order_headers_and_metadata() {
    let key = "AIzaSySEARCH_17";
    let (base, recorded) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: r#"{
                "items": [
                    {"id": {"kind": "youtube#video", "videoId": "vidRank0001"}},
                    {"id": {"kind": "youtube#video", "videoId": "vidRank0002"}}
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{
                "items": [
                    {
                        "id": "vidRank0002",
                        "snippet": {
                            "title": "B & \"Second\"",
                            "channelId": "UCrank000000000000000002",
                            "channelTitle": "Ch & <2>",
                            "publishedAt": "2026-11-27T01:00:00Z",
                            "description": "Desc 2"
                        },
                        "contentDetails": {"duration": "PT45S"},
                        "statistics": {"viewCount": "42"}
                    },
                    {
                        "id": "vidRank0001",
                        "snippet": {
                            "title": "A's <First>",
                            "channelId": "UCrank000000000000000001",
                            "channelTitle": "Ch & 1",
                            "publishedAt": "2026-11-27T10:00:00+09:00",
                            "description": "Desc 1 & more"
                        },
                        "contentDetails": {"duration": "PT2M10S"},
                        "statistics": {"viewCount": "123456"}
                    }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some(key.to_string()), base);
    let outcome = api
        .search_videos("rust & tauri", SEARCH_MAX_PAGES_PER_CALL, |v| v.len() >= 20)
        .await
        .unwrap();
    assert!(!outcome.has_more);
    let items = outcome.items;

    assert_eq!(items.len(), 2);
    // videos.list が逆順で返しても search.list の順位を維持する
    assert_eq!(items[0].video_id, "vidRank0001");
    assert_eq!(items[0].video_ref.title, "A's <First>");
    assert_eq!(items[0].video_ref.channel_title.as_deref(), Some("Ch & 1"));
    assert_eq!(items[0].meta.description, "Desc 1 & more");
    assert_eq!(items[0].duration_sec, Some(130));
    assert_eq!(items[0].view_count, Some(123_456));
    assert_eq!(
        items[0].meta.published_at.as_deref(),
        Some("2026-11-27T01:00:00+00:00")
    );
    let sr0 = items[0].to_search_result();
    assert_eq!(sr0.channel_id.as_deref(), Some("UCrank000000000000000001"));
    assert_eq!(sr0.view_count, Some(123_456));
    assert_eq!(sr0.duration_sec, Some(130));

    assert_eq!(items[1].video_id, "vidRank0002");
    assert_eq!(items[1].video_ref.title, "B & \"Second\"");
    assert_eq!(items[1].view_count, Some(42));

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].request_line.starts_with("GET /search?"));
    assert!(reqs[0].request_line.contains("part=id"));
    assert!(reqs[0].request_line.contains("type=video"));
    assert!(reqs[0].request_line.contains("maxResults=50"));
    assert!(reqs[0].request_line.contains("q=rust"));
    assert!(!reqs[0].request_line.contains("relatedToVideoId"));
    assert!(!reqs[0].request_line.contains("key="));
    assert!(reqs[0]
        .headers_lower
        .contains(&format!("x-goog-api-key: {key}").to_ascii_lowercase()));
    assert!(reqs[1].request_line.starts_with("GET /videos?"));
    assert!(!reqs[1].request_line.contains("key="));
}

/// DB-YA-18: `SearchSession` のページネーション・1 呼び出し最大 2 ページ上限・`enough` 早期打ち切り・
/// キャッシュ再利用（0 HTTP）・ページ内およびページ跨ぎの `video_id` 重複排除を検証する。
#[tokio::test]
async fn search_session_pagination_cap_cache_and_dedup() {
    let make_video = |id: &str| {
        format!(
            r#"{{"id":"{id}","snippet":{{"title":"T {id}","channelId":"UCpage000000000000000001","channelTitle":"CH","publishedAt":"2026-11-27T00:00:00Z"}},"contentDetails":{{"duration":"PT1M"}},"statistics":{{"viewCount":"10"}}}}"#
        )
    };
    let (base, recorded) = spawn_mock_server(vec![
        // Page 1: 重複あり (v1, v1, v2) + nextPageToken=tok2
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"tok2","items":[
                {"id":{"videoId":"vidPage0001"}},
                {"id":{"videoId":"vidPage0001"}},
                {"id":{"videoId":"vidPage0002"}}
            ]}"#
            .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(
                r#"{{"items":[{},{}]}}"#,
                make_video("vidPage0001"),
                make_video("vidPage0002")
            ),
            delay: Duration::ZERO,
        },
        // Page 2: ページ跨ぎ重複あり (vidPage0002, vidPage0003) + nextPageToken=tok3
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"tok3","items":[
                {"id":{"videoId":"vidPage0002"}},
                {"id":{"videoId":"vidPage0003"}}
            ]}"#
            .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidPage0003")),
            delay: Duration::ZERO,
        },
        // Page 3: vidPage0004 + nextPageToken=tok4（2 ページ上限でここで止まる）
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"tok4","items":[{"id":{"videoId":"vidPage0004"}}]}"#
                .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidPage0004")),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyPAGE_18".to_string()), base);

    // 1) enough=2 ならページ 1 だけで停止（ページ 2 を呼ばない）
    let first = api
        .search_videos_at("test", 2, 1_700_000_000, |v| v.len() >= 2)
        .await
        .unwrap();
    assert!(first.has_more);
    let ids1: Vec<&str> = first.items.iter().map(|i| i.video_id.as_str()).collect();
    assert_eq!(ids1, vec!["vidPage0001", "vidPage0002"]);
    assert_eq!(recorded.lock().unwrap().len(), 2);

    // 2) キャッシュで既に満たせる場合は 0 HTTP で返却
    let cached = api
        .search_videos_at("test", 2, 1_700_000_010, |v| v.len() >= 2)
        .await
        .unwrap();
    assert!(cached.has_more);
    assert_eq!(cached.items.len(), 2);
    assert_eq!(recorded.lock().unwrap().len(), 2);

    // 3) enough=10 を要求しても 1 呼び出し最大 2 ページ（Page 2 + Page 3）で停止し has_more=true を維持
    let expanded = api
        .search_videos_at("test", 2, 1_700_000_020, |v| v.len() >= 10)
        .await
        .unwrap();
    assert!(expanded.has_more);
    let ids3: Vec<&str> = expanded.items.iter().map(|i| i.video_id.as_str()).collect();
    assert_eq!(
        ids3,
        vec!["vidPage0001", "vidPage0002", "vidPage0003", "vidPage0004"]
    );

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 6);
    assert!(reqs[2].request_line.contains("pageToken=tok2"));
    assert!(reqs[3].request_line.contains("id=vidPage0003"));
    assert!(!reqs[3].request_line.contains("vidPage0002"));
    assert!(reqs[4].request_line.contains("pageToken=tok3"));
}

/// DB-YA-19: `SearchSession` の無効化条件（別クエリ切替・10 分 TTL 境界 `t0+599`/`t0+600`・
/// `on_key_changed` のトリム後同一保持と変化時破棄・`nextPageToken` 重複ループ防止）を検証する。
#[tokio::test]
async fn search_session_invalidation_ttl_key_change_and_token_loop_guard() {
    let make_video = |id: &str| {
        format!(
            r#"{{"id":"{id}","snippet":{{"title":"T {id}","channelId":"UCttl0000000000000000001"}}}}"#
        )
    };
    let (base, recorded) = spawn_mock_server(vec![
        // 1) "alpha" 初回（nextPageToken: "dup_tok"）
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"dup_tok","items":[{"id":{"videoId":"vidTtl00001"}}]}"#
                .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidTtl00001")),
            delay: Duration::ZERO,
        },
        // 2) "alpha" ページ 2 が再び同じ "dup_tok" を返す -> 無限ループ防止で打ち切り
        MockReply {
            status: 200,
            body: r#"{"nextPageToken":"dup_tok","items":[{"id":{"videoId":"vidTtl00002"}}]}"#
                .to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidTtl00002")),
            delay: Duration::ZERO,
        },
        // 3) TTL 600s 失効後の再取得
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":{"videoId":"vidTtl00003"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidTtl00003")),
            delay: Duration::ZERO,
        },
        // 4) 別クエリ "beta"
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":{"videoId":"vidBeta0001"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidBeta0001")),
            delay: Duration::ZERO,
        },
        // 5) キー変更後の再検索
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":{"videoId":"vidKeyCh001"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: format!(r#"{{"items":[{}]}}"#, make_video("vidKeyCh001")),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyTTL_19".to_string()), base);
    let t0 = 1_700_000_000;

    // 重複 nextPageToken でも無限ループせず 2 ページで終了して exhausted=true
    let r1 = api
        .search_videos_at("alpha", 5, t0, |v| v.len() >= 10)
        .await
        .unwrap();
    assert!(!r1.has_more);
    assert_eq!(r1.items.len(), 2);
    assert_eq!(recorded.lock().unwrap().len(), 4);

    // t0 + 599 は TTL 内かつ exhausted なので 0 HTTP でキャッシュ返却
    let r_hit = api
        .search_videos_at("alpha", 2, t0 + 599, |v| v.len() >= 10)
        .await
        .unwrap();
    assert!(!r_hit.has_more);
    assert_eq!(r_hit.items.len(), 2);
    assert_eq!(recorded.lock().unwrap().len(), 4);

    // トリム後同一キーではセッション保持
    api.on_key_changed(Some("  AIzaSyTTL_19  "));
    let r_same_key = api
        .search_videos_at("alpha", 2, t0 + 599, |v| v.len() >= 10)
        .await
        .unwrap();
    assert_eq!(r_same_key.items.len(), 2);
    assert_eq!(recorded.lock().unwrap().len(), 4);

    // t0 + 600 で TTL 失効して再取得
    let r_exp = api
        .search_videos_at("alpha", 2, t0 + 600, |v| !v.is_empty())
        .await
        .unwrap();
    assert_eq!(r_exp.items[0].video_id, "vidTtl00003");
    assert_eq!(recorded.lock().unwrap().len(), 6);

    // 別クエリ "beta" で新規セッション
    let r_beta = api
        .search_videos_at("beta", 2, t0 + 605, |v| !v.is_empty())
        .await
        .unwrap();
    assert_eq!(r_beta.items[0].video_id, "vidBeta0001");
    assert_eq!(recorded.lock().unwrap().len(), 8);

    // キー実変更でセッション破棄
    api.on_key_changed(Some("AIzaSyTTL_19_NEW"));
    let r_new_key = api
        .search_videos_at("beta", 2, t0 + 606, |v| !v.is_empty())
        .await
        .unwrap();
    assert_eq!(r_new_key.items[0].video_id, "vidKeyCh001");
    assert_eq!(recorded.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn search_session_inflight_key_change_prevents_stale_cache_writeback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let (inflight_entered_tx, inflight_entered_rx) = oneshot::channel::<()>();
    let (allow_reply_tx, allow_reply_rx) = oneshot::channel::<()>();

    let srv = tokio::spawn(async move {
        let mut entered_tx = Some(inflight_entered_tx);
        let mut release_rx = Some(allow_reply_rx);
        let replies = [
            r#"{"items":[{"id":{"videoId":"vidOldEpoch"}}]}"#.to_string(),
            r#"{"items":[{"id":"vidOldEpoch","snippet":{"title":"Old","channelId":"UCepoch00000000000000001"}}]}"#.to_string(),
            r#"{"items":[{"id":{"videoId":"vidNewEpoch"}}]}"#.to_string(),
            r#"{"items":[{"id":"vidNewEpoch","snippet":{"title":"New","channelId":"UCepoch00000000000000002"}}]}"#.to_string(),
        ];
        for body in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            if let Some(tx) = entered_tx.take() {
                let _ = tx.send(());
                if let Some(rx) = release_rx.take() {
                    let _ = rx.await;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let api = Arc::new(YtApi::with_test_base_url(
        Some("AIzaSyINFLIGHT_OLD".to_string()),
        base,
    ));
    let api_bg = Arc::clone(&api);
    let t0 = 1_700_000_000;
    let handle = tokio::spawn(async move {
        api_bg
            .search_videos_at("inflight", 2, t0, |v| !v.is_empty())
            .await
    });

    // /search 通信中にキーを変更して session_epoch を進める
    inflight_entered_rx.await.unwrap();
    api.on_key_changed(Some("AIzaSyINFLIGHT_NEW"));
    let _ = allow_reply_tx.send(());

    let stale_res = handle.await.unwrap().unwrap();
    assert_eq!(stale_res.items[0].video_id, "vidOldEpoch");

    // 古い応答はキャッシュへ書き戻されないため、同一クエリ再実行で新キー用の再取得が走る
    let fresh_res = api
        .search_videos_at("inflight", 2, t0 + 1, |v| !v.is_empty())
        .await
        .unwrap();
    assert_eq!(fresh_res.items[0].video_id, "vidNewEpoch");

    srv.abort();
}

/// DB-YA-20: `search_videos` の独立サーキットブレーカー（`/search` 403 で `Search` 枠のみ遮断し
/// `Shared` 枠を維持、`Shared` 枠枯渇時は `/search` 通信を打たず `Search` 枠を維持、
/// `/videos` 403 でも `Search` 枠を維持、各種エラーで `should_fallback()` が `true`）を検証する。
#[tokio::test]
async fn search_videos_independent_breakers_and_fallback() {
    // 1) /search 403 quotaExceeded -> Search のみ遮断、Shared は有効維持
    let (base_sq, rec_sq) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_sq = YtApi::with_test_base_url(Some("AIzaSySQ_20".to_string()), base_sq);
    let err_sq = api_sq
        .search_videos("q", 2, |v| v.len() >= 10)
        .await
        .unwrap_err();
    assert!(matches!(
        err_sq,
        YtApiError::QuotaExhausted(QuotaBucket::Search)
    ));
    assert!(err_sq.should_fallback());
    assert!(!api_sq.can_use(QuotaBucket::Search));
    assert!(api_sq.can_use(QuotaBucket::Shared));
    assert_eq!(rec_sq.lock().unwrap().len(), 1);
    // 遮断中の再呼び出しは 0 HTTP
    let err_sq2 = api_sq
        .search_videos("q", 2, |v| v.len() >= 10)
        .await
        .unwrap_err();
    assert!(matches!(
        err_sq2,
        YtApiError::QuotaExhausted(QuotaBucket::Search)
    ));
    assert_eq!(rec_sq.lock().unwrap().len(), 1);

    // 2) Shared 枯渇時は /search 通信を打たず Search 枠を消費しない
    let (base_sh, rec_sh) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_sh = YtApi::with_test_base_url(Some("AIzaSySH_20".to_string()), base_sh);
    let _ = api_sh.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(!api_sh.can_use(QuotaBucket::Shared));
    assert!(api_sh.can_use(QuotaBucket::Search));
    assert_eq!(rec_sh.lock().unwrap().len(), 1);

    let err_sh = api_sh
        .search_videos("q", 2, |v| v.len() >= 10)
        .await
        .unwrap_err();
    assert!(matches!(
        err_sh,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(err_sh.should_fallback());
    assert!(api_sh.can_use(QuotaBucket::Search));
    assert_eq!(rec_sh.lock().unwrap().len(), 1);

    // 3) /search 200 後に /videos 403 quotaExceeded -> Shared のみ遮断し Search 維持
    let (base_v403, _) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":{"videoId":"vidV4030001"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 403,
            body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;
    let api_v403 = YtApi::with_test_base_url(Some("AIzaSyV403_20".to_string()), base_v403);
    let err_v403 = api_v403
        .search_videos("q", 2, |v| v.len() >= 10)
        .await
        .unwrap_err();
    assert!(matches!(
        err_v403,
        YtApiError::QuotaExhausted(QuotaBucket::Shared)
    ));
    assert!(api_v403.can_use(QuotaBucket::Search));
    assert!(!api_v403.can_use(QuotaBucket::Shared));

    // 4) 400 keyInvalid / 429 / 500 / タイムアウトのフォールバック判定
    for (status, body) in [
        (400, r#"{"error":{"errors":[{"reason":"keyInvalid"}]}}"#),
        (429, r#"{"error":{"code":429}}"#),
        (500, r#"{"error":{"code":500}}"#),
    ] {
        let (base_e, _) = spawn_mock_server(vec![MockReply {
            status,
            body: body.to_string(),
            delay: Duration::ZERO,
        }])
        .await;
        let api_e = YtApi::with_test_base_url(Some("AIzaSyE_20".to_string()), base_e);
        let err_e = api_e
            .search_videos("q", 2, |v| v.len() >= 10)
            .await
            .unwrap_err();
        assert!(err_e.should_fallback());
    }

    let (base_to, _) = spawn_mock_server(vec![MockReply {
        status: 200,
        body: r#"{"items":[]}"#.to_string(),
        delay: Duration::from_millis(300),
    }])
    .await;
    let api_to = YtApi::with_test_base_url(Some("AIzaSyTO_20".to_string()), base_to)
        .with_test_timeouts(Duration::from_millis(50), Duration::from_millis(80));
    let err_to = api_to
        .search_videos("q", 2, |v| v.len() >= 10)
        .await
        .unwrap_err();
    assert!(matches!(err_to, YtApiError::Http(_)));
    assert!(err_to.should_fallback());
}

/// DB-YA-21: `statistics.viewCount` の境界値（文字列・数値・0・欠落・不正文字列・負数）、
/// 空検索結果（`items: []` で `videos.list` 未呼出かつ `Ok(vec![])`）、および
/// `to_search_result()` での非 UC `channelId` 除外を検証する。
#[tokio::test]
async fn view_count_boundaries_empty_search_and_to_search_result_channel_guard() {
    let (base, recorded) = spawn_mock_server(vec![
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 200,
            body: r#"{
                "items": [
                    {"id":"vidVc000001","snippet":{"title":"Str","channelId":"UCvalid00000000000000001"},"statistics":{"viewCount":"9876543210"}},
                    {"id":"vidVc000002","snippet":{"title":"Num","channelId":"UCshort0000000000000001"},"statistics":{"viewCount":42}},
                    {"id":"vidVc000003","snippet":{"title":"Zero","channelId":"@handle"},"statistics":{"viewCount":"0"}},
                    {"id":"vidVc000004","snippet":{"title":"Missing"}},
                    {"id":"vidVc000005","snippet":{"title":"BadStr"},"statistics":{"viewCount":"abc"}},
                    {"id":"vidVc000006","snippet":{"title":"Neg"},"statistics":{"viewCount":-1}},
                    {"id":"vidVc000007","snippet":{"title":"NegStr"},"statistics":{"viewCount":"-5"}}
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyVC_21".to_string()), base);

    // 空検索結果では videos.list を呼ばない
    let empty = api
        .search_videos("no_hits", 2, |v| !v.is_empty())
        .await
        .unwrap();
    assert!(empty.items.is_empty());
    assert!(!empty.has_more);
    assert_eq!(recorded.lock().unwrap().len(), 1);

    let map = api
        .videos_list(&[
            "vidVc000001",
            "vidVc000002",
            "vidVc000003",
            "vidVc000004",
            "vidVc000005",
            "vidVc000006",
            "vidVc000007",
        ])
        .await
        .unwrap();

    assert_eq!(map["vidVc000001"].view_count, Some(9_876_543_210));
    assert_eq!(
        map["vidVc000001"].to_search_result().channel_id.as_deref(),
        Some("UCvalid00000000000000001")
    );

    assert_eq!(map["vidVc000002"].view_count, Some(42));
    // 23 文字の非正規 UC ID は parse_video_item では互換保持されるが to_search_result では除外
    assert_eq!(
        map["vidVc000002"].video_ref.channel_id.as_deref(),
        Some("UCshort0000000000000001")
    );
    assert_eq!(map["vidVc000002"].to_search_result().channel_id, None);

    assert_eq!(map["vidVc000003"].view_count, Some(0));
    assert_eq!(map["vidVc000003"].to_search_result().channel_id, None);

    assert_eq!(map["vidVc000004"].view_count, None);
    assert_eq!(map["vidVc000005"].view_count, None);
    assert_eq!(map["vidVc000006"].view_count, None);
    assert_eq!(map["vidVc000007"].view_count, None);
}

/// DB-YA-22: `playlist_items(id, false)` の同期パターン（`/playlists` 非呼出・複数ページ結合・
/// `private`/`deleted` 除外・`videoOwnerChannelId` 抽出・`+00:00` 正規化・HTTP 200 空 `items: []` で
/// 遮断器を開かず `Ok` を返すこと）を検証する（FR-101、仕様決定 EG）。
#[tokio::test]
async fn playlist_items_sync_mode_pagination_empty_ok() {
    let (base, recorded) = spawn_mock_server(vec![
        // page 1 -> page 2
        MockReply {
            status: 200,
            body: r#"{
                "nextPageToken": "p2",
                "items": [
                    {
                        "snippet": {
                            "title": "Sync V1",
                            "channelId": "UCplaylistOwner000000001",
                            "videoOwnerChannelId": "UCownerSync0000000000001",
                            "videoOwnerChannelTitle": "Owner 1",
                            "resourceId": {"videoId": "syncYa00001"}
                        },
                        "contentDetails": {
                            "videoId": "syncYa00001",
                            "videoPublishedAt": "2026-05-01T15:00:00+09:00"
                        },
                        "status": {"privacyStatus": "public"}
                    },
                    {
                        "snippet": {"title": "Private video", "resourceId": {"videoId": "syncPrv0002"}},
                        "status": {"privacyStatus": "private"}
                    }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        // page 2
        MockReply {
            status: 200,
            body: r#"{
                "items": [
                    {
                        "snippet": {"title": "Deleted video", "resourceId": {"videoId": "syncDel0003"}},
                        "status": {"privacyStatus": "privacyStatusUnspecified"}
                    },
                    {
                        "snippet": {
                            "title": "Sync V2",
                            "videoOwnerChannelId": "UCownerSync0000000000002",
                            "resourceId": {"videoId": "syncYa00004"}
                        },
                        "contentDetails": {
                            "videoId": "syncYa00004",
                            "videoPublishedAt": "2026-05-02T00:00:00Z"
                        },
                        "status": {"privacyStatus": "unlisted"}
                    }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        // HTTP 200 empty items: []
        MockReply {
            status: 200,
            body: r#"{"items": []}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyYA_22".to_string()), base);

    let pl = api.playlist_items("PLsyncYa22", false).await.unwrap();
    assert_eq!(pl.title, None);
    assert_eq!(pl.items.len(), 2);
    assert_eq!(pl.items[0].video_ref.video_id, "syncYa00001");
    assert_eq!(
        pl.items[0].video_ref.channel_id.as_deref(),
        Some("UCownerSync0000000000001")
    );
    assert_eq!(
        pl.items[0].published_at.as_deref(),
        Some("2026-05-01T06:00:00+00:00")
    );
    assert_eq!(pl.items[1].video_ref.video_id, "syncYa00004");
    assert_eq!(
        pl.items[1].published_at.as_deref(),
        Some("2026-05-02T00:00:00+00:00")
    );

    let empty = api.playlist_items("PLemptyYa22", false).await.unwrap();
    assert_eq!(empty.title, None);
    assert!(empty.items.is_empty());
    assert!(api.can_use(QuotaBucket::Shared));

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    for req in reqs.iter() {
        assert!(req.request_line.contains("/playlistItems?"));
        assert!(!req.request_line.contains("/playlists?"));
    }
    assert!(reqs[1].request_line.contains("pageToken=p2"));
}

/// DB-YA-23: `playlist_items(id, false)` の異常系（HTTP 404 で `NotFound`・非遮断、
/// HTTP 403 `playlistItemsNotAccessible` で `Status(403)`・`should_fallback() == true` かつ
/// `Shared` 日次クォータ非遮断、複数ページ途中の 429/500 失敗で部分結果を返さずクールダウン遷移）
/// を検証する（FR-101、仕様決定 EG）。
#[tokio::test]
async fn playlist_items_sync_mode_errors_and_partial_page_failure() {
    // 1) HTTP 404 -> NotFound (no breaker)
    let (base_404, _) = spawn_mock_server(vec![MockReply {
        status: 404,
        body: r#"{"error":{"code":404}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_404 = YtApi::with_test_base_url(Some("AIzaSy404_23".to_string()), base_404);
    let err_404 = api_404
        .playlist_items("PLmissing23", false)
        .await
        .unwrap_err();
    assert!(matches!(err_404, YtApiError::NotFound));
    assert!(api_404.can_use(QuotaBucket::Shared));

    // 2) HTTP 403 playlistItemsNotAccessible -> Status(403), should_fallback, Shared 日次遮断なし
    let (base_403, _) = spawn_mock_server(vec![MockReply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"playlistItemsNotAccessible"}]}}"#.to_string(),
        delay: Duration::ZERO,
    }])
    .await;
    let api_403 = YtApi::with_test_base_url(Some("AIzaSy403_23".to_string()), base_403);
    let err_403 = api_403
        .playlist_items("PLinaccess23", false)
        .await
        .unwrap_err();
    assert!(matches!(err_403, YtApiError::Status(403)));
    assert!(err_403.should_fallback());
    assert!(api_403.can_use(QuotaBucket::Shared));

    // 3) ページ途中 429 / 500 -> Err（部分結果を返さず）＋クールダウン遷移
    for (status, body) in [
        (429, r#"{"error":{"code":429}}"#),
        (500, r#"{"error":{"code":500}}"#),
    ] {
        let (base_mid, _) = spawn_mock_server(vec![
            MockReply {
                status: 200,
                body: r#"{"nextPageToken":"tok_mid","items":[{"snippet":{"title":"P1","resourceId":{"videoId":"midVid00001"}},"status":{"privacyStatus":"public"}}]}"#.to_string(),
                delay: Duration::ZERO,
            },
            MockReply {
                status,
                body: body.to_string(),
                delay: Duration::ZERO,
            },
        ])
        .await;
        let api_mid = YtApi::with_test_base_url(Some("AIzaSyMid_23".to_string()), base_mid);
        let err_mid = api_mid
            .playlist_items("PLmidErr23", false)
            .await
            .unwrap_err();
        assert!(
            matches!(err_mid, YtApiError::Status(s) if s == status),
            "unexpected error: {err_mid:?}"
        );
        assert!(err_mid.should_fallback());
        assert!(!api_mid.can_use(QuotaBucket::Shared));
    }
}

/// B-5 / B-3 回帰テスト:
/// 1) 空ボディおよび非 JSON HTML の HTTP 403 では 24 時間日次クォータ遮断を開かず `Status(403)` を返す。
/// 2) `Content-Length` が 8 MiB を超える応答は `ResponseTooLarge` として拒否し一過性失敗扱いとする。
#[tokio::test]
async fn empty_or_non_json_403_does_not_trip_quota_and_oversized_body_is_rejected() {
    let (base, _) = spawn_mock_server(vec![
        MockReply {
            status: 403,
            body: String::new(),
            delay: Duration::ZERO,
        },
        MockReply {
            status: 403,
            body: "<html><body>403 Forbidden by proxy</body></html>".to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyB5_TEST".to_string()), base);
    let err_empty = api
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(err_empty, YtApiError::Status(403)));
    assert!(api.can_use(QuotaBucket::Shared));
    assert_eq!(api.status().state, YtApiAvailability::Active);

    let err_html = api
        .get_json(QuotaBucket::Search, "/search", &[("part", "snippet")])
        .await
        .unwrap_err();
    assert!(matches!(err_html, YtApiError::Status(403)));
    assert!(api.can_use(QuotaBucket::Search));
    assert_eq!(api.status().state, YtApiAvailability::Active);

    // 8 MiB 超の応答ボディは ResponseTooLarge で打ち切る
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8388609\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    let api_big =
        YtApi::with_test_base_url(Some("AIzaSyB3_TEST".to_string()), format!("http://{addr}"));
    let err_big = api_big
        .get_json(QuotaBucket::Shared, "/videos", &[("part", "id")])
        .await
        .unwrap_err();
    assert!(matches!(
        err_big,
        YtApiError::ResponseTooLarge {
            limit: super::MAX_JSON_BODY_BYTES
        }
    ));
    let msg = super::describe_test_error(&err_big);
    assert!(
        msg.contains("上限"),
        "unexpected describe_test_error: {msg}"
    );
}

/// CORE-OPT-07: Data API v3 の全 5 エンドポイント（`/videos`, `/channels`, `/playlists`,
/// `/playlistItems`, `/search`）が `fields=` と `prettyPrint=false` を送信し、
/// 1) `/videos` は `liveStreamingDetails` をサブ展開せずオブジェクト丸ごと要求すること、
/// 2) `/playlists` は `fields=items(snippet/title)` を送信すること、
/// 3) `test_connection` は `prettyPrint=false` も `fields=` も付与せず既存契約を維持すること、
/// 4) 秘密情報保護（`X-Goog-Api-Key` ヘッダのみ・`?key=` なし）を維持することを検証する。
#[tokio::test]
async fn data_api_endpoints_send_fields_and_pretty_print_false_while_test_connection_unchanged() {
    let (base, recorded) = spawn_mock_server(vec![
        // 0: videos_list
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"dQw4w9WgXcQ","snippet":{"title":"ok"},"liveStreamingDetails":{}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 1: resolve_channel_handle
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"UC0123456789abcdef012345"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 2: playlist_items -> /playlists
        MockReply {
            status: 200,
            body: r#"{"items":[{"snippet":{"title":"My List"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 3: playlist_items -> /playlistItems
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 4: search_videos -> /search
        MockReply {
            status: 200,
            body: r#"{"items":[]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 5: test_connection (DB-YA-07)
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"dQw4w9WgXcQ"}]}"#.to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let key = "AIzaSyCORE_OPT_07_FIELDS";
    let api = YtApi::with_test_base_url(Some(key.to_string()), base);

    let vids = api.videos_list(&["dQw4w9WgXcQ"]).await.unwrap();
    // 空オブジェクト liveStreamingDetails: {} で has_details が true になること
    assert!(vids["dQw4w9WgXcQ"].meta.broadcast.has_details);
    assert_eq!(vids["dQw4w9WgXcQ"].meta.broadcast.is_live_now, Some(false));

    let ch = api.resolve_channel_handle("@demo").await.unwrap();
    assert_eq!(ch.as_deref(), Some("UC0123456789abcdef012345"));

    let pl = api.playlist_items("PLopt07", true).await.unwrap();
    assert_eq!(pl.title.as_deref(), Some("My List"));

    let search = api.search_videos("rust", 1, |_| false).await.unwrap();
    assert!(search.items.is_empty());

    let conn = api.test_connection(None).await;
    assert!(conn.ok);

    let reqs = recorded.lock().unwrap().clone();
    assert_eq!(reqs.len(), 6);

    // 共通: 全 6 リクエストで ?key= 非使用 & X-Goog-Api-Key ヘッダ送信
    for req in &reqs {
        assert!(!req.request_line.contains("key="), "{}", req.request_line);
        assert!(
            req.headers_lower
                .contains(&format!("x-goog-api-key: {key}").to_ascii_lowercase()),
            "missing header in {:?}",
            req.request_line
        );
    }

    // 0: /videos
    assert!(reqs[0].request_line.starts_with("GET /videos?"));
    assert!(reqs[0].request_line.contains("fields="));
    assert!(reqs[0].request_line.contains("prettyPrint=false"));
    assert!(
        reqs[0].request_line.contains("liveStreamingDetails%2C")
            || reqs[0].request_line.contains("liveStreamingDetails,"),
        "liveStreamingDetails must be requested as a whole object: {}",
        reqs[0].request_line
    );
    assert!(
        !reqs[0].request_line.contains("liveStreamingDetails%28")
            && !reqs[0].request_line.contains("liveStreamingDetails(")
            && !reqs[0].request_line.contains("liveStreamingDetails%2F")
            && !reqs[0].request_line.contains("liveStreamingDetails/"),
        "liveStreamingDetails must not be sub-expanded: {}",
        reqs[0].request_line
    );

    // 1: /channels
    assert!(reqs[1].request_line.starts_with("GET /channels?"));
    assert!(reqs[1].request_line.contains("fields=items%28id%29"));
    assert!(reqs[1].request_line.contains("prettyPrint=false"));

    // 2: /playlists
    assert!(reqs[2].request_line.starts_with("GET /playlists?"));
    assert!(
        reqs[2]
            .request_line
            .contains("fields=items%28snippet%2Ftitle%29"),
        "expected fields=items(snippet/title): {}",
        reqs[2].request_line
    );
    assert!(reqs[2].request_line.contains("prettyPrint=false"));

    // 3: /playlistItems
    assert!(reqs[3].request_line.starts_with("GET /playlistItems?"));
    assert!(reqs[3].request_line.contains("fields="));
    assert!(reqs[3].request_line.contains("prettyPrint=false"));

    // 4: /search
    assert!(reqs[4].request_line.starts_with("GET /search?"));
    assert!(reqs[4].request_line.contains("fields="));
    assert!(reqs[4].request_line.contains("prettyPrint=false"));

    // 5: test_connection (DB-YA-07 契約無変更)
    assert!(
        reqs[5]
            .request_line
            .starts_with("GET /videos?part=id&id=dQw4w9WgXcQ "),
        "DB-YA-07 contract must stay unchanged: {}",
        reqs[5].request_line
    );
    assert!(!reqs[5].request_line.contains("prettyPrint"));
    assert!(!reqs[5].request_line.contains("fields="));
}

/// CORE-OPT-07: Data API v3 の寛容型付き `Deserialize` が、単一フィールドの不正型混入や
/// 非オブジェクト配列要素があってもバッチ全体を失敗させず、不正フィールドを `None`/既定値へ倒して
/// 正常項目をそのまま返すこと（および JSON 構文不正は `YtApiError::Json` のままであること）を検証する。
#[tokio::test]
async fn data_api_lossy_deserialize_tolerates_mismatched_field_types_across_batch() {
    let (base, _) = spawn_mock_server(vec![
        // 0: videos_list（型揺れ混入＋空 liveStreamingDetails＋非オブジェクト liveStreamingDetails＋配列内異物＋正常項目）
        MockReply {
            status: 200,
            body: r#"{
                "items": [
                    "stray_string",
                    123,
                    null,
                    ["nested"],
                    {
                        "id": "vidBad00001",
                        "snippet": {
                            "title": 999,
                            "channelId": ["UCnotstr"],
                            "channelTitle": {"bad": true},
                            "description": 42,
                            "publishedAt": true,
                            "liveBroadcastContent": 1,
                            "thumbnails": "not_an_object"
                        },
                        "contentDetails": { "duration": 600 },
                        "statistics": { "viewCount": {"bad": 1} },
                        "liveStreamingDetails": {
                            "actualStartTime": 12345,
                            "actualEndTime": ["bad"],
                            "scheduledStartTime": true
                        }
                    },
                    {
                        "id": "vidLiveEmpty",
                        "snippet": { "title": "Empty Details", "liveBroadcastContent": "none" },
                        "liveStreamingDetails": {}
                    },
                    {
                        "id": "vidBadDetail",
                        "snippet": { "title": "Non-Object Details" },
                        "liveStreamingDetails": ["not_an_object"]
                    },
                    {
                        "id": 98765,
                        "snippet": { "title": "Non-String Id" }
                    },
                    {
                        "id": "vidGood0001",
                        "snippet": {
                            "title": "Healthy Video",
                            "channelId": "UC0123456789abcdef012345",
                            "channelTitle": "Good CH",
                            "description": "hello",
                            "publishedAt": "2026-11-27T10:00:00Z",
                            "thumbnails": {
                                "maxres": { "url": 123 },
                                "high": { "url": "https://i.ytimg.com/vi/vidGood0001/hqdefault.jpg" }
                            }
                        },
                        "contentDetails": { "duration": "PT5M" },
                        "statistics": { "viewCount": "1234" }
                    }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        // 1: resolve_channel_handle（items 内に非文字列 id）
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":12345}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 2: playlist_items -> /playlists（title が数値でも NotFound にせず None へ倒す）
        MockReply {
            status: 200,
            body: r#"{"items":[{"snippet":{"title":12345}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 3: playlist_items -> /playlistItems（不正型混入＋正常項目＋不正型 nextPageToken）
        MockReply {
            status: 200,
            body: r#"{
                "nextPageToken": 999,
                "items": [
                    "stray",
                    {
                        "status": { "privacyStatus": "public" },
                        "snippet": {
                            "title": 404,
                            "videoOwnerChannelId": 123,
                            "videoOwnerChannelTitle": ["bad"],
                            "resourceId": { "videoId": "dQw4w9WgXcQ" },
                            "thumbnails": 123
                        },
                        "contentDetails": { "videoPublishedAt": false }
                    },
                    {
                        "status": { "privacyStatus": 1 },
                        "snippet": { "resourceId": { "videoId": "jNQXAC9IVRw" } }
                    }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        // 4: search_videos -> /search（不正型 id 混入＋正常 id）
        MockReply {
            status: 200,
            body: r#"{
                "nextPageToken": false,
                "items": [
                    "bad",
                    { "id": "not_an_object" },
                    { "id": { "videoId": 12345 } },
                    { "id": { "videoId": "dQw4w9WgXcQ" } }
                ]
            }"#
            .to_string(),
            delay: Duration::ZERO,
        },
        // 5: search_videos -> /videos 補完
        MockReply {
            status: 200,
            body: r#"{"items":[{"id":"dQw4w9WgXcQ","snippet":{"title":"Found"}}]}"#.to_string(),
            delay: Duration::ZERO,
        },
        // 6: JSON 構文エラーは依然として YtApiError::Json を返す
        MockReply {
            status: 200,
            body: "{broken json".to_string(),
            delay: Duration::ZERO,
        },
    ])
    .await;

    let api = YtApi::with_test_base_url(Some("AIzaSyLOSSY_TEST".to_string()), base);

    // 0: videos_list
    let map = api
        .videos_list(&["vidBad00001", "vidLiveEmpty", "vidBadDetail", "vidGood0001"])
        .await
        .unwrap();
    assert_eq!(map.len(), 4);

    let bad = &map["vidBad00001"];
    assert_eq!(bad.video_ref.title, "");
    assert_eq!(bad.video_ref.channel_id, None);
    assert_eq!(bad.video_ref.channel_title, None);
    assert_eq!(bad.meta.description, "");
    assert_eq!(bad.meta.published_at, None);
    assert_eq!(bad.duration_sec, None);
    assert_eq!(bad.view_count, None);
    assert!(bad.meta.broadcast.has_details);
    assert_eq!(bad.meta.broadcast.start_ms, None);
    assert_eq!(bad.meta.broadcast.end_ms, None);
    assert_eq!(bad.meta.broadcast.scheduled_start_ms, None);
    assert_eq!(
        bad.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/vidBad00001/hqdefault.jpg")
    );

    assert!(map["vidLiveEmpty"].meta.broadcast.has_details);
    assert!(!map["vidBadDetail"].meta.broadcast.has_details);

    let good = &map["vidGood0001"];
    assert_eq!(good.video_ref.title, "Healthy Video");
    assert_eq!(good.duration_sec, Some(300));
    assert_eq!(good.view_count, Some(1234));
    assert_eq!(
        good.video_ref.thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/vidGood0001/hqdefault.jpg")
    );

    // 1: resolve_channel_handle
    assert_eq!(api.resolve_channel_handle("@bad").await.unwrap(), None);

    // 2 & 3: playlist_items
    let pl = api.playlist_items("PLlossy01", true).await.unwrap();
    assert_eq!(pl.title, None);
    assert_eq!(pl.items.len(), 1);
    assert_eq!(pl.items[0].video_ref.video_id, "dQw4w9WgXcQ");
    assert_eq!(pl.items[0].video_ref.title, "");
    assert_eq!(pl.items[0].video_ref.channel_id, None);
    assert_eq!(pl.items[0].published_at, None);

    // 4 & 5: search_videos
    let search = api.search_videos("lossy", 1, |_| false).await.unwrap();
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].video_id, "dQw4w9WgXcQ");
    assert!(!search.has_more);

    // 6: JSON 構文不正は YtApiError::Json のまま
    let err = api.videos_list(&["dQw4w9WgXcQ"]).await.unwrap_err();
    assert!(matches!(err, YtApiError::Json(_)));
}
