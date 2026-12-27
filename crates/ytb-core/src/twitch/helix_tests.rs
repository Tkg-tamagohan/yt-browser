use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::model::{ChannelKey, MediaId};

use super::{
    resolve_thumbnail_template, HelixAuth, HelixError, HelixVideoType, TwitchHelixClient,
    MAX_HELIX_BATCH,
};

struct CapturedRequest {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target, ""),
    };
    let query: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
        .into_owned()
        .collect();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Some(CapturedRequest {
        method,
        path,
        query,
        headers,
    })
}

async fn spawn_mock_helix<F>(handler: F) -> (String, Arc<Mutex<Vec<CapturedRequest>>>)
where
    F: Fn(usize, &CapturedRequest) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        let mut idx = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let captured_req = Arc::clone(&captured_bg);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(req) = read_http_request(&mut stream).await {
                    let cur_idx = {
                        let mut list = captured_req.lock().expect("lock");
                        let n = list.len();
                        list.push(req);
                        n
                    };
                    let resp = {
                        let list = captured_req.lock().expect("lock");
                        handler(cur_idx, &list[cur_idx])
                    };
                    let reason = match resp.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut extra = String::new();
                    for (k, v) in resp.headers {
                        extra.push_str(&format!("{k}: {v}\r\n"));
                    }
                    let wire = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.status,
                        resp.body.len(),
                        resp.body
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                }
            });
            idx = idx.wrapping_add(1);
            let _ = idx;
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), captured)
}

fn mock_client(base: &str) -> TwitchHelixClient {
    crate::util::http::ensure_rustls_provider();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client");
    TwitchHelixClient::with_base_url_and_config(
        client,
        base,
        Duration::from_secs(3),
        3,
        Duration::from_secs(30),
    )
}

fn sample_auth() -> HelixAuth {
    let cid = format!("{}{}", "mock_cid_", "helix01");
    let tok = format!("{}{}", "mock_tok_", "helix_secret_01");
    HelixAuth::new(cid, tok).expect("auth")
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
}

/// HELIX-01: `HelixAuth`・`TwitchHelixClient` の `Debug` 出力が機微値を伏せ字化し、
/// 認証ヘッダが正規形式で送信される。不正資格情報は通信前に拒否される。
#[tokio::test]
async fn helix_01_auth_redaction_headers_and_validation() {
    let cid = format!("{}{}", "cid_val_", "redacted01");
    let tok = format!("{}{}", "tok_val_", "redacted99");
    let auth = HelixAuth::new(&cid, &tok).expect("valid auth");
    let auth_dbg = format!("{auth:?}");
    assert!(!auth_dbg.contains(&cid));
    assert!(!auth_dbg.contains(&tok));
    assert!(auth_dbg.contains("***"));

    assert!(matches!(
        HelixAuth::new("  ", &tok),
        Err(HelixError::InvalidCredential)
    ));
    assert!(matches!(
        HelixAuth::new(&cid, "bad token with space"),
        Err(HelixError::InvalidCredential)
    ));
    assert!(matches!(
        HelixAuth::new(&cid, "bad\r\ntoken"),
        Err(HelixError::InvalidCredential)
    ));

    let (base, captured) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "id": "37402112",
                    "login": "Shroud",
                    "display_name": "shroud",
                    "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/shroud.png"
                }]
            }),
        )
    })
    .await;

    let helix = mock_client(&base);
    let users = helix
        .get_users_by_logins(&auth, &["Shroud"])
        .await
        .expect("users ok");
    assert_eq!(users.len(), 1);
    assert_eq!(
        users[0].channel_key(),
        ChannelKey::TwitchUser("37402112".to_string())
    );
    assert_eq!(users[0].login, "shroud");

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/users");
    assert!(reqs[0]
        .headers
        .contains(&("authorization".to_string(), format!("Bearer {tok}"))));
    assert!(reqs[0].headers.contains(&("client-id".to_string(), cid)));
}

/// HELIX-02: `/users` が 100 件超を自動チャンク分割・重複排除し、`ChannelKey::TwitchUser` へ正規化する。
/// 空入力は HTTP 要求を送らず、不正入力は拒否する。
#[tokio::test]
async fn helix_02_users_chunks_over_100_and_deduplicates() {
    let (base, captured) = spawn_mock_helix(|_idx, req| {
        let data: Vec<serde_json::Value> = req
            .query
            .iter()
            .filter(|(k, _)| k == "login")
            .enumerate()
            .map(|(i, (_, login))| {
                let numeric_id = 10000
                    + login
                        .strip_prefix("user")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(i as u64);
                serde_json::json!({
                    "id": numeric_id.to_string(),
                    "login": login,
                    "display_name": login.to_ascii_uppercase(),
                    "profile_image_url": "https://evil.example/spoof.png"
                })
            })
            .collect();
        MockResponse::json(200, serde_json::json!({ "data": data }))
    })
    .await;

    let helix = mock_client(&base);
    let auth = sample_auth();

    assert!(helix
        .get_users_by_logins(&auth, &[])
        .await
        .unwrap()
        .is_empty());
    assert!(helix.get_users_by_ids(&auth, &[]).await.unwrap().is_empty());
    assert!(captured.lock().expect("lock").is_empty());

    assert!(matches!(
        helix.get_users_by_logins(&auth, &["bad/login"]).await,
        Err(HelixError::InvalidInput)
    ));
    assert!(matches!(
        helix.get_users_by_ids(&auth, &["not_numeric"]).await,
        Err(HelixError::InvalidInput)
    ));

    let owned_logins: Vec<String> = (0..205).map(|i| format!("user{i}")).collect();
    let mut refs: Vec<&str> = owned_logins.iter().map(String::as_str).collect();
    // 大文字重複を入れて重複排除を確認
    refs.push("USER0");
    refs.push("user100");

    let users = helix
        .get_users_by_logins(&auth, &refs)
        .await
        .expect("chunked users");
    assert_eq!(users.len(), 205);
    assert_eq!(
        users[0].channel_key(),
        ChannelKey::TwitchUser("10000".to_string())
    );
    assert_eq!(users[0].profile_image_url, None);

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[0].query.iter().filter(|(k, _)| k == "login").count(),
        MAX_HELIX_BATCH
    );
    assert_eq!(
        reqs[1].query.iter().filter(|(k, _)| k == "login").count(),
        MAX_HELIX_BATCH
    );
    assert_eq!(
        reqs[2].query.iter().filter(|(k, _)| k == "login").count(),
        5
    );
}

/// HELIX-03: `/streams` が 100 件超チャンク分割・`type=live`・`first=100` 送信を行い、
/// `{width}x{height}` テンプレート解決と開始時刻 UTC `+00:00` 正規化を実施する。
#[tokio::test]
async fn helix_03_streams_chunking_and_template_resolution() {
    let (base, captured) = spawn_mock_helix(|idx, req| {
        assert_eq!(req.path, "/streams");
        assert!(req.query.contains(&("type".to_string(), "live".to_string())));
        assert!(req.query.contains(&("first".to_string(), "100".to_string())));
        if idx == 0 {
            MockResponse::json(
                200,
                serde_json::json!({
                    "data": [{
                        "id": "5550001",
                        "user_id": "1001",
                        "user_login": "StreamerA",
                        "user_name": "StreamerA",
                        "game_name": "FPS",
                        "type": "live",
                        "title": "Live Test",
                        "viewer_count": 4200,
                        "started_at": "2026-12-27T01:02:03Z",
                        "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_streamera-{width}x{height}.jpg"
                    }]
                }),
            )
        } else {
            MockResponse::json(200, serde_json::json!({ "data": [] }))
        }
    })
    .await;

    let helix = mock_client(&base);
    let auth = sample_auth();
    let owned_ids: Vec<String> = (1000..1120).map(|i| i.to_string()).collect();
    let refs: Vec<&str> = owned_ids.iter().map(String::as_str).collect();

    let streams = helix
        .get_streams_by_user_ids(&auth, &refs)
        .await
        .expect("streams ok");
    assert_eq!(streams.len(), 1);
    let s = &streams[0];
    assert!(s.is_live());
    assert_eq!(s.media_id(), MediaId::TwitchLive("streamera".to_string()));
    assert_eq!(s.channel_key(), ChannelKey::TwitchUser("1001".to_string()));
    assert_eq!(s.started_at.as_deref(), Some("2026-12-27T01:02:03+00:00"));
    assert!(s.started_at_ms.is_some());
    assert_eq!(
        s.thumbnail_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/previews-ttv/live_user_streamera-640x360.jpg")
    );

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].query.iter().filter(|(k, _)| k == "user_id").count(),
        100
    );
    assert_eq!(
        reqs[1].query.iter().filter(|(k, _)| k == "user_id").count(),
        20
    );

    // テンプレート解決の境界確認（%{width}x%{height} と未解決/非許可ホスト）
    assert_eq!(
        resolve_thumbnail_template(
            "https://vod-secure.twitch.tv/thumb/thumb0-%{width}x%{height}.jpg",
            320,
            180
        )
        .as_deref(),
        Some("https://vod-secure.twitch.tv/thumb/thumb0-320x180.jpg")
    );
    assert_eq!(
        resolve_thumbnail_template(
            "https://static-cdn.jtvnw.net/preview-{width}x{unknown}.jpg",
            640,
            360
        ),
        None
    );
    assert_eq!(
        resolve_thumbnail_template(
            "https://evil.example/preview-{width}x{height}.jpg",
            640,
            360
        ),
        None
    );
}

/// HELIX-04: `/videos` が `type=archive`・`MediaId::TwitchVod`・UTC `+00:00` 正規化・`%{width}x%{height}` 解決を行う。
#[tokio::test]
async fn helix_04_videos_archive_normalization() {
    let (base, captured) = spawn_mock_helix(|_idx, req| {
        assert_eq!(req.path, "/videos");
        assert!(req.query.contains(&("user_id".to_string(), "37402112".to_string())));
        assert!(req.query.contains(&("type".to_string(), "archive".to_string())));
        assert!(req.query.contains(&("first".to_string(), "20".to_string())));
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "id": "987654321",
                    "stream_id": "5550001",
                    "user_id": "37402112",
                    "user_login": "Shroud",
                    "user_name": "shroud",
                    "title": "Past Broadcast",
                    "description": "VOD desc",
                    "created_at": "2026-12-26T22:00:00Z",
                    "published_at": "2026-12-26T22:00:05.500Z",
                    "thumbnail_url": "https://vod-secure.twitch.tv/cf/thumb0-%{width}x%{height}.jpg",
                    "type": "archive",
                    "duration": "3h12m5s",
                    "view_count": 12345
                }],
                "pagination": { "cursor": "next_vod_cursor" }
            }),
        )
    })
    .await;

    let helix = mock_client(&base);
    let auth = sample_auth();
    let page = helix
        .get_videos(&auth, "37402112", HelixVideoType::Archive, 20, None)
        .await
        .expect("videos ok");
    assert_eq!(page.cursor.as_deref(), Some("next_vod_cursor"));
    assert_eq!(page.data.len(), 1);
    let v = &page.data[0];
    assert_eq!(v.media_id(), MediaId::TwitchVod("987654321".to_string()));
    assert_eq!(
        v.channel_key(),
        ChannelKey::TwitchUser("37402112".to_string())
    );
    assert_eq!(v.published_at.as_deref(), Some("2026-12-26T22:00:05+00:00"));
    assert_eq!(v.created_at.as_deref(), Some("2026-12-26T22:00:00+00:00"));
    assert_eq!(
        v.thumbnail_url.as_deref(),
        Some("https://vod-secure.twitch.tv/cf/thumb0-640x360.jpg")
    );
    assert_eq!(captured.lock().expect("lock").len(), 1);
}

/// HELIX-05: `/channels/followed` が通常ページネーション・重複 ID 排除・重複カーソル抑止・上限ページ打ち切りを行う。
#[tokio::test]
async fn helix_05_followed_channels_pagination_guards() {
    // 1. 正常 2 ページ + ページ間重複 broadcaster_id 排除
    let (base_ok, cap_ok) = spawn_mock_helix(|idx, req| {
        assert_eq!(req.path, "/channels/followed");
        if idx == 0 {
            MockResponse::json(
                200,
                serde_json::json!({
                    "data": [
                        {
                            "broadcaster_id": "101",
                            "broadcaster_login": "Alpha",
                            "broadcaster_name": "Alpha",
                            "followed_at": "2025-01-01T00:00:00Z"
                        }
                    ],
                    "pagination": { "cursor": "cur_page_2" }
                }),
            )
        } else {
            assert!(req
                .query
                .contains(&("after".to_string(), "cur_page_2".to_string())));
            MockResponse::json(
                200,
                serde_json::json!({
                    "data": [
                        {
                            "broadcaster_id": "101",
                            "broadcaster_login": "alpha",
                            "broadcaster_name": "Alpha",
                            "followed_at": "2025-01-01T00:00:00Z"
                        },
                        {
                            "broadcaster_id": "202",
                            "broadcaster_login": "beta",
                            "broadcaster_name": "Beta",
                            "followed_at": "2025-02-01T12:00:00Z"
                        }
                    ],
                    "pagination": {}
                }),
            )
        }
    })
    .await;

    let auth = sample_auth();
    let res = mock_client(&base_ok)
        .get_followed_channels(&auth, "999", 10)
        .await
        .expect("followed ok");
    assert!(!res.truncated);
    assert_eq!(res.channels.len(), 2);
    assert_eq!(res.channels[0].broadcaster_login, "alpha");
    assert_eq!(
        res.channels[0].followed_at.as_deref(),
        Some("2025-01-01T00:00:00+00:00")
    );
    assert_eq!(
        res.channels[1].channel_key(),
        ChannelKey::TwitchUser("202".to_string())
    );
    assert_eq!(cap_ok.lock().expect("lock").len(), 2);

    // 2. 重複カーソル抑止
    let (base_dup, cap_dup) = spawn_mock_helix(|idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "broadcaster_id": (300 + idx).to_string(),
                    "broadcaster_login": format!("dup{idx}"),
                    "broadcaster_name": format!("Dup{idx}"),
                    "followed_at": "2025-03-01T00:00:00Z"
                }],
                "pagination": { "cursor": "same_cursor" }
            }),
        )
    })
    .await;

    let dup_res = mock_client(&base_dup)
        .get_followed_channels(&auth, "999", 10)
        .await
        .expect("dup cursor stops gracefully");
    assert!(dup_res.truncated);
    assert_eq!(dup_res.channels.len(), 2);
    assert_eq!(cap_dup.lock().expect("lock").len(), 2);

    // 3. max_pages 上限打切り
    let (base_cap, cap_reqs) = spawn_mock_helix(|idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "broadcaster_id": (400 + idx).to_string(),
                    "broadcaster_login": format!("cap{idx}"),
                    "broadcaster_name": format!("Cap{idx}"),
                    "followed_at": "2025-04-01T00:00:00Z"
                }],
                "pagination": { "cursor": format!("cur_{idx}") }
            }),
        )
    })
    .await;

    let cap_res = mock_client(&base_cap)
        .get_followed_channels(&auth, "999", 2)
        .await
        .expect("max_pages stops gracefully");
    assert!(cap_res.truncated);
    assert_eq!(cap_res.channels.len(), 2);
    assert_eq!(cap_reqs.lock().expect("lock").len(), 2);

    // 4. 非空かつ上限超過（不正）カーソルでも truncated = true として打ち切る
    let oversized = "c".repeat(600);
    let (base_bad_cur, _cap_bad_cur) = spawn_mock_helix(move |_idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "broadcaster_id": "501",
                    "broadcaster_login": "badcur",
                    "broadcaster_name": "BadCur",
                    "followed_at": "2025-05-01T00:00:00Z"
                }],
                "pagination": { "cursor": oversized }
            }),
        )
    })
    .await;

    let bad_cur_res = mock_client(&base_bad_cur)
        .get_followed_channels(&auth, "999", 5)
        .await
        .expect("oversized cursor stops with truncated = true");
    assert!(bad_cur_res.truncated);
    assert_eq!(bad_cur_res.channels.len(), 1);
}

/// HELIX-06: HTTP 401 が `HelixError::Unauthorized` として明示区分され、
/// 429 / `Ratelimit-Remaining: 0` / 連続 5xx が後続要求をネットワーク送信前に遮断する。
#[tokio::test]
async fn helix_06_unauthorized_rate_limit_and_circuit_breaker() {
    let auth = sample_auth();

    // 1. HTTP 401 区分
    let (base_401, _) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(
            401,
            serde_json::json!({ "error": "Unauthorized", "message": "secret_leak_check" }),
        )
    })
    .await;
    let err_401 = mock_client(&base_401)
        .get_users_by_ids(&auth, &["100"])
        .await
        .expect_err("must be 401");
    assert!(err_401.is_unauthorized());
    assert!(matches!(err_401, HelixError::Unauthorized));
    assert!(!err_401.to_string().contains("secret_leak_check"));

    // 2. Ratelimit-Remaining: 0 -> 初回 200 成功後に次要求を通信せず RateLimited で遮断
    let reset_future = now_epoch() + 15;
    let (base_rl, cap_rl) = spawn_mock_helix(move |_idx, _req| {
        MockResponse::json(200, serde_json::json!({ "data": [] }))
            .with_header("Ratelimit-Remaining", "0")
            .with_header("Ratelimit-Reset", reset_future.to_string())
    })
    .await;
    let client_rl = mock_client(&base_rl);
    assert!(client_rl.get_users_by_ids(&auth, &["100"]).await.is_ok());
    let snap = client_rl.rate_limit_snapshot();
    assert_eq!(snap.remaining, Some(0));
    assert!(snap.rate_limited_for_secs > 0);
    assert!(matches!(
        client_rl.get_users_by_ids(&auth, &["100"]).await,
        Err(HelixError::RateLimited { retry_after_secs }) if retry_after_secs > 0
    ));
    assert_eq!(cap_rl.lock().expect("lock").len(), 1);

    // 3. HTTP 429
    let reset_429 = now_epoch() + 20;
    let (base_429, cap_429) = spawn_mock_helix(move |_idx, _req| {
        MockResponse::json(429, serde_json::json!({ "error": "Too Many Requests" }))
            .with_header("Ratelimit-Reset", reset_429.to_string())
    })
    .await;
    let client_429 = mock_client(&base_429);
    assert!(matches!(
        client_429.get_users_by_ids(&auth, &["100"]).await,
        Err(HelixError::RateLimited { retry_after_secs }) if retry_after_secs > 0
    ));
    assert!(matches!(
        client_429.get_users_by_ids(&auth, &["100"]).await,
        Err(HelixError::RateLimited { .. })
    ));
    assert_eq!(cap_429.lock().expect("lock").len(), 1);

    // 4. 連続 5xx によるサーキットブレーカー開放（しきい値 3）
    let (base_500, cap_500) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(503, serde_json::json!({ "error": "Unavailable" }))
    })
    .await;
    let client_500 = mock_client(&base_500);
    for _ in 0..3 {
        assert!(matches!(
            client_500.get_users_by_ids(&auth, &["100"]).await,
            Err(HelixError::ApiError { status: 503 })
        ));
    }
    assert!(matches!(
        client_500.get_users_by_ids(&auth, &["100"]).await,
        Err(HelixError::CircuitOpen { retry_after_secs }) if retry_after_secs > 0
    ));
    assert_eq!(cap_500.lock().expect("lock").len(), 3);
}

/// HELIX-07: 応答内の不正 `id` / `login` や非 JSON を `InvalidResponse` で拒否する。
#[tokio::test]
async fn helix_07_rejects_malformed_server_payloads() {
    let auth = sample_auth();
    let (base_bad_id, _) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "id": "evil_non_numeric",
                    "login": "oklogin",
                    "display_name": "OK"
                }]
            }),
        )
    })
    .await;
    assert!(matches!(
        mock_client(&base_bad_id)
            .get_users_by_logins(&auth, &["oklogin"])
            .await,
        Err(HelixError::InvalidResponse)
    ));

    let (base_bad_vod, _) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "id": "not-a-number",
                    "user_id": "100",
                    "user_login": "oklogin",
                    "title": "Bad VOD"
                }]
            }),
        )
    })
    .await;
    assert!(matches!(
        mock_client(&base_bad_vod)
            .get_archive_videos(&auth, "100", 10)
            .await,
        Err(HelixError::InvalidResponse)
    ));
}

/// HELIX-08: `get_streams_by_user_logins` の正規化とリダイレクト非追跡（302 で `ApiError`）および
/// 上限超過ボディ（`ResponseTooLarge`）を検証する。
#[tokio::test]
async fn helix_08_stream_logins_no_redirect_and_bounded_body() {
    let auth = sample_auth();

    let (base_login, cap_login) = spawn_mock_helix(|_idx, req| {
        assert_eq!(req.path, "/streams");
        assert!(req
            .query
            .contains(&("user_login".to_string(), "shroud".to_string())));
        MockResponse::json(
            200,
            serde_json::json!({
                "data": [{
                    "id": "888",
                    "user_id": "37402112",
                    "user_login": "shroud",
                    "user_name": "shroud",
                    "type": "live",
                    "title": "Login stream",
                    "started_at": "2026-12-27T01:00:00Z",
                    "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-{width}x{height}.jpg"
                }]
            }),
        )
    })
    .await;
    let streams = mock_client(&base_login)
        .get_streams_by_user_logins(&auth, &["Shroud", "shroud"])
        .await
        .expect("streams by login");
    assert_eq!(streams.len(), 1);
    assert_eq!(
        streams[0].media_id(),
        MediaId::TwitchLive("shroud".to_string())
    );
    assert_eq!(
        cap_login.lock().expect("lock")[0]
            .query
            .iter()
            .filter(|(k, _)| k == "user_login")
            .count(),
        1
    );

    let (base_redir, _) = spawn_mock_helix(|_idx, _req| {
        MockResponse::json(302, serde_json::json!({}))
            .with_header("Location", "https://evil.example/steal")
    })
    .await;
    assert!(matches!(
        mock_client(&base_redir)
            .get_users_by_ids(&auth, &["100"])
            .await,
        Err(HelixError::ApiError { status: 302 })
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let _ = read_http_request(&mut stream).await;
            let wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                3 * 1024 * 1024
            );
            let _ = stream.write_all(wire.as_bytes()).await;
        }
    });
    assert!(matches!(
        mock_client(&format!("http://127.0.0.1:{}", addr.port()))
            .get_users_by_ids(&auth, &["100"])
            .await,
        Err(HelixError::ResponseTooLarge)
    ));
}

/// HELIX-09: `200 OK` ヘッダ受信後にボディ転送が切断され続ける場合でも
/// 失敗カウンタがリセットされずサーキットブレーカーが開くことを検証する。
#[tokio::test]
async fn helix_09_truncated_200_body_opens_circuit_breaker() {
    let auth = sample_auth();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_http_request(&mut stream).await.is_some() {
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let wire = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"data\":[";
                let _ = stream.write_all(wire.as_bytes()).await;
            }
        }
    });

    let client = mock_client(&format!("http://127.0.0.1:{}", addr.port()));
    for _ in 0..3 {
        assert!(matches!(
            client.get_users_by_ids(&auth, &["100"]).await,
            Err(HelixError::Http(_))
        ));
    }
    assert!(matches!(
        client.get_users_by_ids(&auth, &["100"]).await,
        Err(HelixError::CircuitOpen { retry_after_secs }) if retry_after_secs > 0
    ));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    srv.abort();
}

/// HELIX-10: `HelixAuth::matches_access_token` が入力の前後空白をトリムして比較する。
#[test]
fn helix_10_matches_access_token_trims_input() {
    let cid = format!("{}{}", "cid_", "trim_01");
    let tok = format!("{}{}", "tok_", "trim_01");
    let padded = format!("  {tok}  ");
    let auth = HelixAuth::new(&cid, &padded).expect("valid auth");
    assert!(auth.matches_access_token(&tok));
    assert!(auth.matches_access_token(&padded));
    assert!(!auth.matches_access_token("other_token"));
}
