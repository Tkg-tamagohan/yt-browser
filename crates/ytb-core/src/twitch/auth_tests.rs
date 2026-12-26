use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::AUTHORIZATION;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::{
    build_auth_headers, is_token_expiring, resolve_client_id, DeviceCodeResponse, TokenResponse,
    TokenValidation, TwitchAuthClient, TwitchAuthError, TwitchEndpoints, HEADER_CLIENT_ID,
    TOKEN_REFRESH_SKEW_SECS, TWITCH_DEVICE_GRANT_TYPE, TWITCH_OAUTH_SCOPE,
};

struct CapturedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

type MockResponse = (u16, String);

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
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
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_end = (body_start + content_length).min(buf.len());
    let body = String::from_utf8_lossy(&buf[body_start..body_end]).to_string();
    Some(CapturedRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<CapturedRequest>>>)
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
            let cur_idx = idx;
            idx += 1;
            tokio::spawn(async move {
                if let Some(req) = read_http_request(&mut stream).await {
                    let (status, body) = handler(cur_idx, &req);
                    captured_req.lock().expect("lock").push(req);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), captured)
}

fn mock_client(base: &str) -> TwitchAuthClient {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client");
    TwitchAuthClient::with_endpoints(
        client,
        TwitchEndpoints {
            device_url: format!("{base}/oauth2/device"),
            token_url: format!("{base}/oauth2/token"),
            validate_url: format!("{base}/oauth2/validate"),
            revoke_url: format!("{base}/oauth2/revoke"),
            allow_test_verification_uri: true,
        },
        Duration::from_secs(3),
        Duration::from_millis(60),
        Duration::from_millis(15),
    )
}

fn rt_val(prefix: &str, suffix: &str) -> String {
    format!("{prefix}{suffix}")
}

/// TWAUTH-01: Device Code 要求が固定最小スコープと form body を送り、不正な `verification_uri` を拒否する。
#[tokio::test]
async fn twauth_01_request_device_code_sends_fixed_scope_and_validates_uri() {
    let client_id = rt_val("mock_cid_", "0001");
    let device_code = rt_val("mock_dev_", "code_01");
    let user_code = rt_val("ABCD-", "EFGH");
    let dev_resp_code = device_code.clone();
    let usr_resp_code = user_code.clone();

    let (base, captured) = spawn_mock_server(move |_idx, _req| {
        (
            200,
            serde_json::json!({
                "device_code": dev_resp_code,
                "expires_in": 1800,
                "interval": 5,
                "user_code": usr_resp_code,
                "verification_uri": "https://www.twitch.tv/activate"
            })
            .to_string(),
        )
    })
    .await;

    let auth = mock_client(&base);
    let resp = auth
        .request_device_code(&client_id)
        .await
        .expect("device ok");
    assert_eq!(resp.device_code, device_code);
    assert_eq!(resp.user_code, user_code);
    assert_eq!(resp.expires_in, 1800);
    assert_eq!(resp.interval, 5);
    assert_eq!(resp.verification_uri, "https://www.twitch.tv/activate");

    {
        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/oauth2/device");
        let form: Vec<(String, String)> = url::form_urlencoded::parse(reqs[0].body.as_bytes())
            .into_owned()
            .collect();
        assert!(form.contains(&("client_id".to_string(), client_id)));
        assert!(form.contains(&("scopes".to_string(), TWITCH_OAUTH_SCOPE.to_string())));
    }

    // フィッシング URI（非 Twitch ドメイン・userinfo 付き・非標準ポート）を拒否すること
    for bad_uri in [
        "https://evil-twitch.example/activate",
        "https://user:pass@www.twitch.tv/activate",
        "https://www.twitch.tv:8443/activate",
    ] {
        let bad_uri_owned = bad_uri.to_string();
        let (bad_base, _) = spawn_mock_server(move |_idx, _req| {
            (
                200,
                serde_json::json!({
                    "device_code": "dc_bad_01",
                    "expires_in": 1800,
                    "interval": 5,
                    "user_code": "WXYZ-1234",
                    "verification_uri": bad_uri_owned
                })
                .to_string(),
            )
        })
        .await;
        let bad_auth = mock_client(&bad_base);
        let err = bad_auth
            .request_device_code(&rt_val("mock_cid_", "0002"))
            .await
            .expect_err("invalid verification_uri must be rejected");
        assert!(
            matches!(err, TwitchAuthError::InvalidResponse),
            "uri={bad_uri} err={err:?}"
        );
    }
}

/// TWAUTH-02: ポーリングが `authorization_pending`（Twitch `message` 形式）と `slow_down`（RFC `error` 形式）を経てトークンを取得し、間隔増加が効く。
#[tokio::test]
async fn twauth_02_poll_handles_pending_slow_down_and_success() {
    let client_id = rt_val("mock_cid_", "poll");
    let device_code = rt_val("mock_dev_", "poll");
    let acc_tok = rt_val("mock_acc_", "poll_ok");
    let ref_tok = rt_val("mock_ref_", "poll_ok");
    let acc_json = acc_tok.clone();
    let ref_json = ref_tok.clone();
    let timestamps = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let ts_bg = Arc::clone(&timestamps);

    let (base, captured) = spawn_mock_server(move |idx, _req| {
        ts_bg.lock().expect("lock").push(Instant::now());
        match idx {
            0 => (
                400,
                serde_json::json!({"status": 400, "message": "authorization_pending"}).to_string(),
            ),
            1 => (
                400,
                serde_json::json!({"error": "slow_down", "error_description": "too fast"})
                    .to_string(),
            ),
            _ => (
                200,
                serde_json::json!({
                    "access_token": acc_json,
                    "refresh_token": ref_json,
                    "expires_in": 14400,
                    "scope": ["user:read:follows"],
                    "token_type": "bearer"
                })
                .to_string(),
            ),
        }
    })
    .await;

    let auth = mock_client(&base);
    let (_tx, mut rx) = watch::channel(false);
    let tokens = auth
        .poll_device_token_with_timing(
            &client_id,
            &device_code,
            Duration::from_millis(20),
            Duration::from_secs(5),
            &mut rx,
        )
        .await
        .expect("poll ok");
    assert_eq!(tokens.access_token, acc_tok);
    assert_eq!(tokens.refresh_token.as_deref(), Some(ref_tok.as_str()));
    assert_eq!(tokens.expires_in, Some(14400));
    assert_eq!(tokens.scope, vec!["user:read:follows".to_string()]);

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 3);
    let form: Vec<(String, String)> = url::form_urlencoded::parse(reqs[0].body.as_bytes())
        .into_owned()
        .collect();
    assert!(form.contains(&(
        "grant_type".to_string(),
        TWITCH_DEVICE_GRANT_TYPE.to_string()
    )));

    // slow_down 後の 2→3 回目の間隔が初回より延びていることを確認
    let ts = timestamps.lock().expect("lock");
    assert_eq!(ts.len(), 3);
    let after_slow_down = ts[2].duration_since(ts[1]);
    assert!(
        after_slow_down >= Duration::from_millis(55),
        "expected slow_down backoff >= 55ms, got {after_slow_down:?}"
    );
}

/// TWAUTH-03: `expired_token` / `invalid device code`、タイムアウト、およびキャンセルが確定的に失敗する。
#[tokio::test]
async fn twauth_03_poll_expired_timeout_and_cancel() {
    let cid = rt_val("mock_cid_", "err");
    let dc = rt_val("mock_dev_", "err");

    // 1) Twitch の "invalid device code" を ExpiredToken として返す
    let (exp_base, _) = spawn_mock_server(|_idx, _req| {
        (
            400,
            serde_json::json!({"status": 400, "message": "invalid device code"}).to_string(),
        )
    })
    .await;
    let (_tx, mut rx) = watch::channel(false);
    let err = mock_client(&exp_base)
        .poll_device_token_with_timing(
            &cid,
            &dc,
            Duration::from_millis(15),
            Duration::from_secs(2),
            &mut rx,
        )
        .await
        .expect_err("expired");
    assert!(matches!(err, TwitchAuthError::ExpiredToken), "{err:?}");

    // 2) キャンセル送信で即座に Cancelled
    let (pend_base, _) = spawn_mock_server(|_idx, _req| {
        (
            400,
            serde_json::json!({"status": 400, "message": "authorization_pending"}).to_string(),
        )
    })
    .await;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let auth = mock_client(&pend_base);
    let cid_c = cid.clone();
    let dc_c = dc.clone();
    let handle = tokio::spawn(async move {
        auth.poll_device_token_with_timing(
            &cid_c,
            &dc_c,
            Duration::from_secs(10),
            Duration::from_secs(30),
            &mut cancel_rx,
        )
        .await
    });
    cancel_tx.send(true).expect("send cancel");
    let cancel_err = handle.await.expect("join").expect_err("cancelled");
    assert!(
        matches!(cancel_err, TwitchAuthError::Cancelled),
        "{cancel_err:?}"
    );

    // 3) Sender ドロップ時も Cancelled でリークしない
    let (drop_tx, mut drop_rx) = watch::channel(false);
    drop(drop_tx);
    let drop_err = mock_client(&pend_base)
        .poll_device_token_with_timing(
            &cid,
            &dc,
            Duration::from_secs(10),
            Duration::from_secs(30),
            &mut drop_rx,
        )
        .await
        .expect_err("sender dropped");
    assert!(
        matches!(drop_err, TwitchAuthError::Cancelled),
        "{drop_err:?}"
    );

    // 4) deadline 超過で TimedOut
    let (_tx4, mut rx4) = watch::channel(false);
    let to_err = mock_client(&pend_base)
        .poll_device_token_with_timing(
            &cid,
            &dc,
            Duration::from_millis(80),
            Duration::from_millis(30),
            &mut rx4,
        )
        .await
        .expect_err("timeout");
    assert!(matches!(to_err, TwitchAuthError::TimedOut), "{to_err:?}");
}

/// TWAUTH-04: `validate` が `Authorization: Bearer` ヘッダを送り、`200` でユーザー情報、`401` で `Unauthorized` を返す。
#[tokio::test]
async fn twauth_04_validate_returns_user_info_and_handles_401() {
    let cid = rt_val("mock_cid_", "val");
    let tok = rt_val("mock_acc_", "val");
    let cid_json = cid.clone();
    let (base, captured) = spawn_mock_server(move |idx, _req| {
        if idx == 0 {
            (
                200,
                serde_json::json!({
                    "client_id": cid_json,
                    "login": "sample_user",
                    "scopes": ["user:read:follows"],
                    "user_id": "12345678",
                    "expires_in": 3600
                })
                .to_string(),
            )
        } else {
            (
                401,
                serde_json::json!({"status": 401, "message": "invalid access token"}).to_string(),
            )
        }
    })
    .await;

    let auth = mock_client(&base);
    let info = auth.validate_token(&tok).await.expect("validate ok");
    assert_eq!(info.client_id, cid);
    assert_eq!(info.login, "sample_user");
    assert_eq!(info.user_id, "12345678");
    assert_eq!(info.expires_in, Some(3600));

    let err = auth.validate_token(&tok).await.expect_err("401");
    assert!(matches!(err, TwitchAuthError::Unauthorized), "{err:?}");
    assert!(err.is_invalid_grant());

    let reqs = captured.lock().expect("lock");
    let expected_auth = format!("Bearer {tok}");
    assert!(reqs[0]
        .headers
        .iter()
        .any(|(k, v)| k == "authorization" && v == &expected_auth));
}

/// TWAUTH-05: `refresh_token` が `client_secret` なしで更新し、ローテーション後のトークンを返す。
#[tokio::test]
async fn twauth_05_refresh_token_public_client_rotates_and_detects_invalid_grant() {
    let cid = rt_val("mock_cid_", "ref");
    let old_rt = rt_val("mock_ref_", "old");
    let new_at = rt_val("mock_acc_", "new");
    let new_rt = rt_val("mock_ref_", "new");
    let new_at_json = new_at.clone();
    let new_rt_json = new_rt.clone();

    let (base, captured) = spawn_mock_server(move |idx, _req| {
        if idx == 0 {
            (
                200,
                serde_json::json!({
                    "access_token": new_at_json,
                    "refresh_token": new_rt_json,
                    "expires_in": 14000,
                    "scope": "user:read:follows",
                    "token_type": "bearer"
                })
                .to_string(),
            )
        } else {
            (
                400,
                serde_json::json!({"status": 400, "message": "Invalid refresh token"}).to_string(),
            )
        }
    })
    .await;

    let auth = mock_client(&base);
    let refreshed = auth.refresh_token(&cid, &old_rt).await.expect("refresh ok");
    assert_eq!(refreshed.access_token, new_at);
    assert_eq!(refreshed.refresh_token.as_deref(), Some(new_rt.as_str()));
    assert_eq!(refreshed.scope, vec!["user:read:follows".to_string()]);

    let err = auth
        .refresh_token(&cid, &new_rt)
        .await
        .expect_err("invalid grant");
    assert!(err.is_invalid_grant(), "{err:?}");

    let reqs = captured.lock().expect("lock");
    let form: Vec<(String, String)> = url::form_urlencoded::parse(reqs[0].body.as_bytes())
        .into_owned()
        .collect();
    assert!(form.contains(&("grant_type".to_string(), "refresh_token".to_string())));
    assert!(form.contains(&("client_id".to_string(), cid)));
    assert!(form.contains(&("refresh_token".to_string(), old_rt)));
    assert!(!form.iter().any(|(k, _)| k == "client_secret"));
}

/// TWAUTH-06: `revoke_token` が `POST /oauth2/revoke` で `client_id` と `token` を送る。
#[tokio::test]
async fn twauth_06_revoke_token_sends_form_and_reports_error() {
    let cid = rt_val("mock_cid_", "rev");
    let tok = rt_val("mock_acc_", "rev");
    let (base, captured) = spawn_mock_server(|idx, _req| {
        if idx == 0 {
            (200, String::new())
        } else {
            (
                400,
                serde_json::json!({"status": 400, "message": "Invalid token"}).to_string(),
            )
        }
    })
    .await;

    let auth = mock_client(&base);
    auth.revoke_token(&cid, &tok).await.expect("revoke ok");
    let err = auth
        .revoke_token(&cid, &tok)
        .await
        .expect_err("revoke error");
    assert!(matches!(
        err,
        TwitchAuthError::OAuthError { status: 400, .. }
    ));

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/oauth2/revoke");
    let form: Vec<(String, String)> = url::form_urlencoded::parse(reqs[0].body.as_bytes())
        .into_owned()
        .collect();
    assert!(form.contains(&("client_id".to_string(), cid)));
    assert!(form.contains(&("token".to_string(), tok)));
}

/// TWAUTH-07: `set_sensitive(true)`、カスタム `Debug` 伏せ字、`without_url()`、期限猶予・Client ID 解決を検証する。
#[tokio::test]
async fn twauth_07_header_sensitivity_debug_redaction_and_helpers() {
    let cid = rt_val("mock_cid_", "sec");
    let acc = rt_val("mock_acc_", "sec_value");
    let ref_t = rt_val("mock_ref_", "sec_value");
    let dev = rt_val("mock_dev_", "sec_value");
    let usr = rt_val("USER-", "9999");

    let headers = build_auth_headers(&cid, &acc).expect("headers");
    assert!(headers.get(AUTHORIZATION).expect("auth").is_sensitive());
    assert!(headers.get(HEADER_CLIENT_ID).expect("cid").is_sensitive());

    let dc_dbg = format!(
        "{:?}",
        DeviceCodeResponse {
            device_code: dev.clone(),
            expires_in: 1800,
            interval: 5,
            user_code: usr.clone(),
            verification_uri: "https://www.twitch.tv/activate".to_string(),
        }
    );
    assert!(!dc_dbg.contains(&dev));
    assert!(!dc_dbg.contains(&usr));

    let tok_dbg = format!(
        "{:?}",
        TokenResponse {
            access_token: acc.clone(),
            refresh_token: Some(ref_t.clone()),
            expires_in: Some(3600),
            scope: vec!["user:read:follows".to_string()],
            token_type: "bearer".to_string(),
        }
    );
    assert!(!tok_dbg.contains(&acc));
    assert!(!tok_dbg.contains(&ref_t));

    let val_dbg = format!(
        "{:?}",
        TokenValidation {
            client_id: cid.clone(),
            login: "alice".to_string(),
            scopes: vec![],
            user_id: "42".to_string(),
            expires_in: Some(100),
        }
    );
    assert!(!val_dbg.contains(&cid));

    // HTTP 接続失敗時に URL が Display および reqwest::Error::url() へ残らないこと
    let dead_auth = mock_client("http://127.0.0.1:1");
    let err = dead_auth.validate_token(&acc).await.expect_err("conn fail");
    match &err {
        TwitchAuthError::Http(e) => assert!(e.url().is_none(), "without_url failed: {e:?}"),
        other => panic!("expected Http error, got {other:?}"),
    }
    let disp = err.to_string();
    let dbg = format!("{err:?}");
    assert!(!disp.contains("127.0.0.1:1"), "without_url failed: {disp}");
    assert!(
        !dbg.contains("/oauth2/validate"),
        "url leaked in debug: {dbg}"
    );
    assert!(
        !disp.contains(&acc) && !dbg.contains(&acc),
        "token leaked: {disp} / {dbg}"
    );

    assert!(is_token_expiring(1000, 1000));
    assert!(is_token_expiring(1000 + TOKEN_REFRESH_SKEW_SECS, 1000));
    assert!(!is_token_expiring(1000 + TOKEN_REFRESH_SKEW_SECS + 1, 1000));
    assert_eq!(
        resolve_client_id(Some("  custom_cid  ")),
        Some("custom_cid".to_string())
    );
}
