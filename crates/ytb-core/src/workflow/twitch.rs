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
    SETTING_TWITCH_USER_ID, SETTING_TWITCH_USER_LOGIN, UNVALIDATED_TOKEN_EXPIRES_AT,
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
            SecretSettingState::Present(s) => s
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|&exp| exp != UNVALIDATED_TOKEN_EXPIRES_AT),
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

fn state_matches_opt(state: SecretSettingState, expected: Option<&str>) -> bool {
    match (state, expected) {
        (SecretSettingState::Present(cur), Some(exp)) => cur == exp,
        (SecretSettingState::Unset, None) => true,
        _ => false,
    }
}

fn effective_client_id_from_state(state: SecretSettingState) -> Option<String> {
    let override_val = match state {
        SecretSettingState::Present(v) => Some(v),
        SecretSettingState::Unset | SecretSettingState::Unreadable => None,
    };
    resolve_client_id(override_val.as_deref())
}

fn build_session_token_writes(
    tokens: &TokenResponse,
    fallback_refresh_token: Option<&str>,
    validated: &TokenValidation,
) -> SettingWriteBatch {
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
) -> SettingWriteBatch {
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
    expected_tokens: Option<(&str, &str)>,
) -> Result<(SettingWriteBatch, TwitchAuthStatus), WorkflowError> {
    let writes: SettingWriteBatch = SESSION_SETTING_KEYS
        .iter()
        .map(|&k| (k, String::new()))
        .collect();
    let entry_refs: Vec<(&str, &str)> = writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
    let committed = db.settings_set_batch_if(&entry_refs, |get_state| {
        let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
        let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
        if matches!(access_st, SecretSettingState::Unreadable)
            || matches!(refresh_st, SecretSettingState::Unreadable)
        {
            return false;
        }
        match expected_tokens {
            Some((exp_at, exp_rt)) => {
                let exp_at_opt = (!exp_at.is_empty()).then_some(exp_at);
                let exp_rt_opt = (!exp_rt.is_empty()).then_some(exp_rt);
                state_matches_opt(access_st, exp_at_opt)
                    && state_matches_opt(refresh_st, exp_rt_opt)
            }
            None => true,
        }
    })?;
    let status = twitch_auth_status_sync(db)?;
    Ok((if committed { writes } else { Vec::new() }, status))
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
    let expected_cid = client_id.trim().to_string();
    let (writes, status) = run_db(db, move |db| {
        if *cancel_check.borrow() {
            return Err(TwitchAuthError::Cancelled.into());
        }
        let writes = build_session_token_writes(&tokens, None, &validated);
        let entry_refs: Vec<(&str, &str)> =
            writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
        let committed = db.settings_set_batch_if(&entry_refs, |get_state| {
            let cur_cid = effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
            let access_unreadable = matches!(
                get_state(SETTING_TWITCH_ACCESS_TOKEN),
                SecretSettingState::Unreadable
            );
            let refresh_unreadable = matches!(
                get_state(SETTING_TWITCH_REFRESH_TOKEN),
                SecretSettingState::Unreadable
            );
            cur_cid.as_deref() == Some(expected_cid.as_str())
                && !access_unreadable
                && !refresh_unreadable
                && !*cancel_check.borrow()
        })?;
        if !committed {
            return Err(TwitchAuthError::Cancelled.into());
        }
        let status = twitch_auth_status_sync(db)?;
        Ok((writes, status))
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

    let Some(expected_cid) = snap.client_id.as_deref() else {
        // 実効 Client ID が消失した状態では更新・失効ができないため CAS 一致時のみセッションを切断する
        let exp_at = snap.access_token.clone().unwrap_or_default();
        let exp_rt = snap.refresh_token.clone().unwrap_or_default();
        let (writes, status) = run_db(db, move |db| {
            clear_session_if_matches_sync(db, Some((&exp_at, &exp_rt)))
        })
        .await?;
        emit_setting_changes(sink, writes);
        return Ok(status);
    };

    let now = now_utc_epoch_sec();
    let is_unvalidated = snap.expires_at == Some(UNVALIDATED_TOKEN_EXPIRES_AT);
    let needs_refresh_by_time = !is_unvalidated
        && snap
            .expires_at
            .is_some_and(|exp| is_token_expiring(exp, now));

    let mut force_refresh = needs_refresh_by_time || snap.access_token.is_none();
    if !force_refresh {
        if let Some(at) = snap.access_token.as_deref() {
            match client.validate_token(at).await {
                Ok(val) => {
                    if val.client_id.trim() != expected_cid.trim() {
                        // トークン発行元 Client ID との確定不一致時は CAS 一致でセッションを消去して切断する
                        let exp_at = snap.access_token.clone().unwrap_or_default();
                        let exp_rt = snap.refresh_token.clone().unwrap_or_default();
                        let (writes, status) = run_db(db, move |db| {
                            clear_session_if_matches_sync(db, Some((&exp_at, &exp_rt)))
                        })
                        .await?;
                        emit_setting_changes(sink, writes);
                        return Ok(status);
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
                    let exp_at = snap.access_token.clone();
                    let exp_rt = snap.refresh_token.clone();
                    let expected_cid_cas = expected_cid.trim().to_string();
                    let (writes, status) = run_db(db, move |db| {
                        let mut changed = Vec::new();
                        if !next_exp.is_empty() || is_unvalidated {
                            changed.push((SETTING_TWITCH_TOKEN_EXPIRES_AT, next_exp));
                        }
                        if next_uid != prev_uid {
                            changed.push((SETTING_TWITCH_USER_ID, next_uid));
                        }
                        if next_login != prev_login {
                            changed.push((SETTING_TWITCH_USER_LOGIN, next_login));
                        }
                        if changed.is_empty() {
                            return Ok((Vec::new(), twitch_auth_status_sync(db)?));
                        }
                        let entry_refs: Vec<(&str, &str)> =
                            changed.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
                        let committed = db.settings_set_batch_if(&entry_refs, |get_state| {
                            let cur_cid =
                                effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                            let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
                            let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
                            !matches!(access_st, SecretSettingState::Unreadable)
                                && !matches!(refresh_st, SecretSettingState::Unreadable)
                                && cur_cid.as_deref() == Some(expected_cid_cas.as_str())
                                && state_matches_opt(access_st, exp_at.as_deref())
                                && state_matches_opt(refresh_st, exp_rt.as_deref())
                        })?;
                        let status = twitch_auth_status_sync(db)?;
                        Ok((if committed { changed } else { Vec::new() }, status))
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
        let exp_at_owned = snap.access_token.clone().unwrap_or_default();
        let Some(rt) = snap.refresh_token.as_deref() else {
            // リフレッシュトークンが無く 401/期限切れなら CAS 一致時のみローカルセッションをクリアする
            let (writes, status) = run_db(db, move |db| {
                clear_session_if_matches_sync(db, Some((&exp_at_owned, "")))
            })
            .await?;
            emit_setting_changes(sink, writes);
            return Ok(status);
        };
        let Some(cid) = snap.client_id.as_deref() else {
            return Err(TwitchAuthError::MissingClientId.into());
        };
        let rt_owned = rt.to_string();
        let new_tokens = match client.refresh_token(cid, rt).await {
            Ok(t) => t,
            Err(e) if e.is_invalid_grant() => {
                let (writes, status) = run_db(db, move |db| {
                    clear_session_if_matches_sync(db, Some((&exp_at_owned, &rt_owned)))
                })
                .await?;
                emit_setting_changes(sink, writes);
                return Ok(status);
            }
            Err(e) => return Err(e.into()),
        };
        let validated = match client.validate_token(&new_tokens.access_token).await {
            Ok(v) => v,
            Err(e) if e.is_invalid_grant() => {
                let exp_at_cas = snap.access_token.clone().unwrap_or_default();
                let exp_rt_cas = rt_owned.clone();
                let (writes, status) = run_db(db, move |db| {
                    clear_session_if_matches_sync(db, Some((&exp_at_cas, &exp_rt_cas)))
                })
                .await?;
                emit_setting_changes(sink, writes);
                return Ok(status);
            }
            Err(e) if e.is_transient() => {
                let exp_at_cas = snap.access_token.clone();
                let exp_rt_cas = snap.refresh_token.clone();
                let expected_cid = cid.trim().to_string();
                let writes = run_db(db, move |db| {
                    let writes = build_rotated_unvalidated_writes(&new_tokens, Some(&rt_owned));
                    let entry_refs: Vec<(&str, &str)> =
                        writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
                    let committed = db.settings_set_batch_if(&entry_refs, |get_state| {
                        let cur_cid =
                            effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                        let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
                        let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
                        !matches!(access_st, SecretSettingState::Unreadable)
                            && !matches!(refresh_st, SecretSettingState::Unreadable)
                            && cur_cid.as_deref() == Some(expected_cid.as_str())
                            && state_matches_opt(access_st, exp_at_cas.as_deref())
                            && state_matches_opt(refresh_st, exp_rt_cas.as_deref())
                    })?;
                    Ok(if committed { writes } else { Vec::new() })
                })
                .await?;
                emit_setting_changes(sink, writes);
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        if validated.client_id.trim() != cid.trim() {
            let exp_at_cas = snap.access_token.clone().unwrap_or_default();
            let exp_rt_cas = rt_owned.clone();
            let (writes, status) = run_db(db, move |db| {
                clear_session_if_matches_sync(db, Some((&exp_at_cas, &exp_rt_cas)))
            })
            .await?;
            emit_setting_changes(sink, writes);
            return Ok(status);
        }
        let exp_at_cas = snap.access_token.clone();
        let exp_rt_cas = snap.refresh_token.clone();
        let expected_cid = cid.trim().to_string();
        let (writes, status) = run_db(db, move |db| {
            let writes = build_session_token_writes(&new_tokens, Some(&rt_owned), &validated);
            let entry_refs: Vec<(&str, &str)> =
                writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
            let committed = db.settings_set_batch_if(&entry_refs, |get_state| {
                let cur_cid = effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
                cur_cid.as_deref() == Some(expected_cid.as_str())
                    && state_matches_opt(
                        get_state(SETTING_TWITCH_ACCESS_TOKEN),
                        exp_at_cas.as_deref(),
                    )
                    && state_matches_opt(
                        get_state(SETTING_TWITCH_REFRESH_TOKEN),
                        exp_rt_cas.as_deref(),
                    )
            })?;
            let status = twitch_auth_status_sync(db)?;
            Ok((if committed { writes } else { Vec::new() }, status))
        })
        .await?;
        emit_setting_changes(sink, writes);
        return Ok(status);
    }

    Ok(snap.status)
}

/// 復号不能（`Unreadable`）な Twitch 機微設定キーを明示破棄する（Issue #674）。
///
/// - `twitch.access_token` を破棄するとき、`twitch.refresh_token` が `Unreadable` でなければ
///   残余セッション情報（`refresh_token`・`token_expires_at`・`user_id`・`user_login`）も
///   単一トランザクションで同時に削除する。
/// - `twitch.refresh_token` を破棄するとき、`twitch.access_token` が `Unset` であれば
///   付随メタデータ 3 キーも単一トランザクションで同時に削除し、孤立残留を防ぐ。
pub async fn twitch_discard_unreadable_key(
    db: &Db,
    sink: &dyn EventSink,
    key: &'static str,
) -> Result<TwitchAuthStatus, WorkflowError> {
    if !matches!(
        key,
        SETTING_TWITCH_ACCESS_TOKEN | SETTING_TWITCH_REFRESH_TOKEN
    ) {
        return Err(WorkflowError::invalid_input(
            "Twitch の暗号化機微設定キーではありません",
        ));
    }
    let (writes, status) = run_db(db, move |db| {
        let mut writes = vec![(key, String::new())];
        match key {
            SETTING_TWITCH_ACCESS_TOKEN => {
                let refresh_unreadable = matches!(
                    db.setting_state(SETTING_TWITCH_REFRESH_TOKEN)?,
                    SecretSettingState::Unreadable
                );
                if !refresh_unreadable {
                    writes.push((SETTING_TWITCH_REFRESH_TOKEN, String::new()));
                    writes.push((SETTING_TWITCH_TOKEN_EXPIRES_AT, String::new()));
                    writes.push((SETTING_TWITCH_USER_ID, String::new()));
                    writes.push((SETTING_TWITCH_USER_LOGIN, String::new()));
                }
            }
            SETTING_TWITCH_REFRESH_TOKEN => {
                let access_unset = matches!(
                    db.setting_state(SETTING_TWITCH_ACCESS_TOKEN)?,
                    SecretSettingState::Unset
                );
                if access_unset {
                    writes.push((SETTING_TWITCH_TOKEN_EXPIRES_AT, String::new()));
                    writes.push((SETTING_TWITCH_USER_ID, String::new()));
                    writes.push((SETTING_TWITCH_USER_LOGIN, String::new()));
                }
            }
            _ => {}
        }
        let entry_refs: Vec<(&str, &str)> =
            writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
        db.settings_set_batch(&entry_refs)?;
        let status = twitch_auth_status_sync(db)?;
        Ok((writes, status))
    })
    .await?;
    emit_setting_changes(sink, writes);
    Ok(status)
}

/// サインアウト: 単一トランザクションでローカルセッション 5 キーを先行消去してから、
/// ベストエフォートで旧アクセストークンの `revoke` を試みる。
///
/// - 先行消去により、`revoke` 待機中に並走する `validate_and_refresh` は CAS 不一致で破棄され、
///   他の DB 読取も古い `Connected` 状態を拾わない。
/// - `Unreadable` 状態のときは暗号文を温存するため何も変更せず返す。
/// - 戻り値の第 2 要素は `revoke` 失敗時の非致命警告メッセージ（トークン・URL は含まない）。
pub async fn twitch_sign_out(
    db: &Db,
    client: &TwitchAuthClient,
    sink: &dyn EventSink,
) -> Result<(TwitchAuthStatus, Option<String>), WorkflowError> {
    let (cleared, captured, writes, status) = run_db(db, |db| {
        let writes: SettingWriteBatch = SESSION_SETTING_KEYS
            .iter()
            .map(|&k| (k, String::new()))
            .collect();
        let entry_refs: Vec<(&str, &str)> =
            writes.iter().map(|&(k, ref v)| (k, v.as_str())).collect();
        let mut captured: Option<(Option<String>, Option<String>)> = None;
        let cleared = db.settings_set_batch_if(&entry_refs, |get_state| {
            let access_st = get_state(SETTING_TWITCH_ACCESS_TOKEN);
            let refresh_st = get_state(SETTING_TWITCH_REFRESH_TOKEN);
            if matches!(access_st, SecretSettingState::Unreadable)
                || matches!(refresh_st, SecretSettingState::Unreadable)
            {
                return false;
            }
            let cid = effective_client_id_from_state(get_state(SETTING_TWITCH_CLIENT_ID));
            let at = match access_st {
                SecretSettingState::Present(v) => Some(v),
                SecretSettingState::Unset | SecretSettingState::Unreadable => None,
            };
            captured = Some((cid, at));
            true
        })?;
        let status = twitch_auth_status_sync(db)?;
        Ok((cleared, captured, writes, status))
    })
    .await?;

    if !cleared {
        return Ok((status, None));
    }
    emit_setting_changes(sink, writes);

    let mut revoke_warning = None;
    let final_status = if let Some((Some(cid), Some(at))) = captured {
        if let Err(err) = client.revoke_token(&cid, &at).await {
            tracing::warn!(error = %err, "Twitch トークン失効 (revoke) に失敗しましたがローカル切断は完了済みです");
            revoke_warning = Some(err.to_string());
        }
        // revoke 待機中の twitch.client_id 変更・クリアや再ログインを反映して最新状態を返す
        run_db(db, twitch_auth_status_sync).await?
    } else {
        status
    };
    Ok((final_status, revoke_warning))
}

/// フォロー中 Twitch チャンネルの一括取り込み結果（Issue #675）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedImportOutcome {
    pub total_followed: usize,
    pub imported: usize,
    pub skipped_existing: usize,
    pub truncated: bool,
}

/// 認証済みユーザーのフォロー中 Twitch チャンネルを一括購読する（Issue #675）。
/// 既存購読は上書きスキップし、新規分のみ `/users` でアイコンを補完して `tw:u:<id>` + `handle` 登録する。
pub async fn twitch_import_followed_channels(
    db: &Db,
    session: &crate::twitch_session::TwitchHelixSession,
    category_id: Option<i64>,
    feed_poller: &crate::feed::FeedPoller,
) -> Result<FollowedImportOutcome, WorkflowError> {
    let (initial_cid, initial_uid) = run_db(db, |db| {
        let status = twitch_auth_status_sync(db)?;
        match status.state {
            TwitchConnectionState::Connected => {
                let cid = resolve_effective_client_id_sync(db)?;
                Ok((cid, status.user_id))
            }
            TwitchConnectionState::Unreadable => Err(WorkflowError::TwitchSession(
                crate::twitch_session::TwitchSessionError::Unreadable,
            )),
            TwitchConnectionState::Disconnected => Err(WorkflowError::TwitchSession(
                crate::twitch_session::TwitchSessionError::NotConnected,
            )),
        }
    })
    .await?;

    let followed = session
        .call_with_user_and_refresh(|helix, auth, user_id| async move {
            helix
                .get_followed_channels(
                    &auth,
                    &user_id,
                    crate::twitch::helix::DEFAULT_MAX_FOLLOW_PAGES,
                )
                .await
        })
        .await?;
    let total_followed = followed.channels.len();
    let truncated = followed.truncated;

    let existing_ids: std::collections::HashSet<String> = run_db(db, |db| {
        Ok(db
            .channel_list()?
            .into_iter()
            .map(|c| c.channel_id)
            .collect())
    })
    .await?;

    let to_import: Vec<_> = followed
        .channels
        .into_iter()
        .filter(|ch| !existing_ids.contains(&ch.channel_key().to_string()))
        .collect();
    let skipped_existing = total_followed.saturating_sub(to_import.len());
    if to_import.is_empty() {
        return Ok(FollowedImportOutcome {
            total_followed,
            imported: 0,
            skipped_existing,
            truncated,
        });
    }

    let ids: Vec<String> = to_import.iter().map(|c| c.broadcaster_id.clone()).collect();
    let profile_map: std::collections::HashMap<String, Option<String>> = session
        .call_with_refresh(|helix, auth| {
            let list = ids.clone();
            async move {
                let refs: Vec<&str> = list.iter().map(String::as_str).collect();
                helix.get_users_by_ids(&auth, &refs).await
            }
        })
        .await
        .map(|users| {
            users
                .into_iter()
                .map(|u| (u.id, u.profile_image_url))
                .collect()
        })
        .unwrap_or_default();

    let (imported, skipped_late) = run_db(db, move |db| {
        let ensure_session_unchanged = || -> Result<(), WorkflowError> {
            let cur_status = twitch_auth_status_sync(db)?;
            match cur_status.state {
                TwitchConnectionState::Connected => {}
                TwitchConnectionState::Unreadable => {
                    return Err(WorkflowError::TwitchSession(
                        crate::twitch_session::TwitchSessionError::Unreadable,
                    ));
                }
                TwitchConnectionState::Disconnected => {
                    return Err(WorkflowError::TwitchSession(
                        crate::twitch_session::TwitchSessionError::NotConnected,
                    ));
                }
            }
            let cur_cid = resolve_effective_client_id_sync(db)?;
            if cur_cid != initial_cid
                || (initial_uid.is_some() && cur_status.user_id != initial_uid)
            {
                return Err(WorkflowError::TwitchSession(
                    crate::twitch_session::TwitchSessionError::NotConnected,
                ));
            }
            Ok(())
        };
        ensure_session_unchanged()?;
        let mut count = 0usize;
        let mut skipped = 0usize;
        for ch in to_import {
            ensure_session_unchanged()?;
            let ch_key = ch.channel_key().to_string();
            // `/users` 取得中に別経路で購読されたチャンネルはタイトル・カテゴリを上書きせずスキップする
            if db.channel_get(&ch_key)?.is_some() {
                skipped += 1;
                continue;
            }
            let thumb = profile_map
                .get(&ch.broadcaster_id)
                .and_then(Option::as_deref);
            let title = if ch.broadcaster_name.trim().is_empty() {
                &ch.broadcaster_login
            } else {
                &ch.broadcaster_name
            };
            db.feed_subscribe_with_handle(
                &crate::db::SubscribeArgs {
                    channel_id: &ch_key,
                    title,
                    thumbnail_url: thumb,
                    category_id,
                    entries: &[],
                    etag: None,
                    last_modified: None,
                },
                Some(&ch.broadcaster_login),
            )?;
            count += 1;
        }
        Ok((count, skipped))
    })
    .await?;

    let skipped_existing = skipped_existing.saturating_add(skipped_late);
    if imported > 0 {
        feed_poller.wake_twitch_now();
    }
    Ok(FollowedImportOutcome {
        total_followed,
        imported,
        skipped_existing,
        truncated,
    })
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

        // `settings://changed` で access_token / refresh_token が実際に送出され空文字マスクされること
        let mut saw_access = false;
        let mut saw_refresh = false;
        for ev in sink.events() {
            if let AppEvent::SettingsChanged(sc) = ev.as_ref() {
                if sc.key == SETTING_TWITCH_ACCESS_TOKEN {
                    saw_access = true;
                    assert_eq!(sc.value, "", "secret leaked in event for {}", sc.key);
                } else if sc.key == SETTING_TWITCH_REFRESH_TOKEN {
                    saw_refresh = true;
                    assert_eq!(sc.value, "", "secret leaked in event for {}", sc.key);
                }
            }
        }
        assert!(saw_access, "expected SettingsChanged for access_token");
        assert!(saw_refresh, "expected SettingsChanged for refresh_token");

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

    /// TWFLOW-04: `validate` 待機中にサインアウトが完了した場合、遅れて着地した `validate` が
    /// CAS 不一致で書込を破棄し、切断済みセッションを復活させない。
    #[tokio::test]
    async fn twflow_04_validate_cas_ignores_stale_write_after_concurrent_sign_out() {
        let cid = ["wf_cid_", "cas"].concat();
        let old_at = ["wf_acc_", "cas_old"].concat();
        let old_rt = ["wf_ref_", "cas_old"].concat();
        let cid_j = cid.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_slot = Arc::new(Mutex::new(Some(entered_tx)));
        let release_slot = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cid_j = cid_j.clone();
                let entered_slot = Arc::clone(&entered_slot);
                let release_slot = Arc::clone(&release_slot);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = if path == "/oauth2/validate" {
                        if let Some(tx) = entered_slot.lock().expect("lock").take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_slot.lock().await.take() {
                            let _ = rx.await;
                        }
                        serde_json::json!({
                            "client_id": cid_j,
                            "login": "stale_user",
                            "scopes": ["user:read:follows"],
                            "user_id": "111222",
                            "expires_in": 3600
                        })
                        .to_string()
                    } else {
                        String::new()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://127.0.0.1:{}", addr.port());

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

        let db_bg = db.clone();
        let client_bg = client.clone();
        let sink_bg = Arc::clone(&sink);
        let validate_task = tokio::spawn(async move {
            twitch_validate_and_refresh(&db_bg, &client_bg, sink_bg.as_ref()).await
        });

        entered_rx.await.expect("validate entered");
        let (signed_out, _) = twitch_sign_out(&db, &client, sink.as_ref())
            .await
            .expect("sign out");
        assert_eq!(signed_out.state, TwitchConnectionState::Disconnected);
        let _ = release_tx.send(());

        let late_status = validate_task.await.expect("join").expect("validate ok");
        assert_eq!(late_status.state, TwitchConnectionState::Disconnected);
        for &k in SESSION_SETTING_KEYS {
            assert_eq!(db.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
        }
    }

    /// TWFLOW-05: `twitch_sign_out` が `Unreadable` 暗号文を破壊せずそのまま温存する。
    #[tokio::test]
    async fn twflow_05_sign_out_preserves_unreadable_ciphertext() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tw_signout_unreadable.db");
        let corrupt = format!("{}TWITCH_SIGNOUT_BLOB", crate::util::dpapi::DPAPI_PREFIX);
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

        let (status, warn) = twitch_sign_out(&db, &client, sink.as_ref())
            .await
            .expect("sign out returns unreadable without wiping");
        assert_eq!(status.state, TwitchConnectionState::Unreadable);
        assert!(warn.is_none());

        let raw: String = rusqlite::Connection::open(&db_path)
            .expect("open verify")
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTING_TWITCH_ACCESS_TOKEN],
                |r| r.get(0),
            )
            .expect("query raw");
        assert_eq!(raw, corrupt);
    }

    /// TWFLOW-06: `access_token` 破棄時は復号可能な残余セッションも一括消去し、
    /// `refresh_token` も `Unreadable` ならそちらの暗号文は温存する。
    #[tokio::test]
    async fn twflow_06_discard_access_token_cleans_orphan_or_preserves_unreadable_refresh() {
        // ケース 1: access_token のみ Unreadable、refresh_token は復号可能
        let dir1 = tempfile::tempdir().expect("tempdir");
        let db1_path = dir1.path().join("tw_disc_1.db");
        let corrupt = format!("{}TWITCH_DISC_AT", crate::util::dpapi::DPAPI_PREFIX);
        {
            let db = Db::connect(&db1_path).expect("init");
            db.setting_set(SETTING_TWITCH_REFRESH_TOKEN, &["rt_", "orphan"].concat())
                .expect("rt");
            db.setting_set(SETTING_TWITCH_USER_ID, "123").expect("uid");
            db.setting_set(SETTING_TWITCH_USER_LOGIN, "alice")
                .expect("login");
            db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "999999")
                .expect("exp");
        }
        {
            let conn = rusqlite::Connection::open(&db1_path).expect("raw");
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                [SETTING_TWITCH_ACCESS_TOKEN, corrupt.as_str()],
            )
            .expect("insert corrupt");
        }
        let db1 = Db::connect(&db1_path).expect("reopen");
        let sink1 = CaptureSink::new();
        let st1 = twitch_discard_unreadable_key(&db1, sink1.as_ref(), SETTING_TWITCH_ACCESS_TOKEN)
            .await
            .expect("discard ok");
        assert_eq!(st1.state, TwitchConnectionState::Disconnected);
        for &k in SESSION_SETTING_KEYS {
            assert_eq!(db1.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
        }

        // ケース 2: 両方 Unreadable かつ付随メタデータ 3 キーが存在する状態から
        // access_token -> refresh_token の順に破棄すると、1 回目は refresh_token とメタデータを温存し、
        // 2 回目で全 5 キーが空文字化されて孤立残留しない
        let dir2 = tempfile::tempdir().expect("tempdir");
        let db2_path = dir2.path().join("tw_disc_2.db");
        let corrupt_rt = format!("{}TWITCH_DISC_RT", crate::util::dpapi::DPAPI_PREFIX);
        {
            let db = Db::connect(&db2_path).expect("init");
            db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "999999")
                .expect("exp");
            db.setting_set(SETTING_TWITCH_USER_ID, "456").expect("uid");
            db.setting_set(SETTING_TWITCH_USER_LOGIN, "bob")
                .expect("login");
        }
        {
            let conn = rusqlite::Connection::open(&db2_path).expect("raw");
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                [SETTING_TWITCH_ACCESS_TOKEN, corrupt.as_str()],
            )
            .expect("insert at");
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                [SETTING_TWITCH_REFRESH_TOKEN, corrupt_rt.as_str()],
            )
            .expect("insert rt");
        }
        let db2 = Db::connect(&db2_path).expect("reopen");
        let sink2 = CaptureSink::new();
        let st2 = twitch_discard_unreadable_key(&db2, sink2.as_ref(), SETTING_TWITCH_ACCESS_TOKEN)
            .await
            .expect("discard at ok");
        assert_eq!(st2.state, TwitchConnectionState::Unreadable);
        assert_eq!(st2.unreadable_keys, vec![SETTING_TWITCH_REFRESH_TOKEN]);
        let raw_rt: String = rusqlite::Connection::open(&db2_path)
            .expect("verify")
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTING_TWITCH_REFRESH_TOKEN],
                |r| r.get(0),
            )
            .expect("query rt");
        assert_eq!(raw_rt, corrupt_rt);

        let st3 = twitch_discard_unreadable_key(&db2, sink2.as_ref(), SETTING_TWITCH_REFRESH_TOKEN)
            .await
            .expect("discard rt ok");
        assert_eq!(st3.state, TwitchConnectionState::Disconnected);
        for &k in SESSION_SETTING_KEYS {
            assert_eq!(db2.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
        }
    }

    /// TWFLOW-07: `revoke` 遅延中に並走 `refresh` が完了する逆順競合でも、
    /// 先行 DB 消去により新トークンが書かれず全 5 キーが空文字のまま保たれる。
    #[tokio::test]
    async fn twflow_07_sign_out_clears_before_delayed_revoke_blocking_concurrent_refresh() {
        let cid = ["wf_cid_", "rev_race"].concat();
        let old_at = ["wf_acc_", "rev_old"].concat();
        let old_rt = ["wf_ref_", "rev_old"].concat();
        let new_at = ["wf_acc_", "rev_new"].concat();
        let new_rt = ["wf_ref_", "rev_new"].concat();
        let cid_j = cid.clone();
        let new_at_j = new_at.clone();
        let new_rt_j = new_rt.clone();

        let (rev_entered_tx, rev_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (rev_release_tx, rev_release_rx) = tokio::sync::oneshot::channel::<()>();
        let rev_entered = Arc::new(Mutex::new(Some(rev_entered_tx)));
        let rev_release = Arc::new(tokio::sync::Mutex::new(Some(rev_release_rx)));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cid_j = cid_j.clone();
                let new_at_j = new_at_j.clone();
                let new_rt_j = new_rt_j.clone();
                let rev_entered = Arc::clone(&rev_entered);
                let rev_release = Arc::clone(&rev_release);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = match path {
                        "/oauth2/revoke" => {
                            if let Some(tx) = rev_entered.lock().expect("lock").take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = rev_release.lock().await.take() {
                                let _ = rx.await;
                            }
                            String::new()
                        }
                        "/oauth2/token" => serde_json::json!({
                            "access_token": new_at_j,
                            "refresh_token": new_rt_j,
                            "expires_in": 3600,
                            "scope": ["user:read:follows"],
                            "token_type": "bearer"
                        })
                        .to_string(),
                        "/oauth2/validate" => serde_json::json!({
                            "client_id": cid_j,
                            "login": "race_user",
                            "scopes": ["user:read:follows"],
                            "user_id": "222333",
                            "expires_in": 3600
                        })
                        .to_string(),
                        _ => String::new(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://127.0.0.1:{}", addr.port());

        let db = Db::connect_in_memory().expect("db");
        db.setting_set(SETTING_TWITCH_CLIENT_ID, &cid).expect("cid");
        db.setting_set(SETTING_TWITCH_ACCESS_TOKEN, &old_at)
            .expect("at");
        db.setting_set(SETTING_TWITCH_REFRESH_TOKEN, &old_rt)
            .expect("rt");
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "1")
            .expect("exp");
        let sink = CaptureSink::new();
        let client = mock_client(&base);

        // sign_out が revoke 待機に入った時点で DB は既に Disconnected であること
        let db_so = db.clone();
        let cl_so = client.clone();
        let sk_so = Arc::clone(&sink);
        let sign_out_task =
            tokio::spawn(async move { twitch_sign_out(&db_so, &cl_so, sk_so.as_ref()).await });
        rev_entered_rx.await.expect("revoke entered");
        assert_eq!(
            twitch_auth_status_sync(&db).expect("status").state,
            TwitchConnectionState::Disconnected
        );

        // revoke 待機中に refresh を完了させても DB が新トークンで復活しないこと
        let ref_st = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("refresh ok");
        assert_eq!(ref_st.state, TwitchConnectionState::Disconnected);

        // revoke 待機中に twitch.client_id をクリアした場合、完了時の返却 status が最新値を反映すること
        db.setting_set(SETTING_TWITCH_CLIENT_ID, "")
            .expect("clear cid during revoke");

        let _ = rev_release_tx.send(());
        let (so_st, warn) = sign_out_task.await.expect("join").expect("sign out ok");
        assert_eq!(so_st.state, TwitchConnectionState::Disconnected);
        if crate::twitch::auth::default_client_id().is_none() {
            assert!(
                !so_st.client_id_configured,
                "stale client_id_configured=true returned after revoke"
            );
        }
        assert!(warn.is_none());
        for &k in SESSION_SETTING_KEYS {
            assert_eq!(db.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
        }
    }

    /// TWFLOW-08: 実効 Client ID 変更（不一致または消失）時に `twitch_validate_and_refresh` が
    /// エラー固着せず CAS 消去で `Disconnected` へ戻す。
    #[tokio::test]
    async fn twflow_08_client_id_mismatch_or_removal_disconnects_session() {
        let cid_a = ["wf_cid_", "aaa"].concat();
        let cid_b = ["wf_cid_", "bbb"].concat();
        let tok = ["wf_acc_", "cid_change"].concat();
        let rt = ["wf_ref_", "cid_change"].concat();
        let cid_a_j = cid_a.clone();
        let base = spawn_mock_oauth(move |_idx, path| match path {
            "/oauth2/validate" => (
                200,
                serde_json::json!({
                    "client_id": cid_a_j,
                    "login": "cid_user",
                    "scopes": ["user:read:follows"],
                    "user_id": "555666",
                    "expires_in": 3600
                })
                .to_string(),
            ),
            _ => (404, String::new()),
        })
        .await;
        let client = mock_client(&base);
        let sink = CaptureSink::new();

        // 1) cid_A 発行トークンに対し twitch.client_id を cid_B へ変更した場合
        let db1 = Db::connect_in_memory().expect("db1");
        let future_exp = (now_utc_epoch_sec() + 7200).to_string();
        db1.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid_b),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp),
            (SETTING_TWITCH_USER_ID, "555666"),
            (SETTING_TWITCH_USER_LOGIN, "cid_user"),
        ])
        .expect("seed db1");
        let st1 = twitch_validate_and_refresh(&db1, &client, sink.as_ref())
            .await
            .expect("mismatch clears session");
        assert_eq!(st1.state, TwitchConnectionState::Disconnected);
        for &k in SESSION_SETTING_KEYS {
            assert_eq!(db1.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
        }
        assert_eq!(
            db1.setting_get(SETTING_TWITCH_CLIENT_ID)
                .expect("get")
                .as_deref(),
            Some(cid_b.as_str())
        );

        // 2) デフォルト Client ID 未設定ビルド相当で twitch.client_id を空クリアした場合
        if crate::twitch::auth::default_client_id().is_none() {
            let db2 = Db::connect_in_memory().expect("db2");
            db2.settings_set_batch(&[
                (SETTING_TWITCH_CLIENT_ID, ""),
                (SETTING_TWITCH_ACCESS_TOKEN, &tok),
                (SETTING_TWITCH_REFRESH_TOKEN, &rt),
                (SETTING_TWITCH_TOKEN_EXPIRES_AT, &future_exp),
                (SETTING_TWITCH_USER_ID, "555666"),
                (SETTING_TWITCH_USER_LOGIN, "cid_user"),
            ])
            .expect("seed db2");
            let st2 = twitch_validate_and_refresh(&db2, &client, sink.as_ref())
                .await
                .expect("missing cid clears session");
            assert_eq!(st2.state, TwitchConnectionState::Disconnected);
            for &k in SESSION_SETTING_KEYS {
                assert_eq!(db2.setting_get(k).expect("get").as_deref(), Some(""), "{k}");
            }
        }
    }

    /// WFTW-01: フォロー一括取り込みが複数ページを取得し、既存購読をタイトル非破壊でスキップし、
    /// 新規分のみ `/users` のアイコンと `handle` 付きで登録する。
    #[tokio::test]
    async fn wftw_01_import_followed_channels_paginates_and_skips_existing() {
        let db = Db::connect_in_memory().expect("db");
        db.feed_subscribe_with_handle(
            &crate::db::SubscribeArgs {
                channel_id: "tw:u:111",
                title: "Custom Title",
                thumbnail_url: None,
                category_id: None,
                entries: &[],
                etag: None,
                last_modified: None,
            },
            Some("existing_one"),
        )
        .expect("seed existing");

        let cid = format!("{}{}", "cid_", "wftw01");
        let tok = format!("{}{}", "at_", "wftw01");
        let rt = format!("{}{}", "rt_", "wftw01");
        let exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (SETTING_TWITCH_USER_ID, "999"),
            (SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .expect("seed session");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..n]);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.starts_with("/channels/followed") {
                        if path.contains("after=page2") {
                            serde_json::json!({
                                "data": [{
                                    "broadcaster_id": "333",
                                    "broadcaster_login": "three",
                                    "broadcaster_name": "Three",
                                    "followed_at": "2026-01-03T00:00:00Z"
                                }],
                                "pagination": {}
                            })
                            .to_string()
                        } else {
                            serde_json::json!({
                                "data": [
                                    {
                                        "broadcaster_id": "111",
                                        "broadcaster_login": "existing_one",
                                        "broadcaster_name": "Upstream Name",
                                        "followed_at": "2026-01-01T00:00:00Z"
                                    },
                                    {
                                        "broadcaster_id": "222",
                                        "broadcaster_login": "two",
                                        "broadcaster_name": "Two",
                                        "followed_at": "2026-01-02T00:00:00Z"
                                    }
                                ],
                                "pagination": { "cursor": "page2" }
                            })
                            .to_string()
                        }
                    } else if path.starts_with("/users") {
                        assert!(
                            !path.contains("id=111"),
                            "existing channel should not be fetched in /users: {path}"
                        );
                        serde_json::json!({
                            "data": [
                                {
                                    "id": "222",
                                    "login": "two",
                                    "display_name": "Two",
                                    "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/two.png"
                                },
                                {
                                    "id": "333",
                                    "login": "three",
                                    "display_name": "Three",
                                    "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/three.png"
                                }
                            ]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({ "data": [] }).to_string()
                    };
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                });
            }
        });

        crate::util::http::ensure_rustls_provider();
        let base = format!("http://{addr}");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth = TwitchAuthClient::with_endpoints(
            http.clone(),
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
        );
        let helix = crate::twitch::helix::TwitchHelixClient::with_base_url_and_config(
            http,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let sink = Arc::new(crate::ports::NoopEventSink);
        let session = crate::twitch_session::TwitchHelixSession::new(db.clone(), auth, helix, sink);
        let poller = crate::feed::FeedPoller::new_test(db.clone());

        let outcome = twitch_import_followed_channels(&db, session.as_ref(), None, &poller)
            .await
            .expect("import succeeds");
        assert_eq!(
            outcome,
            FollowedImportOutcome {
                total_followed: 3,
                imported: 2,
                skipped_existing: 1,
                truncated: false,
            }
        );

        let existing = db.channel_get("tw:u:111").unwrap().unwrap();
        assert_eq!(existing.title, "Custom Title");
        let two = db.channel_get("tw:u:222").unwrap().unwrap();
        assert_eq!(two.service, "twitch");
        assert_eq!(two.handle.as_deref(), Some("two"));
        assert_eq!(
            two.thumbnail_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/jtv_user_pictures/two.png")
        );
        let three = db.channel_get("tw:u:333").unwrap().unwrap();
        assert_eq!(three.handle.as_deref(), Some("three"));
        srv.abort();
    }

    /// WFTW-02: `/users` 取得中に別経路で購読されたチャンネルは上書きせず `skipped_existing` に計上する。
    #[tokio::test]
    async fn wftw_02_import_followed_skips_channel_subscribed_during_users_fetch() {
        let db = Db::connect_in_memory().expect("db");
        let cid = format!("{}{}", "cid_", "wftw02");
        let tok = format!("{}{}", "at_", "wftw02");
        let rt = format!("{}{}", "rt_", "wftw02");
        let exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (SETTING_TWITCH_USER_ID, "999"),
            (SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .expect("seed session");

        let db_race = db.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut stream, _)) = listener.accept().await {
                let db_in = db_race.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..n]);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.starts_with("/channels/followed") {
                        serde_json::json!({
                            "data": [{
                                "broadcaster_id": "222",
                                "broadcaster_login": "two",
                                "broadcaster_name": "Upstream Two",
                                "followed_at": "2026-01-02T00:00:00Z"
                            }],
                            "pagination": {}
                        })
                        .to_string()
                    } else if path.starts_with("/users") {
                        // `/users` 取得中に別経路で同一チャンネルが購読された状況を再現する
                        db_in
                            .feed_subscribe_with_handle(
                                &crate::db::SubscribeArgs {
                                    channel_id: "tw:u:222",
                                    title: "Race Custom Title",
                                    thumbnail_url: None,
                                    category_id: None,
                                    entries: &[],
                                    etag: None,
                                    last_modified: None,
                                },
                                Some("two"),
                            )
                            .expect("concurrent subscribe");
                        serde_json::json!({
                            "data": [{
                                "id": "222",
                                "login": "two",
                                "display_name": "Upstream Two",
                                "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/two.png"
                            }]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({ "data": [] }).to_string()
                    };
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                });
            }
        });

        crate::util::http::ensure_rustls_provider();
        let base = format!("http://{addr}");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth = TwitchAuthClient::with_endpoints(
            http.clone(),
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
        );
        let helix = crate::twitch::helix::TwitchHelixClient::with_base_url_and_config(
            http,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let sink = Arc::new(crate::ports::NoopEventSink);
        let session = crate::twitch_session::TwitchHelixSession::new(db.clone(), auth, helix, sink);
        let poller = crate::feed::FeedPoller::new_test(db.clone());

        let outcome = twitch_import_followed_channels(&db, session.as_ref(), None, &poller)
            .await
            .expect("import succeeds");
        assert_eq!(
            outcome,
            FollowedImportOutcome {
                total_followed: 1,
                imported: 0,
                skipped_existing: 1,
                truncated: false,
            }
        );
        assert_eq!(
            db.channel_get("tw:u:222").unwrap().unwrap().title,
            "Race Custom Title"
        );
        srv.abort();
    }

    /// WFTW-03: `/users` 通信中にサインアウト（または Client ID 変更）が起きた場合、
    /// DB 書込を中断し切断済みセッションのフォロー行を混入させない。
    #[tokio::test]
    async fn wftw_03_import_followed_aborts_when_session_changes_during_users_fetch() {
        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "wftw03");
        let tok = format!("{}{}", "at_", "wftw03");
        let rt = format!("{}{}", "rt_", "wftw03");
        let exp = (crate::twitch::auth::now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (SETTING_TWITCH_USER_ID, "999"),
            (SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db_srv = db.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let db_req = db_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = if path.starts_with("/channels/followed") {
                        serde_json::json!({
                            "data": [{
                                "broadcaster_id": "333",
                                "broadcaster_login": "three",
                                "broadcaster_name": "Three",
                                "followed_at": "2026-12-01T00:00:00Z"
                            }],
                            "pagination": {}
                        })
                        .to_string()
                    } else if path.starts_with("/users") {
                        // /users 待機中に別経路で Client ID 変更（切断）された競合を再現
                        db_req
                            .setting_set(SETTING_TWITCH_CLIENT_ID, "cid_changed")
                            .unwrap();
                        serde_json::json!({
                            "data": [{
                                "id": "333",
                                "login": "three",
                                "display_name": "Three"
                            }]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({ "data": [] }).to_string()
                    };
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                });
            }
        });

        crate::util::http::ensure_rustls_provider();
        let base = format!("http://{addr}");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth = TwitchAuthClient::with_endpoints(
            http.clone(),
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
        );
        let helix = crate::twitch::helix::TwitchHelixClient::with_base_url_and_config(
            http,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let sink = Arc::new(crate::ports::NoopEventSink);
        let session = crate::twitch_session::TwitchHelixSession::new(db.clone(), auth, helix, sink);
        let poller = crate::feed::FeedPoller::new_test(db.clone());

        let err = twitch_import_followed_channels(&db, session.as_ref(), None, &poller)
            .await
            .expect_err("import must abort after sign-out");
        assert!(matches!(
            err,
            WorkflowError::TwitchSession(crate::twitch_session::TwitchSessionError::NotConnected)
        ));
        assert!(db.channel_get("tw:u:333").unwrap().is_none());
        srv.abort();
    }

    /// TWFLOW-09: `twitch_validate_and_refresh` で `refresh_token` 成功後の
    /// `validate_token` 一時障害（503）ではローテーション済み新トークンを `UNVALIDATED_TOKEN_EXPIRES_AT`（"-1"）で退避し、
    /// 次回は `/oauth2/token` を再回転せず `validate_token` のみ再試行する。
    /// `expires_in` 欠落応答でも番兵 "-1" を解除でき、再リフレッシュ後の `validate_token` 401（確定拒否）ではセッションを消去する。
    #[tokio::test]
    async fn twflow_09_refresh_transient_validate_error_preserves_rotated_token_and_401_clears() {
        let cid = ["wf_cid_", "tw09"].concat();
        let cid_j = cid.clone();
        let old_at = ["wf_acc_", "old09"].concat();
        let old_rt = ["wf_ref_", "old09"].concat();
        let new_at = ["wf_acc_", "rot09"].concat();
        let new_rt = ["wf_ref_", "rot09"].concat();
        let new_at_j = new_at.clone();
        let new_rt_j = new_rt.clone();
        let tok_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tok_hits_bg = Arc::clone(&tok_hits);
        let val_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = spawn_mock_oauth(move |_idx, path| match path {
            "/oauth2/token" => {
                tok_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
            }
            "/oauth2/validate" => {
                let n = val_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n <= 1 {
                    (503, r#"{"status":503,"message":"unavailable"}"#.to_string())
                } else if n == 2 {
                    (
                        200,
                        serde_json::json!({
                            "client_id": cid_j,
                            "login": "bob",
                            "user_id": "901",
                            "scopes": ["user:read:follows"]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        401,
                        r#"{"status":401,"message":"invalid access token"}"#.to_string(),
                    )
                }
            }
            _ => (404, String::new()),
        })
        .await;

        let db = Db::connect_in_memory().expect("db");
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &old_at),
            (SETTING_TWITCH_REFRESH_TOKEN, &old_rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, "1"),
            (SETTING_TWITCH_USER_ID, "901"),
            (SETTING_TWITCH_USER_LOGIN, "bob"),
        ])
        .unwrap();
        let sink = CaptureSink::new();
        let client = mock_client(&base);

        // 1 回目: validate 503 -> エラー返却しつつローテーション済みトークンを "-1" で退避
        let err = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect_err("503 must return error");
        assert!(matches!(
            err,
            WorkflowError::TwitchAuth(TwitchAuthError::OAuthError { status: 503, .. })
        ));
        assert_eq!(tok_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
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
        // 外部ステータスへ番兵値 "-1" を露出しないこと
        assert_eq!(twitch_auth_status_sync(&db).unwrap().expires_at, None);
        // 退避時のイベントにも平文トークンが漏れないこと
        let serialized_events = format!("{:?}", sink.events());
        assert!(!serialized_events.contains(&new_at));
        assert!(!serialized_events.contains(&new_rt));

        // 2 回目: validate が引き続き 503 でも /oauth2/token は再回転せずフェイルクローズ
        let err_still_down = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect_err("repeated 503 must fail closed without re-refresh");
        assert!(matches!(
            err_still_down,
            WorkflowError::TwitchAuth(TwitchAuthError::OAuthError { status: 503, .. })
        ));
        assert_eq!(tok_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 3 回目: validate 200（expires_in 欠落）でも /oauth2/token を叩かずに番兵 "-1" を解除
        let st_ok = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("validate recovery succeeds");
        assert_eq!(st_ok.state, TwitchConnectionState::Connected);
        assert_eq!(tok_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            db.setting_get(SETTING_TWITCH_TOKEN_EXPIRES_AT)
                .unwrap()
                .as_deref(),
            Some("")
        );

        // 4 回目: 期限切れ再リフレッシュ後の validate 401 -> 確定拒否のためローカルセッション消去（client_id は保持）
        db.setting_set(SETTING_TWITCH_TOKEN_EXPIRES_AT, "1")
            .unwrap();
        let st = twitch_validate_and_refresh(&db, &client, sink.as_ref())
            .await
            .expect("401 clears session cleanly");
        assert_eq!(st.state, TwitchConnectionState::Disconnected);
        assert_eq!(tok_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            db.setting_get(SETTING_TWITCH_ACCESS_TOKEN)
                .unwrap()
                .as_deref(),
            Some("")
        );
        assert_eq!(
            db.setting_get(SETTING_TWITCH_CLIENT_ID).unwrap().as_deref(),
            Some(cid.as_str())
        );
    }
}
