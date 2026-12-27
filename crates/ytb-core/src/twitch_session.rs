//! Twitch Helix API 認証セッション管理と HTTP 401 単発自動リフレッシュ（Issue #675）。
//!
//! `C-07 (rust-cycles)` 遵守のため、ドメイン層（`feed`・`livewait`）および
//! `workflow`（`channel`・`livewait`・`twitch`）から一方向に参照される共有セッション層とする。
//! 既存の `Db::settings_set_batch_if` CAS 不変条件・`Unreadable` 非破壊・
//! 確定 `invalid_grant` 時のみのローカルセッション消去を継承する。

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::Mutex;

use crate::db::export::is_encrypted_local_setting;
use crate::db::{Db, DbError, SecretSettingState};
use crate::model::SettingChanged;
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::twitch::auth::{
    is_token_expiring, now_utc_epoch_sec, resolve_client_id, TokenResponse, TokenValidation,
    TwitchAuthClient, TwitchAuthError, SETTING_TWITCH_ACCESS_TOKEN, SETTING_TWITCH_CLIENT_ID,
    SETTING_TWITCH_REFRESH_TOKEN, SETTING_TWITCH_TOKEN_EXPIRES_AT, SETTING_TWITCH_USER_ID,
    SETTING_TWITCH_USER_LOGIN, UNVALIDATED_TOKEN_EXPIRES_AT,
};
use crate::twitch::helix::{HelixAuth, HelixError, TwitchHelixClient};

const SESSION_SETTING_KEYS: &[&str] = &[
    SETTING_TWITCH_ACCESS_TOKEN,
    SETTING_TWITCH_REFRESH_TOKEN,
    SETTING_TWITCH_TOKEN_EXPIRES_AT,
    SETTING_TWITCH_USER_ID,
    SETTING_TWITCH_USER_LOGIN,
];

/// Twitch Helix セッション呼び出しの構造化エラー。トークンや URL を保持しない。
#[derive(Debug, Error)]
pub enum TwitchSessionError {
    #[error("Twitch アカウントが未接続です。設定画面の「外部サービス連携（Twitch）」から接続してください")]
    NotConnected,
    #[error("Twitch 認証情報を復号できないため Helix API を利用できません。設定画面から再接続してください")]
    Unreadable,
    #[error("Twitch Client ID が設定されていません。設定画面の「外部サービス連携（Twitch）」で確認してください")]
    MissingClientId,
    #[error(transparent)]
    Auth(#[from] TwitchAuthError),
    #[error(transparent)]
    Helix(#[from] HelixError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("{0}")]
    Internal(String),
}

impl TwitchSessionError {
    /// 認証未接続・復号不可・Client ID 未設定など、ユーザー操作待ちで即時再試行しても無駄な状態か。
    pub const fn is_auth_unavailable(&self) -> bool {
        matches!(
            self,
            Self::NotConnected | Self::Unreadable | Self::MissingClientId
        )
    }
}

struct SessionSnapshot {
    unreadable: bool,
    client_id: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
    user_id: Option<String>,
}

fn effective_client_id_from_state(state: SecretSettingState) -> Option<String> {
    let override_val = match state {
        SecretSettingState::Present(v) => Some(v),
        SecretSettingState::Unset | SecretSettingState::Unreadable => None,
    };
    resolve_client_id(override_val.as_deref())
}

fn state_matches_opt(state: SecretSettingState, expected: Option<&str>) -> bool {
    match (state, expected) {
        (SecretSettingState::Present(cur), Some(exp)) => cur == exp,
        (SecretSettingState::Unset, None) => true,
        _ => false,
    }
}

fn emit_setting_changes(sink: &dyn EventSink, changes: Vec<(&'static str, String)>) {
    for (key, value) in changes {
        let masked = if is_encrypted_local_setting(key) {
            String::new()
        } else {
            value
        };
        emit_event(
            sink,
            AppEvent::SettingsChanged(SettingChanged {
                key: key.to_string(),
                value: masked,
            }),
        );
    }
}

fn load_snapshot_sync(db: &Db) -> Result<SessionSnapshot, TwitchSessionError> {
    let access_state = db.setting_state(SETTING_TWITCH_ACCESS_TOKEN)?;
    let refresh_state = db.setting_state(SETTING_TWITCH_REFRESH_TOKEN)?;
    let unreadable = matches!(access_state, SecretSettingState::Unreadable)
        || matches!(refresh_state, SecretSettingState::Unreadable);
    if unreadable {
        return Ok(SessionSnapshot {
            unreadable: true,
            client_id: None,
            access_token: None,
            refresh_token: None,
            expires_at: None,
            user_id: None,
        });
    }
    let client_id = effective_client_id_from_state(db.setting_state(SETTING_TWITCH_CLIENT_ID)?);
    let access_token = match access_state {
        SecretSettingState::Present(s) if !s.is_empty() => Some(s),
        _ => None,
    };
    let refresh_token = match refresh_state {
        SecretSettingState::Present(s) if !s.is_empty() => Some(s),
        _ => None,
    };
    let expires_at = db
        .setting_get(SETTING_TWITCH_TOKEN_EXPIRES_AT)?
        .and_then(|s| s.trim().parse::<i64>().ok());
    let user_id = db
        .setting_get(SETTING_TWITCH_USER_ID)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(SessionSnapshot {
        unreadable: false,
        client_id,
        access_token,
        refresh_token,
        expires_at,
        user_id,
    })
}

fn build_session_token_writes(
    tokens: &TokenResponse,
    fallback_refresh_token: Option<&str>,
    validated: &TokenValidation,
) -> Vec<(&'static str, String)> {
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

    vec![
        (SETTING_TWITCH_ACCESS_TOKEN, tokens.access_token.clone()),
        (SETTING_TWITCH_REFRESH_TOKEN, refresh_val),
        (SETTING_TWITCH_TOKEN_EXPIRES_AT, expires_at),
        (SETTING_TWITCH_USER_ID, validated.user_id.trim().to_string()),
        (
            SETTING_TWITCH_USER_LOGIN,
            validated.login.trim().to_string(),
        ),
    ]
}

fn build_rotated_unvalidated_writes(
    tokens: &TokenResponse,
    fallback_refresh_token: Option<&str>,
) -> Vec<(&'static str, String)> {
    let refresh_val = tokens
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(fallback_refresh_token)
        .unwrap_or("")
        .to_string();
    // validate_token 未完了の新トークンは次回無検証利用も不要な再リフレッシュ回転もさせず、
    // まず validate_token を再試行させるため専用番兵値（UNVALIDATED_TOKEN_EXPIRES_AT）で退避する。
    vec![
        (SETTING_TWITCH_ACCESS_TOKEN, tokens.access_token.clone()),
        (SETTING_TWITCH_REFRESH_TOKEN, refresh_val),
        (
            SETTING_TWITCH_TOKEN_EXPIRES_AT,
            UNVALIDATED_TOKEN_EXPIRES_AT.to_string(),
        ),
    ]
}

fn clear_session_if_matches_sync(
    db: &Db,
    expected_at: Option<&str>,
    expected_rt: Option<&str>,
) -> Result<Vec<(&'static str, String)>, TwitchSessionError> {
    let writes: Vec<(&'static str, String)> = SESSION_SETTING_KEYS
        .iter()
        .map(|&k| (k, String::new()))
        .collect();
    let refs: Vec<(&str, &str)> = writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
    let committed = db.settings_set_batch_if(&refs, |get_state| {
        let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
        let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
        if matches!(access_st, SecretSettingState::Unreadable)
            || matches!(refresh_st, SecretSettingState::Unreadable)
        {
            return false;
        }
        state_matches_opt(access_st, expected_at) && state_matches_opt(refresh_st, expected_rt)
    })?;
    Ok(if committed { writes } else { Vec::new() })
}

async fn run_db<T, F>(db: &Db, f: F) -> Result<T, TwitchSessionError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> Result<T, TwitchSessionError> + Send + 'static,
{
    let db = db.clone();
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| TwitchSessionError::Internal(format!("DB タスクが中断しました: {e}")))?
}

/// 認証トークン取得・期限前リフレッシュ・HTTP 401 単発リフレッシュを直列化するセッション。
pub struct TwitchHelixSession {
    db: Db,
    auth_client: TwitchAuthClient,
    helix_client: TwitchHelixClient,
    events: Arc<dyn EventSink>,
    refresh_lock: Mutex<()>,
}

impl fmt::Debug for TwitchHelixSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwitchHelixSession")
            .field("helix_client", &self.helix_client)
            .finish()
    }
}

impl TwitchHelixSession {
    pub fn new(
        db: Db,
        auth_client: TwitchAuthClient,
        helix_client: TwitchHelixClient,
        events: Arc<dyn EventSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            auth_client,
            helix_client,
            events,
            refresh_lock: Mutex::new(()),
        })
    }

    pub fn helix(&self) -> &TwitchHelixClient {
        &self.helix_client
    }

    /// 認証ヘッダ（必要なら事前リフレッシュ）を解決し、HTTP 401 時のみ単発自動リフレッシュして 1 回だけ再試行する。
    pub async fn call_with_refresh<T, F, Fut>(&self, mut op: F) -> Result<T, TwitchSessionError>
    where
        F: FnMut(TwitchHelixClient, HelixAuth) -> Fut,
        Fut: Future<Output = Result<T, HelixError>>,
    {
        let (auth, _) = self.resolve_auth_and_user().await?;
        match op(self.helix_client.clone(), auth.clone()).await {
            Ok(v) => Ok(v),
            Err(HelixError::Unauthorized) => {
                let (refreshed, _) = self.refresh_after_401(&auth).await?;
                op(self.helix_client.clone(), refreshed)
                    .await
                    .map_err(TwitchSessionError::Helix)
            }
            Err(e) => Err(TwitchSessionError::Helix(e)),
        }
    }

    /// 認証済み `user_id`（必要なら `validate` で補完）付きで Helix API を呼び、HTTP 401 時は単発自動リフレッシュして再試行する。
    pub async fn call_with_user_and_refresh<T, F, Fut>(
        &self,
        mut op: F,
    ) -> Result<T, TwitchSessionError>
    where
        F: FnMut(TwitchHelixClient, HelixAuth, String) -> Fut,
        Fut: Future<Output = Result<T, HelixError>>,
    {
        let (mut auth, mut user_id) = self.resolve_auth_and_user().await?;
        if user_id.is_none() {
            let guard = self.refresh_lock.lock().await;
            let snap = run_db(&self.db, load_snapshot_sync).await?;
            if snap.unreadable {
                return Err(TwitchSessionError::Unreadable);
            }
            if snap.access_token.is_none() && snap.refresh_token.is_none() {
                return Err(TwitchSessionError::NotConnected);
            }
            let Some(cid) = snap.client_id.clone() else {
                return Err(TwitchSessionError::MissingClientId);
            };
            if let Some(at) = snap.access_token.as_deref() {
                // ロック待ち中に別タスクがトークン更新した場合でも user_id と auth を整合させる
                auth = HelixAuth::new(&cid, at)?;
            } else {
                drop(guard);
                let (refreshed, refreshed_uid) = self.refresh_locked(None).await?;
                let uid = refreshed_uid.ok_or(TwitchSessionError::NotConnected)?;
                return op(self.helix_client.clone(), refreshed, uid)
                    .await
                    .map_err(TwitchSessionError::Helix);
            }
            if let Some(uid) = snap
                .user_id
                .filter(|_| snap.expires_at != Some(UNVALIDATED_TOKEN_EXPIRES_AT))
            {
                user_id = Some(uid);
            } else if let Some(at) = snap.access_token.as_deref() {
                let clear_unvalidated = snap.expires_at == Some(UNVALIDATED_TOKEN_EXPIRES_AT);
                match self
                    .validate_and_persist_locked(
                        &cid,
                        at,
                        snap.access_token.clone(),
                        snap.refresh_token.clone(),
                        clear_unvalidated,
                    )
                    .await
                {
                    Ok(val) => {
                        user_id = Some(val.user_id.trim().to_string());
                    }
                    Err(TwitchSessionError::Auth(TwitchAuthError::Unauthorized)) => {
                        drop(guard);
                        let (refreshed, uid) = self.refresh_after_401(&auth).await?;
                        let uid = uid.ok_or(TwitchSessionError::NotConnected)?;
                        return op(self.helix_client.clone(), refreshed, uid)
                            .await
                            .map_err(TwitchSessionError::Helix);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let uid = user_id.ok_or(TwitchSessionError::NotConnected)?;
        match op(self.helix_client.clone(), auth.clone(), uid.clone()).await {
            Ok(v) => Ok(v),
            Err(HelixError::Unauthorized) => {
                let (refreshed, refreshed_uid) = self.refresh_after_401(&auth).await?;
                let next_uid = refreshed_uid.unwrap_or(uid);
                op(self.helix_client.clone(), refreshed, next_uid)
                    .await
                    .map_err(TwitchSessionError::Helix)
            }
            Err(e) => Err(TwitchSessionError::Helix(e)),
        }
    }

    async fn validate_and_persist_locked(
        &self,
        cid: &str,
        access_token: &str,
        exp_at: Option<String>,
        exp_rt: Option<String>,
        clear_unvalidated: bool,
    ) -> Result<TokenValidation, TwitchSessionError> {
        let val = self.auth_client.validate_token(access_token).await?;
        if val.client_id.trim() != cid.trim() {
            let writes = run_db(&self.db, move |db| {
                clear_session_if_matches_sync(db, exp_at.as_deref(), exp_rt.as_deref())
            })
            .await?;
            emit_setting_changes(self.events.as_ref(), writes);
            return Err(TwitchSessionError::NotConnected);
        }
        let uid = val.user_id.trim().to_string();
        let login = val.login.trim().to_string();
        let expires_at = val
            .expires_in
            .map(|secs| {
                now_utc_epoch_sec()
                    .saturating_add(secs.min(i64::MAX as u64) as i64)
                    .to_string()
            })
            .or_else(|| clear_unvalidated.then(String::new));
        let expected_cid = cid.trim().to_string();
        let uid_db = uid.clone();
        let writes = run_db(&self.db, move |db| {
            let mut changed = vec![(SETTING_TWITCH_USER_ID, uid_db)];
            if !login.is_empty() {
                changed.push((SETTING_TWITCH_USER_LOGIN, login));
            }
            if let Some(exp) = expires_at {
                changed.push((SETTING_TWITCH_TOKEN_EXPIRES_AT, exp));
            }
            let refs: Vec<(&str, &str)> =
                changed.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
            let committed = db.settings_set_batch_if(&refs, |get_state| {
                let cur_cid = effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
                let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
                !matches!(access_st, SecretSettingState::Unreadable)
                    && !matches!(refresh_st, SecretSettingState::Unreadable)
                    && cur_cid.as_deref() == Some(expected_cid.as_str())
                    && state_matches_opt(access_st, exp_at.as_deref())
                    && state_matches_opt(refresh_st, exp_rt.as_deref())
            })?;
            Ok(if committed { changed } else { Vec::new() })
        })
        .await?;
        if writes.is_empty() {
            let latest = run_db(&self.db, load_snapshot_sync).await?;
            if latest.unreadable {
                return Err(TwitchSessionError::Unreadable);
            }
            return Err(TwitchSessionError::NotConnected);
        }
        emit_setting_changes(self.events.as_ref(), writes);
        Ok(val)
    }

    async fn resolve_auth_and_user(
        &self,
    ) -> Result<(HelixAuth, Option<String>), TwitchSessionError> {
        let snap = run_db(&self.db, load_snapshot_sync).await?;
        if snap.unreadable {
            return Err(TwitchSessionError::Unreadable);
        }
        if snap.access_token.is_none() && snap.refresh_token.is_none() {
            return Err(TwitchSessionError::NotConnected);
        }
        let Some(cid) = snap.client_id.as_deref() else {
            return Err(TwitchSessionError::MissingClientId);
        };
        let now = now_utc_epoch_sec();
        let needs_refresh = snap.access_token.is_none()
            || snap.expires_at == Some(UNVALIDATED_TOKEN_EXPIRES_AT)
            || snap
                .expires_at
                .is_some_and(|exp| is_token_expiring(exp, now));
        if needs_refresh {
            return self.refresh_locked(None).await;
        }
        let at = snap.access_token.ok_or(TwitchSessionError::NotConnected)?;
        let auth = HelixAuth::new(cid, &at)?;
        Ok((auth, snap.user_id))
    }

    async fn refresh_after_401(
        &self,
        rejected: &HelixAuth,
    ) -> Result<(HelixAuth, Option<String>), TwitchSessionError> {
        self.refresh_locked(Some(rejected)).await
    }

    async fn refresh_locked(
        &self,
        rejected: Option<&HelixAuth>,
    ) -> Result<(HelixAuth, Option<String>), TwitchSessionError> {
        let _guard = self.refresh_lock.lock().await;
        let snap = run_db(&self.db, load_snapshot_sync).await?;
        if snap.unreadable {
            return Err(TwitchSessionError::Unreadable);
        }
        if snap.access_token.is_none() && snap.refresh_token.is_none() {
            return Err(TwitchSessionError::NotConnected);
        }
        let Some(cid) = snap.client_id.clone() else {
            return Err(TwitchSessionError::MissingClientId);
        };

        // validate_token 未完了の新トークンが退避されている場合は、
        // 並列 401 再利用や不要な /oauth2/token 回転を避けて先に validate_token のみを試す。
        if snap.expires_at == Some(UNVALIDATED_TOKEN_EXPIRES_AT) {
            if let Some(cur_at) = snap.access_token.clone() {
                match self
                    .validate_and_persist_locked(
                        &cid,
                        &cur_at,
                        snap.access_token.clone(),
                        snap.refresh_token.clone(),
                        true,
                    )
                    .await
                {
                    Ok(val) => {
                        return Ok((
                            HelixAuth::new(&cid, &cur_at)?,
                            Some(val.user_id.trim().to_string()),
                        ));
                    }
                    Err(TwitchSessionError::Auth(TwitchAuthError::Unauthorized)) => {}
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(rej) = rejected {
            // 並列タスクが先にトークンを更新済みなら再リフレッシュせず最新値を再利用する
            if let Some(cur_at) = snap.access_token.as_deref() {
                if !rej.matches_access_token(cur_at) {
                    return Ok((HelixAuth::new(&cid, cur_at)?, snap.user_id));
                }
            }
        } else if let Some(cur_at) = snap.access_token.as_deref() {
            let now = now_utc_epoch_sec();
            if !snap
                .expires_at
                .is_some_and(|exp| is_token_expiring(exp, now))
            {
                return Ok((HelixAuth::new(&cid, cur_at)?, snap.user_id));
            }
        }

        let exp_at = snap.access_token.clone();
        let exp_rt = snap.refresh_token.clone();
        let Some(rt) = snap.refresh_token.clone() else {
            let writes = run_db(&self.db, move |db| {
                clear_session_if_matches_sync(db, exp_at.as_deref(), None)
            })
            .await?;
            emit_setting_changes(self.events.as_ref(), writes);
            return Err(TwitchSessionError::NotConnected);
        };

        let new_tokens = match self.auth_client.refresh_token(&cid, &rt).await {
            Ok(t) => t,
            Err(e) if e.is_invalid_grant() => {
                let writes = run_db(&self.db, move |db| {
                    clear_session_if_matches_sync(db, exp_at.as_deref(), exp_rt.as_deref())
                })
                .await?;
                emit_setting_changes(self.events.as_ref(), writes);
                return Err(TwitchSessionError::NotConnected);
            }
            Err(e) => return Err(TwitchSessionError::Auth(e)),
        };

        let validated = match self
            .auth_client
            .validate_token(&new_tokens.access_token)
            .await
        {
            Ok(v) => v,
            Err(e) if e.is_invalid_grant() => {
                let writes = run_db(&self.db, move |db| {
                    clear_session_if_matches_sync(db, exp_at.as_deref(), exp_rt.as_deref())
                })
                .await?;
                emit_setting_changes(self.events.as_ref(), writes);
                return Err(TwitchSessionError::NotConnected);
            }
            Err(e) if e.is_transient() => {
                let expected_cid = cid.trim().to_string();
                let writes = run_db(&self.db, move |db| {
                    let writes = build_rotated_unvalidated_writes(&new_tokens, Some(&rt));
                    let refs: Vec<(&str, &str)> =
                        writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
                    let committed = db.settings_set_batch_if(&refs, |get_state| {
                        let cur_cid =
                            effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                        let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
                        let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
                        !matches!(access_st, SecretSettingState::Unreadable)
                            && !matches!(refresh_st, SecretSettingState::Unreadable)
                            && cur_cid.as_deref() == Some(expected_cid.as_str())
                            && state_matches_opt(access_st, exp_at.as_deref())
                            && state_matches_opt(refresh_st, exp_rt.as_deref())
                    })?;
                    Ok(if committed { writes } else { Vec::new() })
                })
                .await?;
                if writes.is_empty() {
                    let latest = run_db(&self.db, load_snapshot_sync).await?;
                    if latest.unreadable {
                        return Err(TwitchSessionError::Unreadable);
                    }
                    return Err(TwitchSessionError::NotConnected);
                }
                emit_setting_changes(self.events.as_ref(), writes);
                return Err(TwitchSessionError::Auth(e));
            }
            Err(e) => return Err(TwitchSessionError::Auth(e)),
        };

        if validated.client_id.trim() != cid.trim() {
            let writes = run_db(&self.db, move |db| {
                clear_session_if_matches_sync(db, exp_at.as_deref(), exp_rt.as_deref())
            })
            .await?;
            emit_setting_changes(self.events.as_ref(), writes);
            return Err(TwitchSessionError::NotConnected);
        }

        let uid = validated.user_id.trim().to_string();
        let next_at = new_tokens.access_token.clone();
        let expected_cid = cid.trim().to_string();
        let writes = run_db(&self.db, move |db| {
            let writes = build_session_token_writes(&new_tokens, Some(&rt), &validated);
            let refs: Vec<(&str, &str)> =
                writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
            let committed = db.settings_set_batch_if(&refs, |get_state| {
                let cur_cid = effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
                let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
                !matches!(access_st, SecretSettingState::Unreadable)
                    && !matches!(refresh_st, SecretSettingState::Unreadable)
                    && cur_cid.as_deref() == Some(expected_cid.as_str())
                    && state_matches_opt(access_st, exp_at.as_deref())
                    && state_matches_opt(refresh_st, exp_rt.as_deref())
            })?;
            Ok(if committed { writes } else { Vec::new() })
        })
        .await?;

        if writes.is_empty() {
            let latest = run_db(&self.db, load_snapshot_sync).await?;
            if latest.unreadable {
                return Err(TwitchSessionError::Unreadable);
            }
            return Err(TwitchSessionError::NotConnected);
        }
        emit_setting_changes(self.events.as_ref(), writes);
        Ok((HelixAuth::new(&cid, &next_at)?, Some(uid)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::twitch::auth::TwitchEndpoints;

    use super::*;

    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit(&self, _event: Arc<AppEvent>) {}
    }

    async fn read_req(stream: &mut tokio::net::TcpStream) -> Option<(String, String, String)> {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let path = first.split_whitespace().nth(1)?.to_string();
        let mut auth = String::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                if kl == "authorization" {
                    auth = v.trim().to_string();
                } else if kl == "content-length" {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let body_start = header_end + 4;
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body =
            String::from_utf8_lossy(&buf[body_start..(body_start + content_len).min(buf.len())])
                .to_string();
        Some((path, auth, body))
    }

    async fn spawn_server<F>(handler: F) -> String
    where
        F: Fn(usize, &str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let c = Arc::clone(&counter);
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some((path, auth, body)) = read_req(&mut stream).await {
                        let idx = c.fetch_add(1, Ordering::SeqCst);
                        let (st, resp_body) = h(idx, &path, &auth, &body);
                        let wire = format!(
                            "HTTP/1.1 {st} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(wire.as_bytes()).await;
                    }
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    fn build_session(db: Db, oauth_base: &str, helix_base: &str) -> Arc<TwitchHelixSession> {
        crate::util::http::ensure_rustls_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth = TwitchAuthClient::with_endpoints(
            client.clone(),
            TwitchEndpoints {
                device_url: format!("{oauth_base}/oauth2/device"),
                token_url: format!("{oauth_base}/oauth2/token"),
                validate_url: format!("{oauth_base}/oauth2/validate"),
                revoke_url: format!("{oauth_base}/oauth2/revoke"),
                allow_test_verification_uri: true,
            },
            Duration::from_secs(3),
            Duration::from_millis(20),
            Duration::from_millis(10),
        );
        let helix = TwitchHelixClient::with_base_url_and_config(
            client,
            helix_base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        TwitchHelixSession::new(db, auth, helix, Arc::new(NoopSink))
    }

    /// TWSESS-01: HTTP 401 受信時に単発自動リフレッシュして 1 回だけ再試行し、再度の 401 では無限ループしない。
    #[tokio::test]
    async fn twsess_01_single_shot_refresh_on_401_and_no_loop() {
        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "sess01");
        let old_at = format!("{}{}", "at_old_", "01");
        let new_at = format!("{}{}", "at_new_", "02");
        let rt_old = format!("{}{}", "rt_old_", "01");
        let rt_new = format!("{}{}", "rt_new_", "02");
        let future_exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &old_at),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt_old),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp),
            (SETTING_TWITCH_USER_ID, "100"),
            (SETTING_TWITCH_USER_LOGIN, "tester"),
        ])
        .unwrap();

        let oauth_calls = Arc::new(AtomicUsize::new(0));
        let oauth_calls_bg = Arc::clone(&oauth_calls);
        let cid_bg = cid.clone();
        let new_at_bg = new_at.clone();
        let rt_new_bg = rt_new.clone();
        let oauth_base = spawn_server(move |_idx, path, _auth, _body| {
            oauth_calls_bg.fetch_add(1, Ordering::SeqCst);
            if path.starts_with("/oauth2/token") {
                (
                    200,
                    serde_json::json!({
                        "access_token": new_at_bg,
                        "refresh_token": rt_new_bg,
                        "expires_in": 3600,
                        "scope": ["user:read:follows"],
                        "token_type": "bearer"
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    serde_json::json!({
                        "client_id": cid_bg,
                        "login": "tester",
                        "user_id": "100",
                        "scopes": ["user:read:follows"],
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            }
        })
        .await;

        let seen_auth = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_auth_bg = Arc::clone(&seen_auth);
        let old_hdr = format!("Bearer {old_at}");
        let helix_base = spawn_server(move |_idx, _path, auth, _body| {
            seen_auth_bg.lock().unwrap().push(auth.to_string());
            if auth == old_hdr {
                (
                    401,
                    serde_json::json!({ "error": "Unauthorized" }).to_string(),
                )
            } else {
                (
                    200,
                    serde_json::json!({
                        "data": [{
                            "id": "100",
                            "login": "tester",
                            "display_name": "Tester"
                        }]
                    })
                    .to_string(),
                )
            }
        })
        .await;

        let session = build_session(db.clone(), &oauth_base, &helix_base);
        let users = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_users_by_ids(&auth, &["100"]).await
            })
            .await
            .expect("retry succeeds");
        assert_eq!(users.len(), 1);
        assert_eq!(oauth_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *seen_auth.lock().unwrap(),
            vec![format!("Bearer {old_at}"), format!("Bearer {new_at}")]
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .unwrap()
                .as_deref(),
            Some(new_at.as_str())
        );

        // 再度の常時 401 でもリフレッシュは 1 回だけ（ループしない）
        let oauth_calls2 = Arc::new(AtomicUsize::new(0));
        let oauth_calls2_bg = Arc::clone(&oauth_calls2);
        let cid_bg2 = cid.clone();
        let at_3 = format!("{}{}", "at_three_", "03");
        let at_3_bg = at_3.clone();
        let oauth_base2 = spawn_server(move |_idx, path, _auth, _body| {
            oauth_calls2_bg.fetch_add(1, Ordering::SeqCst);
            if path.starts_with("/oauth2/token") {
                (
                    200,
                    serde_json::json!({
                        "access_token": at_3_bg,
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    serde_json::json!({
                        "client_id": cid_bg2,
                        "login": "tester",
                        "user_id": "100",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            }
        })
        .await;
        let helix_always_401 = spawn_server(|_idx, _path, _auth, _body| {
            (
                401,
                serde_json::json!({ "error": "Unauthorized" }).to_string(),
            )
        })
        .await;
        let session2 = build_session(db, &oauth_base2, &helix_always_401);
        let err = session2
            .call_with_refresh(|helix, auth| async move {
                helix.get_users_by_ids(&auth, &["100"]).await
            })
            .await
            .expect_err("must stop after single refresh retry");
        assert!(matches!(
            err,
            TwitchSessionError::Helix(HelixError::Unauthorized)
        ));
        assert_eq!(oauth_calls2.load(Ordering::SeqCst), 2);
    }

    /// TWSESS-02: 確定 `invalid_grant` 時のみローカルセッションを消去し、`Unreadable` 時は暗号文を破壊しない。
    #[tokio::test]
    async fn twsess_02_invalid_grant_clears_and_unreadable_preserved() {
        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "sess02");
        let old_at = format!("{}{}", "at_exp_", "01");
        let rt_bad = format!("{}{}", "rt_bad_", "01");
        let future_exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &old_at),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt_bad),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp),
            (SETTING_TWITCH_USER_ID, "100"),
            (SETTING_TWITCH_USER_LOGIN, "tester"),
        ])
        .unwrap();

        let oauth_bad = spawn_server(|_idx, _path, _auth, _body| {
            (
                400,
                serde_json::json!({ "error": "invalid_grant" }).to_string(),
            )
        })
        .await;
        let helix_401 = spawn_server(|_idx, _path, _auth, _body| {
            (
                401,
                serde_json::json!({ "error": "Unauthorized" }).to_string(),
            )
        })
        .await;
        let session = build_session(db.clone(), &oauth_bad, &helix_401);
        let err = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_users_by_ids(&auth, &["100"]).await
            })
            .await
            .expect_err("must clear and return NotConnected");
        assert!(matches!(err, TwitchSessionError::NotConnected));
        assert!(matches!(
            db.setting_state(SETTING_TWITCH_ACCESS_TOKEN).unwrap(),
            SecretSettingState::Unset
        ));
        assert!(matches!(
            db.setting_state(SETTING_TWITCH_REFRESH_TOKEN).unwrap(),
            SecretSettingState::Unset
        ));

        // Unreadable 時は DB を一切触らず Unreadable エラーを返し暗号文を温存する
        let temp_dir = std::env::temp_dir().join(format!(
            "ytb_twsess_unreadable_{}_{}",
            std::process::id(),
            now_utc_epoch_sec()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let corrupt = format!("{}CORRUPT_TW_AT", crate::util::dpapi::DPAPI_PREFIX);
        {
            let file_db = Db::connect(&db_path).unwrap();
            drop(file_db);
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                rusqlite::params![SETTING_TWITCH_ACCESS_TOKEN, &corrupt],
            )
            .unwrap();
        }
        let file_db = Db::connect(&db_path).unwrap();
        let session_unr = build_session(file_db, &oauth_bad, &helix_401);
        let err_unr = session_unr
            .call_with_refresh(|helix, auth| async move {
                helix.get_users_by_ids(&auth, &["100"]).await
            })
            .await
            .expect_err("must return Unreadable");
        assert!(matches!(err_unr, TwitchSessionError::Unreadable));
        let raw_after: String = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTING_TWITCH_ACCESS_TOKEN],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_after, corrupt);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// TWSESS-03: `call_with_user_and_refresh` は `user_id` 欠落時に `validate` で補完し、
    /// `Unreadable` 時は `NotConnected` に潰さず `Unreadable` を返す。
    #[tokio::test]
    async fn twsess_03_user_id_backfill_and_unreadable_preserved() {
        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "sess03");
        let tok = format!("{}{}", "at_", "sess03");
        let rt = format!("{}{}", "rt_", "sess03");
        let future_exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp),
        ])
        .unwrap();

        let cid_bg = cid.clone();
        let val_hits = Arc::new(AtomicUsize::new(0));
        let val_hits_bg = Arc::clone(&val_hits);
        let oauth_base = spawn_server(move |_idx, _path, _auth, _body| {
            val_hits_bg.fetch_add(1, Ordering::SeqCst);
            (
                200,
                serde_json::json!({
                    "client_id": cid_bg,
                    "login": "viewer",
                    "user_id": "777",
                    "scopes": ["user:read:follows"],
                    "expires_in": 3600
                })
                .to_string(),
            )
        })
        .await;
        let seen_uid = Arc::new(StdMutex::new(String::new()));
        let seen_uid_bg = Arc::clone(&seen_uid);
        let helix_base = spawn_server(move |_idx, path, _auth, _body| {
            *seen_uid_bg.lock().unwrap() = path.to_string();
            (200, serde_json::json!({ "data": [] }).to_string())
        })
        .await;

        let session = build_session(db.clone(), &oauth_base, &helix_base);
        let res = session
            .call_with_user_and_refresh(|helix, auth, uid| async move {
                helix.get_followed_channels(&auth, &uid, 1).await
            })
            .await
            .expect("validate fills user_id");
        assert!(res.channels.is_empty());
        assert!(seen_uid.lock().unwrap().contains("user_id=777"));
        assert_eq!(
            db.setting_get(SETTING_TWITCH_USER_ID).unwrap().as_deref(),
            Some("777")
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_USER_LOGIN)
                .unwrap()
                .as_deref(),
            Some("viewer")
        );
        assert_eq!(val_hits.load(Ordering::SeqCst), 1);

        // 2 回目は DB 保存済み user_id を使い、/oauth2/validate を再呼出しない
        let res2 = session
            .call_with_user_and_refresh(|helix, auth, uid| async move {
                helix.get_followed_channels(&auth, &uid, 1).await
            })
            .await
            .expect("uses persisted user_id");
        assert!(res2.channels.is_empty());
        assert_eq!(val_hits.load(Ordering::SeqCst), 1);

        let temp_dir = std::env::temp_dir().join(format!(
            "ytb_twsess03_unreadable_{}_{}",
            std::process::id(),
            now_utc_epoch_sec()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let corrupt = format!("{}CORRUPT_TW_RT", crate::util::dpapi::DPAPI_PREFIX);
        {
            let file_db = Db::connect(&db_path).unwrap();
            drop(file_db);
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                rusqlite::params![SETTING_TWITCH_REFRESH_TOKEN, &corrupt],
            )
            .unwrap();
        }
        let file_db = Db::connect(&db_path).unwrap();
        let session_unr = build_session(file_db, &oauth_base, &helix_base);
        let err = session_unr
            .call_with_user_and_refresh(|helix, auth, uid| async move {
                helix.get_followed_channels(&auth, &uid, 1).await
            })
            .await
            .expect_err("must return Unreadable");
        assert!(matches!(err, TwitchSessionError::Unreadable));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// TWSESS-04: `refresh_token` 成功後の `validate_token` 一時障害（503）では
    /// ローテーション済み新トークンを `UNVALIDATED_TOKEN_EXPIRES_AT`（"-1"）で退避し、
    /// 次回は `/oauth2/token` を再回転せず `validate_token` のみ再試行して回復する。
    /// 並列 401 再試行での未検証トークン漏出・非一時障害上書き・CAS 競合上書きも拒否する。
    #[tokio::test]
    async fn twsess_04_refresh_preserves_rotated_token_on_transient_validate_error() {
        let db = Db::connect_in_memory().unwrap();
        let cid = ["cid_", "sess04"].concat();
        let alt_cid = ["cid_", "other04"].concat();
        let old_at = ["at_", "old04"].concat();
        let old_rt = ["rt_", "old04"].concat();
        let new_at = ["at_", "rot04"].concat();
        let new_rt = ["rt_", "rot04"].concat();
        let bad_at = ["at_", "bad04"].concat();
        let bad_rt = ["rt_", "bad04"].concat();
        let race_at = ["at_", "race04"].concat();
        let race_rt = ["rt_", "race04"].concat();
        let expired = "1".to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &old_at),
            (SETTING_TWITCH_REFRESH_TOKEN, &old_rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &expired),
            (SETTING_TWITCH_USER_ID, "501"),
            (SETTING_TWITCH_USER_LOGIN, "alice"),
        ])
        .unwrap();

        let cid_bg = cid.clone();
        let alt_cid_bg = alt_cid.clone();
        let db_bg = db.clone();
        let new_at_bg = new_at.clone();
        let new_rt_bg = new_rt.clone();
        let bad_at_bg = bad_at.clone();
        let bad_rt_bg = bad_rt.clone();
        let race_at_bg = race_at.clone();
        let race_rt_bg = race_rt.clone();
        let tok_hits = Arc::new(AtomicUsize::new(0));
        let tok_hits_bg = Arc::clone(&tok_hits);
        let val_hits = Arc::new(AtomicUsize::new(0));
        let val_hits_bg = Arc::clone(&val_hits);
        let oauth_base = spawn_server(move |_idx, path, _auth, body| {
            if path.starts_with("/oauth2/token") {
                let n = tok_hits_bg.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert!(body.contains("rt_old04"));
                    (
                        200,
                        serde_json::json!({
                            "access_token": new_at_bg,
                            "refresh_token": new_rt_bg,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                } else if n == 1 {
                    assert!(body.contains("rt_rot04"), "must use rotated token");
                    (
                        200,
                        serde_json::json!({
                            "access_token": bad_at_bg,
                            "refresh_token": bad_rt_bg,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                } else {
                    (
                        200,
                        serde_json::json!({
                            "access_token": race_at_bg,
                            "refresh_token": race_rt_bg,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                    )
                }
            } else {
                let n = val_hits_bg.fetch_add(1, Ordering::SeqCst);
                if n <= 2 {
                    (503, r#"{"status":503,"message":"unavailable"}"#.to_string())
                } else if n == 3 {
                    (
                        200,
                        serde_json::json!({
                            "client_id": cid_bg,
                            "login": "alice",
                            "user_id": "501",
                            "scopes": ["user:read:follows"],
                            "expires_in": 3600
                        })
                        .to_string(),
                    )
                } else if n == 4 {
                    (200, "{not-json".to_string())
                } else if n == 5 {
                    db_bg
                        .setting_set(SETTING_TWITCH_CLIENT_ID, &alt_cid_bg)
                        .unwrap();
                    (503, r#"{"status":503,"message":"unavailable"}"#.to_string())
                } else {
                    db_bg
                        .setting_set(SETTING_TWITCH_CLIENT_ID, &cid_bg)
                        .unwrap();
                    (
                        200,
                        serde_json::json!({
                            "client_id": alt_cid_bg,
                            "login": "carol",
                            "user_id": "999",
                            "scopes": ["user:read:follows"],
                            "expires_in": 3600
                        })
                        .to_string(),
                    )
                }
            }
        })
        .await;
        let helix_base =
            spawn_server(|_idx, _path, _auth, _body| (200, r#"{"data":[]}"#.to_string())).await;

        let session = build_session(db.clone(), &oauth_base, &helix_base);
        // 1 回目: validate 503 -> 呼び出しはエラーだが新トークンは "-1" 番兵付きで退避される
        let err = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_followed_channels(&auth, "501", 1).await
            })
            .await
            .expect_err("transient validate error must fail closed");
        assert!(matches!(err, TwitchSessionError::Auth(_)));
        assert_eq!(tok_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .unwrap()
                .as_deref(),
            Some(new_at.as_str())
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_REFRESH_TOKEN)
                .unwrap()
                .as_deref(),
            Some(new_rt.as_str())
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_TOKEN_EXPIRES_AT)
                .unwrap()
                .as_deref(),
            Some("-1")
        );

        // 2 回目: validate が再び 503 でも /oauth2/token は再回転せずフェイルクローズ
        let err_still_down = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_followed_channels(&auth, "501", 1).await
            })
            .await
            .expect_err("repeated validate 503 must fail closed without re-refresh");
        assert!(matches!(err_still_down, TwitchSessionError::Auth(_)));
        assert_eq!(tok_hits.load(Ordering::SeqCst), 1);

        // 3 回目: 並列 401 からの再試行でも未検証トークンを Helix へ流さず validate を先に試す
        let old_auth = HelixAuth::new(&cid, &old_at).unwrap();
        let err_concurrent_401 = session
            .refresh_after_401(&old_auth)
            .await
            .expect_err("concurrent 401 must not reuse unvalidated token");
        assert!(matches!(err_concurrent_401, TwitchSessionError::Auth(_)));
        assert_eq!(tok_hits.load(Ordering::SeqCst), 1);

        // 4 回目: validate が 200 回復したら /oauth2/token を叩かずに回復し正の有効期限を保存
        let ok = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_followed_channels(&auth, "501", 1).await
            })
            .await
            .expect("validate recovery succeeds without re-refresh");
        assert!(ok.channels.is_empty());
        assert_eq!(tok_hits.load(Ordering::SeqCst), 1);
        let recovered_exp: i64 = db
            .setting_get(SETTING_TWITCH_TOKEN_EXPIRES_AT)
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(recovered_exp > now_utc_epoch_sec());

        // 5 回目: 非一時障害（InvalidResponse）では新トークンで上書きしない
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "0")
            .unwrap();
        let err2 = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_followed_channels(&auth, "501", 1).await
            })
            .await
            .expect_err("invalid response must fail closed");
        assert!(matches!(
            err2,
            TwitchSessionError::Auth(TwitchAuthError::InvalidResponse)
        ));
        assert_eq!(
            db.setting_get(SETTING_TWITCH_REFRESH_TOKEN)
                .unwrap()
                .as_deref(),
            Some(new_rt.as_str())
        );

        // 6 回目: refresh 中の validate 503 保存で client_id が競合変更されていたら CAS 中止し上書きしない
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "0")
            .unwrap();
        let err_cas = session
            .call_with_refresh(|helix, auth| async move {
                helix.get_followed_channels(&auth, "501", 1).await
            })
            .await
            .expect_err("CAS abort on client_id change must fail closed");
        assert!(matches!(err_cas, TwitchSessionError::NotConnected));
        assert_eq!(
            db.setting_get(SETTING_TWITCH_REFRESH_TOKEN)
                .unwrap()
                .as_deref(),
            Some(new_rt.as_str())
        );

        // 7 回目: user_id 補完 validate 中に client_id が変更されたら user_id を保存しない
        db.setting_set(SETTING_TWITCH_USER_ID, "").unwrap();
        let future_exp = now_utc_epoch_sec().saturating_add(3600).to_string();
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp)
            .unwrap();
        let err_uid_cas = session
            .call_with_user_and_refresh(|helix, auth, uid| async move {
                helix.get_followed_channels(&auth, &uid, 1).await
            })
            .await
            .expect_err("CAS abort on user_id fill must return NotConnected");
        assert!(matches!(err_uid_cas, TwitchSessionError::NotConnected));
        assert_eq!(
            db.setting_get(SETTING_TWITCH_USER_ID).unwrap().as_deref(),
            Some("")
        );
    }
}
