//! Twitch 任意 OAuth 2.0 認証ワークフロー（Issue #674）。
//!
//! 純粋リーフ `crate::twitch::auth` と永続化層 `crate::db`・イベント送出 `crate::ports` を
//! 一方向に接続する。兄弟ワークフローへの依存は持たない（`C-07: rust-cycles` 遵守）。

use tokio::sync::watch;

use crate::db::{Db, SecretSettingState};
use crate::model::{SettingChanged, TwitchAuthStatus, TwitchConnectionState};
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::twitch::auth::{
    is_token_expiring, now_utc_epoch_sec, resolve_client_id, DeviceCodeResponse, TokenResponse,
    TokenValidation, TwitchAuthClient, TwitchAuthError, SETTING_TWITCH_ACCESS_TOKEN,
    SETTING_TWITCH_CLIENT_ID, SETTING_TWITCH_REFRESH_TOKEN, SETTING_TWITCH_TOKEN_EXPIRES_AT,
    SETTING_TWITCH_USER_ID, SETTING_TWITCH_USER_LOGIN,
};

use super::{mask_setting_event_value, run_db, WorkflowError};

/// サインアウト時にクリアするセッション設定 5 キー（`twitch.client_id` はユーザー設定のため保持）。
const SESSION_SETTING_KEYS: &[&str] = &[
    SETTING_TWITCH_ACCESS_TOKEN,
    SETTING_TWITCH_REFRESH_TOKEN,
    SETTING_TWITCH_TOKEN_EXPIRES_AT,
    SETTING_TWITCH_USER_ID,
    SETTING_TWITCH_USER_LOGIN,
];

type SettingWriteBatch = Vec<(&'static str, String)>;

fn emit_setting_changes(sink: &dyn EventSink, changes: Vec<(&'static str, String)>) {
    for (key, value) in changes {
        let masked = mask_setting_event_value(key, value);
        emit_event(
            sink,
            AppEvent::SettingsChanged(SettingChanged {
                key: key.to_string(),
                value: masked,
            }),
        );
    }
}

/// 同期的に DB キャッシュから `TwitchAuthStatus` と実効 Client ID を組み立てる。
pub fn twitch_auth_status_sync(db: &Db) -> Result<TwitchAuthStatus, WorkflowError> {
    let client_id_state = db.setting_state(SETTING_TWITCH_CLIENT_ID)?;
    let access_state = db.setting_state(SETTING_TWITCH_ACCESS_TOKEN)?;
    let refresh_state = db.setting_state(SETTING_TWITCH_REFRESH_TOKEN)?;
    let expires_state = db.setting_state(SETTING_TWITCH_TOKEN_EXPIRES_AT)?;
    let user_id_state = db.setting_state(SETTING_TWITCH_USER_ID)?;
    let user_login_state = db.setting_state(SETTING_TWITCH_USER_LOGIN)?;

    let client_override = match client_id_state {
        SecretSettingState::Present(v) => Some(v),
        SecretSettingState::Unset | SecretSettingState::Unreadable => None,
    };
    let client_id_configured = resolve_client_id(client_override.as_deref()).is_some();

    let mut unreadable_keys = Vec::new();
    if matches!(access_state, SecretSettingState::Unreadable) {
        unreadable_keys.push(SETTING_TWITCH_ACCESS_TOKEN.to_string());
    }
    if matches!(refresh_state, SecretSettingState::Unreadable) {
        unreadable_keys.push(SETTING_TWITCH_REFRESH_TOKEN.to_string());
    }

    if !unreadable_keys.is_empty() {
        return Ok(TwitchAuthStatus {
            state: TwitchConnectionState::Unreadable,
            user_id: None,
            user_login: None,
            expires_at: None,
            client_id_configured,
            unreadable_keys,
        });
    }

    if matches!(access_state, SecretSettingState::Present(_)) {
        let expires_at = match expires_state {
            SecretSettingState::Present(s) => s.trim().parse::<i64>().ok(),
            SecretSettingState::Unset | SecretSettingState::Unreadable => None,
        };
        let user_id = match user_id_state {
            SecretSettingState::Present(s) => Some(s),
            SecretSettingState::Unset | SecretSettingState::Unreadable => None,
        };
        let user_login = match user_login_state {
            SecretSettingState::Present(s) => Some(s),
            SecretSettingState::Unset | SecretSettingState::Unreadable => None,
        };
        return Ok(TwitchAuthStatus {
            state: TwitchConnectionState::Connected,
            user_id,
            user_login,
            expires_at,
            client_id_configured,
            unreadable_keys: Vec::new(),
        });
    }

    Ok(TwitchAuthStatus {
        state: TwitchConnectionState::Disconnected,
        user_id: None,
        user_login: None,
        expires_at: None,
        client_id_configured,
        unreadable_keys: Vec::new(),
    })
}

/// DB から現在の Twitch 認証状態を非同期取得する。
pub async fn twitch_auth_status(db: &Db) -> Result<TwitchAuthStatus, WorkflowError> {
    run_db(db, twitch_auth_status_sync).await
}

/// 実効 Client ID（ユーザー設定 `twitch.client_id` またはビルド時定数）を返す。
pub fn resolve_effective_client_id_sync(db: &Db) -> Result<Option<String>, WorkflowError> {
    let override_val = db.setting_get(SETTING_TWITCH_CLIENT_ID)?;
    Ok(resolve_client_id(override_val.as_deref()))
}

fn persist_session_tokens(
    db: &Db,
    tokens: &TokenResponse,
    fallback_refresh_token: Option<&str>,
    validated: &TokenValidation,
) -> Result<(SettingWriteBatch, TwitchAuthStatus), WorkflowError> {
    let expires_in = validated.expires_in.or(tokens.expires_in);
    let expires_at = expires_in
        .map(|secs| {
            now_utc_epoch_sec()
                .saturating_add(secs.min(i64::MAX as u64) as i64)
                .to_string()
        })
        .unwrap_or_default();
    let refresh_val = tokens
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(fallback_refresh_token)
        .unwrap_or("")
        .to_string();

    let writes = vec![
        (SETTING_TWITCH_ACCESS_TOKEN, tokens.access_token.clone()),
        (SETTING_TWITCH_REFRESH_TOKEN, refresh_val),
        (SETTING_TWITCH_TOKEN_EXPIRES_AT, expires_at),
        (SETTING_TWITCH_USER_ID, validated.user_id.trim().to_string()),
        (
            SETTING_TWITCH_USER_LOGIN,
            validated.login.trim().to_string(),
        ),
    ];
    for &(k, ref v) in &writes {
        db.setting_set(k, v)?;
    }
    let status = twitch_auth_status_sync(db)?;
    Ok((writes, status))
}

fn clear_session_sync(db: &Db) -> Result<(SettingWriteBatch, TwitchAuthStatus), WorkflowError> {
    let mut writes = Vec::with_capacity(SESSION_SETTING_KEYS.len());
    for &key in SESSION_SETTING_KEYS {
        db.setting_set(key, "")?;
        writes.push((key, String::new()));
    }
    let status = twitch_auth_status_sync(db)?;
    Ok((writes, status))
}

/// Device Code Grant を開始し、実効 Client ID とユーザー表示用コード情報を返す。
pub async fn twitch_device_start(
    db: &Db,
    client: &TwitchAuthClient,
) -> Result<(String, DeviceCodeResponse), WorkflowError> {
    let client_id = run_db(db, resolve_effective_client_id_sync)
        .await?
        .ok_or(TwitchAuthError::MissingClientId)?;
    let device = client.request_device_code(&client_id).await?;
    Ok((client_id, device))
}

/// Device Code の承認ポーリング・`validate` 確認・DPAPI 永続化までを実行する。
#[allow(clippy::too_many_arguments)]
pub async fn twitch_device_complete(
    db: &Db,
    client: &TwitchAuthClient,
    sink: &dyn EventSink,
    client_id: &str,
    device_code: &str,
    interval_secs: u64,
    expires_in_secs: u64,
    cancel: &mut watch::Receiver<bool>,
) -> Result<TwitchAuthStatus, WorkflowError> {
    let tokens = client
        .poll_device_token(
            client_id,
            device_code,
            interval_secs,
            expires_in_secs,
            cancel,
        )
        .await?;
    finalize_device_tokens(db, client, sink, client_id, tokens, cancel).await
}

async fn finalize_device_tokens(
    db: &Db,
    client: &TwitchAuthClient,
    sink: &dyn EventSink,
    client_id: &str,
    tokens: TokenResponse,
    cancel: &watch::Receiver<bool>,
) -> Result<TwitchAuthStatus, WorkflowError> {
    let validated = client.validate_token(&tokens.access_token).await?;
    if validated.client_id.trim() != client_id.trim() {
        return Err(TwitchAuthError::InvalidResponse.into());
    }
    if *cancel.borrow() {
        return Err(TwitchAuthError::Cancelled.into());
    }
    let cancel_check = cancel.clone();
    let (writes, status) = run_db(db, move |db| {
        if *cancel_check.borrow() {
            return Err(TwitchAuthError::Cancelled.into());
        }
        persist_session_tokens(db, &tokens, None, &validated)
    })
    .await?;
    emit_setting_changes(sink, writes);
    Ok(status)
}

struct SessionSnapshot {
    status: TwitchAuthStatus,
    client_id: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
}

fn load_session_snapshot_sync(db: &Db) -> Result<SessionSnapshot, WorkflowError> {
    let status = twitch_auth_status_sync(db)?;
    let client_id = resolve_effective_client_id_sync(db)?;
    let access_token = db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)?;
    let refresh_token = db.setting_get(SETTING_TWITCH_REFRESH_TOKEN)?;
    let expires_at = db
        .setting_get(SETTING_TWITCH_TOKEN_EXPIRES_AT)?
        .and_then(|s| s.trim().parse::<i64>().ok());
    Ok(SessionSnapshot {
        status,
        client_id,
        access_token: access_token.filter(|s| !s.is_empty()),
        refresh_token: refresh_token.filter(|s| !s.is_empty()),
        expires_at,
    })
}

/// 保存済みセッションを検証し、期限前または 401 時にリフレッシュ更新する。
///
/// - `Unreadable` 状態のときは暗号文を一切破壊せず、そのまま返す。
/// - 通信エラーなど一時障害時はローカルセッションを温存して `Err` を返す。
/// - 確定的な `invalid_grant` / `401`（リフレッシュ不能）時のみローカルセッションを削除する。
pub async fn twitch_validate_and_refresh(
    db: &Db,
    client: &TwitchAuthClient,
    sink: &dyn EventSink,
) -> Result<TwitchAuthStatus, WorkflowError> {
    let snap = run_db(db, load_session_snapshot_sync).await?;
    if snap.status.state == TwitchConnectionState::Unreadable {
        return Ok(snap.status);
    }
    if snap.access_token.is_none() && snap.refresh_token.is_none() {
        return Ok(snap.status);
    }

    let now = now_utc_epoch_sec();
    let needs_refresh_by_time = snap
        .expires_at
        .is_some_and(|exp| is_token_expiring(exp, now));

    let mut force_refresh = needs_refresh_by_time || snap.access_token.is_none();
    if !force_refresh {
        if let Some(at) = snap.access_token.as_deref() {
            match client.validate_token(at).await {
                Ok(val) => {
                    if let Some(expected_cid) = snap.client_id.as_deref() {
                        if val.client_id.trim() != expected_cid.trim() {
                            return Err(TwitchAuthError::InvalidResponse.into());
                        }
                    }
                    let next_exp = val
                        .expires_in
                        .map(|secs| {
                            now_utc_epoch_sec()
                                .saturating_add(secs.min(i64::MAX as u64) as i64)
                                .to_string()
                        })
                        .unwrap_or_default();
                    let next_uid = val.user_id.trim().to_string();
                    let next_login = val.login.trim().to_string();
                    let prev_uid = snap.status.user_id.clone().unwrap_or_default();
                    let prev_login = snap.status.user_login.clone().unwrap_or_default();
                    let (writes, status) = run_db(db, move |db| {
                        let mut changed = Vec::new();
                        if !next_exp.is_empty() {
                            db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, &next_exp)?;
                            changed.push((SETTING_TWITCH_TOKEN_EXPIRES_AT, next_exp));
                        }
                        if next_uid != prev_uid {
                            db.setting_set(SETTING_TWITCH_USER_ID, &next_uid)?;
                            changed.push((SETTING_TWITCH_USER_ID, next_uid));
                        }
                        if next_login != prev_login {
                            db.setting_set(SETTING_TWITCH_USER_LOGIN, &next_login)?;
                            changed.push((SETTING_TWITCH_USER_LOGIN, next_login));
                        }
                        let status = twitch_auth_status_sync(db)?;
                        Ok((changed, status))
                    })
                    .await?;
                    emit_setting_changes(sink, writes);
                    return Ok(status);
                }
                Err(TwitchAuthError::Unauthorized) => {
                    force_refresh = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    if force_refresh {
        let Some(rt) = snap.refresh_token.as_deref() else {
            // リフレッシュトークンが無く 401/期限切れならローカルセッションをクリアする
            let (writes, status) = run_db(db, clear_session_sync).await?;
            emit_setting_changes(sink, writes);
            return Ok(status);
        };
        let Some(cid) = snap.client_id.as_deref() else {
            return Err(TwitchAuthError::MissingClientId.into());
        };
        let new_tokens = match client.refresh_token(cid, rt).await {
            Ok(t) => t,
            Err(e) if e.is_invalid_grant() => {
                let (writes, status) = run_db(db, clear_session_sync).await?;
                emit_setting_changes(sink, writes);
                return Ok(status);
            }
            Err(e) => return Err(e.into()),
        };
        let validated = client.validate_token(&new_tokens.access_token).await?;
        if validated.client_id.trim() != cid.trim() {
            return Err(TwitchAuthError::InvalidResponse.into());
        }
        let rt_owned = rt.to_string();
        let (writes, status) = run_db(db, move |db| {
            persist_session_tokens(db, &new_tokens, Some(&rt_owned), &validated)
        })
        .await?;
        emit_setting_changes(sink, writes);
        return Ok(status);
    }

    Ok(snap.status)
}

/// サインアウト: ベストエフォートで `revoke` を試みたうえでローカルセッション 5 キーを削除する。
///
/// 戻り値の第 2 要素は `revoke` 失敗時の非致命警告メッセージ（トークン・URL は含まない）。
pub async fn twitch_sign_out(
    db: &Db,
    client: &TwitchAuthClient,
    sink: &dyn EventSink,
) -> Result<(TwitchAuthStatus, Option<String>), WorkflowError> {
    let snap = run_db(db, load_session_snapshot_sync).await?;
    let mut revoke_warning = None;
    if let (Some(cid), Some(at)) = (snap.client_id.as_deref(), snap.access_token.as_deref()) {
        if let Err(err) = client.revoke_token(cid, at).await {
            tracing::warn!(error = %err, "Twitch トークン失効 (revoke) に失敗しましたがローカル切断を続行します");
            revoke_warning = Some(err.to_string());
        }
    }
    let (writes, status) = run_db(db, clear_session_sync).await?;
    emit_setting_changes(sink, writes);
    Ok((status, revoke_warning))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::twitch::auth::TwitchEndpoints;

    struct CaptureSink(Mutex<Vec<std::sync::Arc<AppEvent>>>);

    impl CaptureSink {
        fn new() -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self(Mutex::new(Vec::new())))
        }

        fn events(&self) -> Vec<std::sync::Arc<AppEvent>> {
            self.0.lock().expect("lock").clone()
        }
    }

    impl EventSink for CaptureSink {
        fn emit(&self, event: std::sync::Arc<AppEvent>) {
            self.0.lock().expect("lock").push(event);
        }
    }

    async fn spawn_mock_oauth<F>(handler: F) -> String
    where
        F: Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            let mut idx = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                let cur = idx;
                idx += 1;
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (status, body) = h(cur, path);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    fn mock_client(base: &str) -> TwitchAuthClient {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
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
            Duration::from_millis(20),
            Duration::from_millis(10),
        )
    }

    /// TWFLOW-01: ログイン完了→`settings://changed` 空文字マスク→期限前リフレッシュ→サインアウト（revoke 失敗時もローカル切断）。
    #[tokio::test]
    async fn twflow_01_login_masked_events_refresh_and_sign_out() {
        let cid = ["wf_cid_", "0001"].concat();
        let acc1 = ["wf_acc_", "one"].concat();
        let ref1 = ["wf_ref_", "one"].concat();
        let acc2 = ["wf_acc_", "two"].concat();
        let ref2 = ["wf_ref_", "two"].concat();
        let cid_j = cid.clone();
        let acc1_j = acc1.clone();
        let ref1_j = ref1.clone();
        let acc2_j = acc2.clone();
        let ref2_j = ref2.clone();

        let token_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = spawn_mock_oauth(move |_idx, path| match path {
            "/oauth2/validate" => (
                200,
                serde_json::json!({
                    "client_id": cid_j,
                    "login": "tw_tester",
                    "scopes": ["user:read:follows"],
                    "user_id": "998877",
                    "expires_in": 3600
                })
                .to_string(),
            ),
            "/oauth2/token" => {
                let hit = token_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if hit == 0 {
                    (
                        200,
                        serde_json::json!({
                            "access_token": acc2_j,
                            "refresh_token": ref2_j,
                            "expires_in": 7200,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                } else {
                    (
                        200,
                        serde_json::json!({
                            "access_token": acc1_j,
                            "refresh_token": ref1_j,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                }
            }
            "/oauth2/revoke" => (
                500,
                serde_json::json!({"error": "server_error"}).to_string(),
            ),
            _ => (404, String::new()),
        })
        .await;

        let db = Db::connect_in_memory().expect("db");
        db.setting_set(SETTING_TWITCH_CLIENT_ID, &cid)
            .expect("set cid");
        let sink = CaptureSink::new();
        let client = mock_client(&base);

        // finalize_device_tokens 経由で保存とマスクイベントを検証
        let (_tx, rx) = watch::channel(false);
        let tokens = TokenResponse {
            access_token: acc1.clone(),
            refresh_token: Some(ref1.clone()),
            expires_in: Some(3600),
            scope: vec!["user:read:follows".to_string()],
            token_type: "bearer".to_string(),
        };
        let status = finalize_device_tokens(&db, &client, sink.as_ref(), &cid, tokens, &rx)
            .await
            .expect("finalize");
        assert_eq!(status.state, TwitchConnectionState::Connected);
        assert_eq!(status.user_login.as_deref(), Some("tw_tester"));
        assert_eq!(status.user_id.as_deref(), Some("998877"));

        // `settings://changed` で access_token / refresh_token が空文字マスクされること
        for ev in sink.events() {
            if let AppEvent::SettingsChanged(sc) = ev.as_ref() {
                if sc.key == SETTING_TWITCH_ACCESS_TOKEN || sc.key == SETTING_TWITCH_REFRESH_TOKEN {
                    assert_eq!(sc.value, "", "secret leaked in event for {}", sc.key);
                }
            }
        }

        // 有効期限を直近にセットして期限前リフレッシュが走り、トークンがローテーションされること
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "1")
            .expect("set expiring");
        let refreshed = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("refresh");
        assert_eq!(refreshed.state, TwitchConnectionState::Connected);
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .expect("get")
                .as_deref(),
            Some(acc2.as_str())
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_REFRESH_TOKEN)
                .expect("get")
                .as_deref(),
            Some(ref2.as_str())
        );

        // revoke が 500 でもローカルセッションは切断され client_id は保持されること
        let (signed_out, warn_msg) = twitch_sign_out(&db, &client, sink.as_ref())
            .await
            .expect("sign out");
        assert_eq!(signed_out.state, TwitchConnectionState::Disconnected);
        assert!(warn_msg.is_some());
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .expect("get")
                .as_deref(),
            Some("")
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_CLIENT_ID)
                .expect("get")
                .as_deref(),
            Some(cid.as_str())
        );
    }

    /// TWFLOW-02: DPAPI `Unreadable` 時は `twitch_validate_and_refresh` が暗号文を破壊せず `Unreadable` を維持する。
    #[tokio::test]
    async fn twflow_02_unreadable_ciphertext_preserved_on_validate_and_refresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tw_unreadable.db");
        let corrupt = format!("{}TWITCH_CORRUPT_BLOB", crate::util::dpapi::DPAPI_PREFIX);
        {
            let _ = Db::connect(&db_path).expect("init");
        }
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open raw");
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                [SETTING_TWITCH_ACCESS_TOKEN, corrupt.as_str()],
            )
            .expect("insert corrupt");
        }
        let db = Db::connect(&db_path).expect("reopen");
        let client = mock_client("http://127.0.0.1:1");
        let sink = CaptureSink::new();

        let status = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("must not error or destroy");
        assert_eq!(status.state, TwitchConnectionState::Unreadable);
        assert_eq!(status.unreadable_keys, vec![SETTING_TWITCH_ACCESS_TOKEN]);

        let raw: String = {
            let conn = rusqlite::Connection::open(&db_path).expect("open verify");
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTING_TWITCH_ACCESS_TOKEN],
                |r| r.get(0),
            )
            .expect("query raw")
        };
        assert_eq!(raw, corrupt);
    }

    /// TWFLOW-03: `validate` が 401 を返したときにリフレッシュへ切り替わり、
    /// リフレッシュまで確定拒否（`invalid_grant`）されたらローカルセッションを削除する。
    #[tokio::test]
    async fn twflow_03_validate_401_refreshes_and_invalid_grant_clears_session() {
        let cid = ["wf_cid_", "401"].concat();
        let old_at = ["wf_acc_", "expired"].concat();
        let old_rt = ["wf_ref_", "expired"].concat();
        let new_at = ["wf_acc_", "fresh"].concat();
        let new_rt = ["wf_ref_", "fresh"].concat();
        let cid_j = cid.clone();
        let new_at_j = new_at.clone();
        let new_rt_j = new_rt.clone();
        let val_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tok_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let base = spawn_mock_oauth(move |_idx, path| match path {
            "/oauth2/validate" => {
                let n = val_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 || n == 2 {
                    (
                        401,
                        serde_json::json!({"status": 401, "message": "invalid access token"})
                            .to_string(),
                    )
                } else {
                    (
                        200,
                        serde_json::json!({
                            "client_id": cid_j,
                            "login": "refreshed_user",
                            "scopes": ["user:read:follows"],
                            "user_id": "445566",
                            "expires_in": 3600
                        })
                        .to_string(),
                    )
                }
            }
            "/oauth2/token" => {
                let n = tok_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    (
                        200,
                        serde_json::json!({
                            "access_token": new_at_j,
                            "refresh_token": new_rt_j,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                } else {
                    (
                        400,
                        serde_json::json!({"status": 400, "message": "Invalid refresh token"})
                            .to_string(),
                    )
                }
            }
            _ => (404, String::new()),
        })
        .await;

        let db = Db::connect_in_memory().expect("db");
        let future_exp = (now_utc_epoch_sec() + 7200).to_string();
        db.setting_set(SETTING_TWITCH_CLIENT_ID, &cid).expect("cid");
        db.setting_set(SETTING_TWITCH_ACCESS_TOKEN, &old_at)
            .expect("at");
        db.setting_set(SETTING_TWITCH_REFRESH_TOKEN, &old_rt)
            .expect("rt");
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp)
            .expect("exp");
        let sink = CaptureSink::new();
        let client = mock_client(&base);

        // 1 回目: validate 401 -> refresh 成功 -> 新トークン保存
        let st1 = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("401 should trigger refresh");
        assert_eq!(st1.state, TwitchConnectionState::Connected);
        assert_eq!(st1.user_login.as_deref(), Some("refreshed_user"));
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .expect("get")
                .as_deref(),
            Some(new_at.as_str())
        );

        // 2 回目: validate 401 -> refresh が invalid_grant -> セッション削除、client_id は維持
        let st2 = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("invalid_grant disconnects cleanly");
        assert_eq!(st2.state, TwitchConnectionState::Disconnected);
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .expect("get")
                .as_deref(),
            Some("")
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_CLIENT_ID)
                .expect("get")
                .as_deref(),
            Some(cid.as_str())
        );
    }
}
