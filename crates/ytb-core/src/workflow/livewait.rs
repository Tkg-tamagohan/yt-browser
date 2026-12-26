//! ライブ配信待機の共通ワークフロー（FR-44、仕様決定 BT）。

use crate::db::Db;
use crate::innertube::InnerTube;
use crate::livewait::{classify_broadcast, emit_changed, epoch_ms, LiveWaitPoller, WaitBroadcast};
use crate::model::{
    service_kind_for_media_id, BroadcastStatus, LiveWait, LiveWaitAddOutcome, ServiceKind, VideoRef,
};
use crate::ports::EventSink;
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

/// `live_wait_add`（仕様決定 BT(1)・ED）。
/// 登録前に放送状態を確認し、開始前（ロビー）のものだけを `Added` として登録する。
pub async fn live_wait_add(
    video: VideoRef,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    poller: &LiveWaitPoller,
    event_sink: &dyn EventSink,
) -> Result<LiveWaitAddOutcome, WorkflowError> {
    let video_id = parse_video_id(&video.video_id)?;
    if service_kind_for_media_id(&video_id) != Some(ServiceKind::YouTube) {
        return Err(WorkflowError::invalid_input(
            "YouTube 以外のライブ待機は未対応です",
        ));
    }
    let too_long =
        |s: &Option<String>| s.as_deref().unwrap_or("").chars().count() > MAX_WAIT_TEXT_LEN;
    if video.title.chars().count() > MAX_WAIT_TEXT_LEN
        || too_long(&video.channel_id)
        || too_long(&video.channel_title)
        || too_long(&video.thumbnail_url)
    {
        return Err(WorkflowError::invalid_input("待機項目の文字列が長すぎます"));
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
}
