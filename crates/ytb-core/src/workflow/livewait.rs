//! ライブ配信待機の共通ワークフロー（FR-44、仕様決定 BT）。

use crate::db::Db;
use crate::innertube::InnerTube;
use crate::livewait::{classify_broadcast, emit_changed, epoch_ms, LiveWaitPoller, WaitBroadcast};
use crate::model::{
    service_kind_for_media_id, BroadcastStatus, LiveWait, LiveWaitAddOutcome, MediaId, ServiceKind,
    VideoRef,
};
use crate::ports::EventSink;
use crate::twitch_session::TwitchHelixSession;
use crate::ytapi::{QuotaBucket, YtApi};

use super::{parse_video_id, run_db, WorkflowError};

/// 待機項目の各文字列の上限（`queue_save` と同じ扱い）。
pub const MAX_WAIT_TEXT_LEN: usize = 1024;

/// 待機候補の放送状態と必要時のメタを YtApi 優先 → InnerTube フォールバックで解決する。
pub async fn resolve_live_wait_candidate(
    video_id: &str,
    need_meta: bool,
    ytapi: &YtApi,
    innertube: &InnerTube,
) -> Result<(BroadcastStatus, Option<VideoRef>), WorkflowError> {
    if ytapi.can_use(QuotaBucket::Shared) {
        match ytapi.videos_list(&[video_id]).await {
            Ok(mut map) => {
                if let Some(item) = map.remove(video_id) {
                    let meta = if need_meta && !item.video_ref.title.trim().is_empty() {
                        Some(item.video_ref)
                    } else {
                        None
                    };
                    return Ok((item.meta.broadcast, meta));
                }
            }
            Err(e) => {
                let _ = e.should_fallback();
            }
        }
    }
    let status = innertube.broadcast_status(video_id).await?;
    let meta = if need_meta && matches!(classify_broadcast(&status), WaitBroadcast::Upcoming { .. })
    {
        innertube.video_meta(video_id).await.ok().flatten()
    } else {
        None
    };
    Ok((status, meta))
}

/// `live_wait_add`（Twitch 未注入時の互換ラッパ）。
pub async fn live_wait_add(
    video: VideoRef,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    poller: &LiveWaitPoller,
    event_sink: &dyn EventSink,
) -> Result<LiveWaitAddOutcome, WorkflowError> {
    live_wait_add_with_twitch(video, db, ytapi, innertube, poller, event_sink, None).await
}

/// `live_wait_add_with_twitch`（仕様決定 BT(1)・ED、Issue #675）。
/// YouTube の開始前枠に加え、Twitch チャンネル（`tw:live:<login>` / チャンネル URL）の
/// 配信開始待機を Helix `/users`・`/streams` 経由で受理する。
#[allow(clippy::too_many_arguments)]
pub async fn live_wait_add_with_twitch(
    video: VideoRef,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    poller: &LiveWaitPoller,
    event_sink: &dyn EventSink,
    twitch: Option<&TwitchHelixSession>,
) -> Result<LiveWaitAddOutcome, WorkflowError> {
    let video_id = parse_video_id(&video.video_id)?;
    let too_long =
        |s: &Option<String>| s.as_deref().unwrap_or("").chars().count() > MAX_WAIT_TEXT_LEN;
    if video.title.chars().count() > MAX_WAIT_TEXT_LEN
        || too_long(&video.channel_id)
        || too_long(&video.channel_title)
        || too_long(&video.thumbnail_url)
    {
        return Err(WorkflowError::invalid_input("待機項目の文字列が長すぎます"));
    }

    if let Some(MediaId::TwitchLive(login)) = MediaId::parse(&video_id) {
        let vid_check = video_id.clone();
        if run_db(db, move |db| Ok(db.live_wait_get(&vid_check)?.is_some())).await? {
            return Ok(LiveWaitAddOutcome::Duplicate);
        }
        let session = twitch.ok_or_else(|| {
            WorkflowError::invalid_input(
                "Twitch 配信開始待機には、設定画面の「外部サービス連携（Twitch）」からアカウントを接続してください",
            )
        })?;
        let users = session
            .call_with_refresh(|helix, auth| {
                let l = login.clone();
                async move { helix.get_users_by_logins(&auth, &[&l]).await }
            })
            .await?;
        let Some(user) = users.into_iter().next() else {
            return Err(WorkflowError::invalid_input(
                "指定された Twitch チャンネルが見つかりません",
            ));
        };
        let streams = session
            .call_with_refresh(|helix, auth| {
                let uid = user.id.clone();
                async move { helix.get_streams_by_user_ids(&auth, &[&uid]).await }
            })
            .await?;
        if streams.iter().any(|s| s.is_live()) {
            return Ok(LiveWaitAddOutcome::Live);
        }
        let title = {
            let trimmed = video.title.trim();
            if trimmed.is_empty() {
                user.display_name.clone()
            } else {
                trimmed.to_string()
            }
        };
        let entry = LiveWait {
            video_id: video_id.clone(),
            title,
            channel_id: Some(user.channel_key().to_string()),
            channel_title: Some(user.display_name),
            thumbnail_url: video.thumbnail_url.or(user.profile_image_url),
            scheduled_start_ms: None,
            registered_ms: epoch_ms(),
        };
        if !run_db(db, move |db| Ok(db.live_wait_insert(&entry)?)).await? {
            return Ok(LiveWaitAddOutcome::Duplicate);
        }
        emit_changed(event_sink, Some(&video_id));
        poller.wake_now();
        return Ok(LiveWaitAddOutcome::Added {
            scheduled_start_ms: None,
        });
    }

    if service_kind_for_media_id(&video_id) != Some(ServiceKind::YouTube) {
        return Err(WorkflowError::invalid_input(
            "Twitch VOD・クリップはライブ待機に対応していません（チャンネル URL または tw:live:<login> を指定してください）",
        ));
    }
    // 重複抑止は外部確認より先に判定する（確認不要なので通信を省く）
    let vid_check = video_id.clone();
    if run_db(db, move |db| Ok(db.live_wait_get(&vid_check)?.is_some())).await? {
        return Ok(LiveWaitAddOutcome::Duplicate);
    }
    let mut title = video.title.trim().to_string();
    let mut channel_id = video.channel_id.clone();
    let mut channel_title = video.channel_title.clone();
    let mut thumbnail_url = video.thumbnail_url.clone();

    let (status, maybe_meta) =
        resolve_live_wait_candidate(&video_id, title.is_empty(), ytapi, innertube).await?;
    let scheduled_ms = match classify_broadcast(&status) {
        WaitBroadcast::Upcoming { scheduled_ms } => scheduled_ms,
        WaitBroadcast::Live => return Ok(LiveWaitAddOutcome::Live),
        WaitBroadcast::Ended => return Ok(LiveWaitAddOutcome::Ended),
        WaitBroadcast::NotBroadcast => return Ok(LiveWaitAddOutcome::NotBroadcast),
    };
    if let Some(meta) = maybe_meta {
        title = meta.title;
        channel_id = channel_id.or(meta.channel_id);
        channel_title = channel_title.or(meta.channel_title);
        thumbnail_url = thumbnail_url.or(meta.thumbnail_url);
    }
    if title.is_empty() {
        title = video_id.clone();
    }
    let entry = LiveWait {
        video_id: video_id.clone(),
        title,
        channel_id,
        channel_title,
        thumbnail_url,
        scheduled_start_ms: scheduled_ms,
        registered_ms: epoch_ms(),
    };
    if !run_db(db, move |db| Ok(db.live_wait_insert(&entry)?)).await? {
        return Ok(LiveWaitAddOutcome::Duplicate);
    }
    emit_changed(event_sink, Some(&video_id));
    poller.wake_now();
    Ok(LiveWaitAddOutcome::Added {
        scheduled_start_ms: scheduled_ms,
    })
}

/// `live_wait_remove`（仕様決定 BT(2)）。待機の個別解除（冪等）。
pub async fn live_wait_remove(
    video_id: &str,
    db: &Db,
    event_sink: &dyn EventSink,
) -> Result<(), WorkflowError> {
    let id = parse_video_id(video_id)?;
    let id_db = id.clone();
    run_db(db, move |db| {
        db.live_wait_remove(&id_db)?;
        Ok(())
    })
    .await?;
    emit_changed(event_sink, Some(&id));
    Ok(())
}

/// `live_wait_list`（仕様決定 BT(2)(5)）。待機一覧の復元・表示用。
pub async fn live_wait_list(db: &Db) -> Result<Vec<LiveWait>, WorkflowError> {
    run_db(db, |db| Ok(db.live_wait_list()?)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// WFL-01: `resolve_live_wait_candidate` が YtApi を優先し、失敗時に InnerTube へフォールバックする。
    #[tokio::test]
    async fn wfl_01_resolve_live_wait_candidate_prefers_ytapi_and_falls_back() {
        let yt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let yt_addr = yt_listener.local_addr().unwrap();
        let yt_srv = tokio::spawn(async move {
            let mut count = 0usize;
            while let Ok((mut stream, _)) = yt_listener.accept().await {
                count += 1;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = if count == 1 {
                    let body = r#"{"items":[{"id":"lwCmd000001","snippet":{"title":"Upcoming From YtApi","channelId":"UClwcmd0000000000000001","channelTitle":"CH","liveBroadcastContent":"upcoming"},"liveStreamingDetails":{"scheduledStartTime":"2026-11-27T15:00:00Z"}}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string()
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let tube_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tube_addr = tube_listener.local_addr().unwrap();
        let tube_srv = tokio::spawn(async move {
            let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT_CLIENT_VERSION":"v","VISITOR_DATA":"d"});</script>"#;
            while let Ok((mut stream, _)) = tube_listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET ") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    )
                } else {
                    let body = r#"{"videoDetails":{"videoId":"lwCmd000001","title":"Fallback Title","isUpcoming":true},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":false,"scheduledStartTimestamp":"2026-11-27T16:00:00+00:00"}}}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let ytapi = YtApi::with_test_base_url(
            Some("AIzaSyLWCMD_KEY".to_string()),
            format!("http://{yt_addr}"),
        );
        let tube = InnerTube::with_test_urls(
            format!("http://{tube_addr}/watch"),
            format!("http://{tube_addr}/api"),
            Duration::from_secs(5),
        );

        let (st1, meta1) = resolve_live_wait_candidate("lwCmd000001", true, &ytapi, &tube)
            .await
            .unwrap();
        assert!(matches!(
            classify_broadcast(&st1),
            WaitBroadcast::Upcoming {
                scheduled_ms: Some(_)
            }
        ));
        assert_eq!(meta1.unwrap().title, "Upcoming From YtApi");

        let (st2, meta2) = resolve_live_wait_candidate("lwCmd000001", true, &ytapi, &tube)
            .await
            .unwrap();
        assert!(matches!(
            classify_broadcast(&st2),
            WaitBroadcast::Upcoming {
                scheduled_ms: Some(_)
            }
        ));
        assert_eq!(meta2.unwrap().title, "Fallback Title");

        yt_srv.abort();
        tube_srv.abort();
    }

    /// WFL-02: Twitch メディアは `live_wait_add` で YouTube 外部呼び出しを発火せず拒否する。
    #[tokio::test]
    async fn wfl_02_live_wait_add_rejects_twitch_without_network() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let db = Db::connect_in_memory().unwrap();
        let ytapi = Arc::new(YtApi::with_test_base_url(
            Some("dummy-api-key-for-unit-test".to_string()),
            format!("http://{addr}"),
        ));
        let tube = Arc::new(InnerTube::with_test_urls(
            format!("http://{addr}/watch"),
            format!("http://{addr}/api"),
            Duration::from_secs(2),
        ));
        let events = Arc::new(crate::ports::NoopEventSink);
        let poller = LiveWaitPoller::new_test(db.clone(), Arc::clone(&ytapi), Arc::clone(&tube));

        for input in [
            "tw:live:shroud",
            "tw:vod:123456789",
            "tw:clip:FunSlug-1",
            "https://www.twitch.tv/shroud",
        ] {
            let video = VideoRef {
                video_id: input.to_string(),
                title: "Twitch".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            };
            let err = live_wait_add(video, &db, &ytapi, &tube, &poller, events.as_ref())
                .await
                .unwrap_err();
            assert!(matches!(err, WorkflowError::InvalidInput(_)));
        }

        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    /// WFL-03: Twitch 認証済みセッションでは `live_wait_add_with_twitch` がオフライン枠を登録し、
    /// `LiveWaitPoller` の Helix 巡回で配信開始を検知して解除する（VOD・クリップは引き続き拒否）。
    #[tokio::test]
    async fn wfl_03_twitch_live_wait_add_and_poll_transition() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        use crate::twitch::auth::{
            now_utc_epoch_sec, TwitchAuthClient, TwitchEndpoints, SETTING_TWITCH_ACCESS_TOKEN,
            SETTING_TWITCH_CLIENT_ID, SETTING_TWITCH_REFRESH_TOKEN,
            SETTING_TWITCH_TOKEN_EXPIRES_AT, SETTING_TWITCH_USER_ID, SETTING_TWITCH_USER_LOGIN,
        };
        use crate::twitch::helix::TwitchHelixClient;
        use crate::twitch_session::TwitchHelixSession;

        let is_live = Arc::new(AtomicBool::new(false));
        let is_live_srv = Arc::clone(&is_live);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /users") {
                    serde_json::json!({
                        "data": [{
                            "id": "37402112",
                            "login": "shroud",
                            "display_name": "Shroud",
                            "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/shroud.png"
                        }]
                    })
                    .to_string()
                } else if is_live_srv.load(Ordering::SeqCst) {
                    serde_json::json!({
                        "data": [{
                            "id": "9001",
                            "user_id": "37402112",
                            "user_login": "shroud",
                            "user_name": "Shroud",
                            "type": "live",
                            "title": "Started!",
                            "started_at": "2026-12-27T01:00:00Z"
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
            }
        });

        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "lw03");
        let tok = format!("{}{}", "at_", "lw03");
        let rt = format!("{}{}", "rt_", "lw03");
        let exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (SETTING_TWITCH_USER_ID, "100"),
            (SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .unwrap();

        crate::util::http::ensure_rustls_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{addr}");
        let auth_client = TwitchAuthClient::with_endpoints(
            client.clone(),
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
        let helix_client = TwitchHelixClient::with_base_url_and_config(
            client,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let events = Arc::new(crate::ports::NoopEventSink);
        let session =
            TwitchHelixSession::new(db.clone(), auth_client, helix_client, events.clone());
        let ytapi = Arc::new(YtApi::with_test_base_url(
            None,
            "http://127.0.0.1:1".to_string(),
        ));
        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:1/watch".to_string(),
            "http://127.0.0.1:1/api".to_string(),
            Duration::from_secs(1),
        ));
        let poller = LiveWaitPoller::new_test(db.clone(), ytapi.clone(), tube.clone());
        poller.set_twitch_session(Arc::clone(&session));

        let outcome = live_wait_add_with_twitch(
            VideoRef {
                video_id: "https://www.twitch.tv/Shroud".to_string(),
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            },
            &db,
            &ytapi,
            &tube,
            &poller,
            events.as_ref(),
            Some(session.as_ref()),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            LiveWaitAddOutcome::Added {
                scheduled_start_ms: None
            }
        ));
        assert!(db.live_wait_get("tw:live:shroud").unwrap().is_some());

        // 配信開始後はポーラー巡回で解除される（通知モードで player 不要）
        db.setting_set("live_wait.action", "notify").unwrap();
        is_live.store(true, Ordering::SeqCst);
        poller.poll_due().await;
        assert!(db.live_wait_get("tw:live:shroud").unwrap().is_none());

        // 既に配信中なら Live を返す
        let outcome_live = live_wait_add_with_twitch(
            VideoRef {
                video_id: "tw:live:shroud".to_string(),
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            },
            &db,
            &ytapi,
            &tube,
            &poller,
            events.as_ref(),
            Some(session.as_ref()),
        )
        .await
        .unwrap();
        assert!(matches!(outcome_live, LiveWaitAddOutcome::Live));

        srv.abort();
    }

    /// WFL-04: Twitch ライブ待機登録後に配信者が `login` を変更しても、
    /// 保存済みの `tw:u:<broadcaster_id>` で照会して配信開始を検知・元キーを解除できる。
    #[tokio::test]
    async fn wfl_04_twitch_live_wait_detects_start_after_login_rename() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;

        use crate::twitch::auth::{
            now_utc_epoch_sec, TwitchAuthClient, TwitchEndpoints, SETTING_TWITCH_ACCESS_TOKEN,
            SETTING_TWITCH_CLIENT_ID, SETTING_TWITCH_REFRESH_TOKEN,
            SETTING_TWITCH_TOKEN_EXPIRES_AT, SETTING_TWITCH_USER_ID, SETTING_TWITCH_USER_LOGIN,
        };
        use crate::twitch::helix::TwitchHelixClient;
        use crate::twitch_session::TwitchHelixSession;

        let saw_user_id_query = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_bg = Arc::clone(&saw_user_id_query);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path.starts_with("/streams") {
                    if path.contains("user_id=37402112") {
                        saw_bg.store(true, Ordering::SeqCst);
                        serde_json::json!({
                            "data": [{
                                "id": "9002",
                                "user_id": "37402112",
                                "user_login": "newshroud",
                                "user_name": "NewShroud",
                                "type": "live",
                                "title": "Renamed live!",
                                "started_at": "2026-12-27T02:00:00Z"
                            }]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({ "data": [] }).to_string()
                    }
                } else {
                    serde_json::json!({ "data": [] }).to_string()
                };
                let wire = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(wire.as_bytes()).await;
            }
        });

        let db = Db::connect_in_memory().unwrap();
        let cid = format!("{}{}", "cid_", "lw04");
        let tok = format!("{}{}", "at_", "lw04");
        let rt = format!("{}{}", "rt_", "lw04");
        let exp = (now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (SETTING_TWITCH_CLIENT_ID, &cid),
            (SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (SETTING_TWITCH_USER_ID, "100"),
            (SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .unwrap();
        db.setting_set("live_wait.action", "notify").unwrap();
        db.live_wait_insert(&LiveWait {
            video_id: "tw:live:oldshroud".to_string(),
            title: "Shroud".to_string(),
            channel_id: Some("tw:u:37402112".to_string()),
            channel_title: Some("Shroud".to_string()),
            thumbnail_url: None,
            scheduled_start_ms: None,
            registered_ms: epoch_ms(),
        })
        .unwrap();

        crate::util::http::ensure_rustls_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{addr}");
        let auth_client = TwitchAuthClient::with_endpoints(
            client.clone(),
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
        let helix_client = TwitchHelixClient::with_base_url_and_config(
            client,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let events = Arc::new(crate::ports::NoopEventSink);
        let session = TwitchHelixSession::new(db.clone(), auth_client, helix_client, events);
        let ytapi = Arc::new(YtApi::with_test_base_url(
            None,
            "http://127.0.0.1:1".to_string(),
        ));
        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:1/watch".to_string(),
            "http://127.0.0.1:1/api".to_string(),
            Duration::from_secs(1),
        ));
        let poller = LiveWaitPoller::new_test(db.clone(), ytapi, tube);
        poller.set_twitch_session(session);

        poller.poll_due().await;
        assert!(saw_user_id_query.load(Ordering::SeqCst));
        assert!(db.live_wait_get("tw:live:oldshroud").unwrap().is_none());
        srv.abort();
    }
}
