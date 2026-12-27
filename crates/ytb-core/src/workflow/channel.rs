//! チャンネル解決・購読登録・履歴チャンネル補完の共通ワークフロー。

use std::time::Duration;

use crate::db::{Db, NewVideo, SubscribeArgs};
use crate::feed::{self, FeedError, FeedPoller};
use crate::innertube::InnerTube;
use crate::model::{
    is_channel_id, parse_channel_ref, parse_twitch_channel_ref, service_kind_for_media_id, Channel,
    ChannelRef, PlayingChannel, ServiceKind, TwitchChannelRef,
};
use crate::twitch_session::TwitchHelixSession;
use crate::yt::{self, YtDlpResolver};
use crate::ytapi::{QuotaBucket, YtApi, YtApiError};

use super::{parse_video_id, run_db, WorkflowError};

/// `yt::video_channel_ref` フォールバックのタイムアウト上限（仕様決定 DY）。
pub const VIDEO_CHANNEL_FALLBACK_TIMEOUT: Duration = Duration::from_secs(15);

/// 外部メタ（YtApi / InnerTube / yt-dlp）による動画チャンネル解決の結果（仕様決定 DY・U）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedVideoChannel {
    /// `subscribe_channel` へ渡せる入力（`UC...` または `@handle` 等の `parse_channel_ref` 受理形）。
    pub input: Option<String>,
    /// 正規 `UC...` 形式のチャンネル ID（`watch_history.channel_id` 保存用）。
    pub channel_id: Option<String>,
    pub channel_title: Option<String>,
    pub title: Option<String>,
}

/// 動画のチャンネル情報を `YtApi::videos_list` → `InnerTube::video_meta` →
/// 失敗時 15 秒タイムアウト付き `yt::video_channel_ref` の順で解決する。
pub async fn resolve_video_channel(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
) -> ResolvedVideoChannel {
    resolve_video_channel_with_timeout(
        video_id,
        db,
        ytapi,
        innertube,
        resolver,
        VIDEO_CHANNEL_FALLBACK_TIMEOUT,
    )
    .await
}

/// フォールバックタイムアウトを明示指定できる `resolve_video_channel`（テスト・本体共用）。
pub async fn resolve_video_channel_with_timeout(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
    fallback_timeout: Duration,
) -> ResolvedVideoChannel {
    if service_kind_for_media_id(video_id) != Some(ServiceKind::YouTube) {
        return ResolvedVideoChannel::default();
    }
    let mut channel_title: Option<String> = None;
    let mut title: Option<String> = None;
    if ytapi.can_use(QuotaBucket::Shared) {
        match ytapi.videos_list(&[video_id]).await {
            Ok(mut map) => {
                if let Some(item) = map.remove(video_id) {
                    channel_title = item
                        .video_ref
                        .channel_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let t = item.video_ref.title.trim();
                    if !t.is_empty() {
                        title = Some(t.to_string());
                    }
                    if let Some(cid) = item
                        .video_ref
                        .channel_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| is_channel_id(s))
                        .map(str::to_string)
                    {
                        return ResolvedVideoChannel {
                            input: Some(cid.clone()),
                            channel_id: Some(cid),
                            channel_title,
                            title,
                        };
                    }
                }
            }
            Err(e) => {
                let _ = e.should_fallback();
                tracing::debug!(video_id, error = %e, "YtApi videos.list によるチャンネル解決に失敗");
            }
        }
    }
    match innertube.video_meta(video_id).await {
        Ok(Some(v)) => {
            if channel_title.is_none() {
                channel_title = v
                    .channel_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if title.is_none() {
                let t = v.title.trim();
                if !t.is_empty() {
                    title = Some(t.to_string());
                }
            }
            if let Some(cid) = v
                .channel_id
                .as_deref()
                .map(str::trim)
                .filter(|s| is_channel_id(s))
                .map(str::to_string)
            {
                return ResolvedVideoChannel {
                    input: Some(cid.clone()),
                    channel_id: Some(cid),
                    channel_title,
                    title,
                };
            }
        }
        Ok(None) => {}
        Err(e) => {
            tracing::debug!(video_id, error = %e, "InnerTube video_meta によるチャンネル解決に失敗");
        }
    }
    let mut input: Option<String> = None;
    let mut channel_id: Option<String> = None;
    if let Some(path) = resolver.resolve(db).await {
        let po_token = run_db(db, |db| Ok(yt::po_token_setting(db)))
            .await
            .ok()
            .flatten();
        let js_runtime = resolver.js_runtime_deno(db).await;
        match tokio::time::timeout(
            fallback_timeout,
            yt::video_channel_ref(&path, video_id, po_token.as_deref(), js_runtime.as_deref()),
        )
        .await
        {
            Ok(Ok(info)) => {
                channel_id = info
                    .candidates
                    .iter()
                    .find_map(|c| match parse_channel_ref(c) {
                        Some(ChannelRef::Id(cid)) => Some(cid),
                        _ => None,
                    });
                input = channel_id.clone().or_else(|| {
                    info.candidates
                        .into_iter()
                        .find(|c| parse_channel_ref(c).is_some())
                });
                if channel_title.is_none() {
                    channel_title = info.channel_title;
                }
                if title.is_none() {
                    title = info.title;
                }
            }
            Ok(Err(e)) => {
                tracing::debug!(video_id, error = %e, "yt-dlp video_channel_ref によるチャンネル解決に失敗");
            }
            Err(_) => {
                tracing::warn!(
                    video_id,
                    timeout_ms = fallback_timeout.as_millis() as u64,
                    "yt-dlp video_channel_ref がタイムアウトしました"
                );
            }
        }
    }
    ResolvedVideoChannel {
        input,
        channel_id,
        channel_title,
        title,
    }
}

/// `ChannelRef`（UC ID または `@handle`）を正規 `UC...` チャンネル ID へ解決する。
pub async fn resolve_channel_ref(
    r: ChannelRef,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
) -> Result<String, WorkflowError> {
    match r {
        ChannelRef::Id(id) => Ok(id),
        ChannelRef::Handle(h) => {
            match ytapi.resolve_channel_handle(&h).await {
                Ok(Some(id)) => return Ok(id),
                Ok(None) | Err(YtApiError::NotFound) => {
                    return Err(FeedError::NotFound.into());
                }
                Err(e) => {
                    let _ = e.should_fallback();
                    tracing::debug!(
                        handle = %h,
                        error = %e,
                        "YtApi channels.list によるハンドル解決に失敗したため yt-dlp へフォールバック"
                    );
                }
            }
            let path = resolver.resolve(db).await.ok_or(yt::YtError::NotFound)?;
            let url = url::Url::parse(&format!("https://www.youtube.com/@{h}"))
                .map_err(|_| WorkflowError::invalid_input("ハンドルの形式が不正です"))?;
            let po_token = run_db(db, |db| Ok(yt::po_token_setting(db))).await?;
            let js_runtime = resolver.js_runtime_deno(db).await;
            Ok(yt::channel_id(
                &path,
                url.as_str(),
                po_token.as_deref(),
                js_runtime.as_deref(),
            )
            .await?)
        }
    }
}

/// `subscribe_channel` の戻り値（作成したチャンネルと新着/未読変化件数）。
pub struct SubscribeResult {
    pub channel: Channel,
    pub touched_count: usize,
}

/// チャンネル購読と初回 RSS / Helix 投入の共通ワークフロー（Twitch 未注入時の互換ラッパ）。
pub async fn subscribe_channel(
    input: &str,
    category_id: Option<i64>,
    db: &Db,
    poller: &FeedPoller,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
) -> Result<SubscribeResult, WorkflowError> {
    subscribe_channel_with_twitch(input, category_id, db, poller, ytapi, resolver, None).await
}

/// チャンネル購読と初回 RSS / Twitch Helix 投入の共通ワークフロー。
/// `feed://new_items` イベントの発行要否は呼び出し側（Tauri サスペンド抑止 / GPUI EventSink）へ委ねる。
#[allow(clippy::too_many_arguments)]
pub async fn subscribe_channel_with_twitch(
    input: &str,
    category_id: Option<i64>,
    db: &Db,
    poller: &FeedPoller,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
    twitch: Option<&TwitchHelixSession>,
) -> Result<SubscribeResult, WorkflowError> {
    let input = input.trim().to_string();
    if let Some(tw_ref) = parse_twitch_channel_ref(&input) {
        return subscribe_twitch_channel(tw_ref, category_id, db, poller, twitch).await;
    }
    let r = parse_channel_ref(&input).ok_or_else(|| {
        WorkflowError::invalid_input(
            "チャンネル ID（UC...）、@handle、YouTube / Twitch チャンネル URL を入力してください",
        )
    })?;
    let channel_id = resolve_channel_ref(r, db, ytapi, resolver).await?;
    match feed::fetch_feed(&poller.client, &channel_id, None, None).await? {
        feed::FetchOutcome::Parsed {
            feed,
            etag,
            last_modified,
        } => {
            let (out, channel) = run_db(db, move |db| {
                let items: Vec<NewVideo> = feed
                    .entries
                    .iter()
                    .map(|e| NewVideo {
                        video_id: &e.video_id,
                        channel_id: &feed.channel_id,
                        channel_title: &feed.channel_title,
                        title: &e.title,
                        thumbnail_url: e.thumbnail_url.as_deref(),
                        published_at: e.published_at.as_deref(),
                        kind: "video",
                    })
                    .collect();
                let out = db.feed_subscribe(&SubscribeArgs {
                    channel_id: &feed.channel_id,
                    title: &feed.channel_title,
                    thumbnail_url: None,
                    category_id,
                    entries: &items,
                    etag: etag.as_deref(),
                    last_modified: last_modified.as_deref(),
                })?;
                let channel = db
                    .channel_get(&feed.channel_id)?
                    .ok_or_else(|| WorkflowError::internal("購読登録直後のチャンネル取得に失敗"))?;
                Ok((out, channel))
            })
            .await?;
            let touched_count = if out.touched() {
                out.inserted + out.unread_changed
            } else {
                0
            };
            poller.spawn_kind_detection(out.new_video_ids);
            poller.apply_auto_read();
            poller.wake_now();
            Ok(SubscribeResult {
                channel,
                touched_count,
            })
        }
        feed::FetchOutcome::NotModified => {
            Err(WorkflowError::internal("初回取得が NotModified を返した"))
        }
    }
}

async fn subscribe_twitch_channel(
    tw_ref: TwitchChannelRef,
    category_id: Option<i64>,
    db: &Db,
    poller: &FeedPoller,
    twitch: Option<&TwitchHelixSession>,
) -> Result<SubscribeResult, WorkflowError> {
    let session = twitch.ok_or_else(|| {
        WorkflowError::invalid_input(
            "Twitch チャンネルの購読には、設定画面の「外部サービス連携（Twitch）」からアカウントを接続してください",
        )
    })?;
    let users = session
        .call_with_refresh(|helix, auth| {
            let r = tw_ref.clone();
            async move {
                match r {
                    TwitchChannelRef::UserId(id) => helix.get_users_by_ids(&auth, &[&id]).await,
                    TwitchChannelRef::Login(login) => {
                        helix.get_users_by_logins(&auth, &[&login]).await
                    }
                }
            }
        })
        .await?;
    let user = users.into_iter().next().ok_or(FeedError::NotFound)?;
    let channel_key = user.channel_key().to_string();
    let user_id = user.id.clone();

    let streams = session
        .call_with_refresh(|helix, auth| {
            let uid = user_id.clone();
            async move { helix.get_streams_by_user_ids(&auth, &[&uid]).await }
        })
        .await
        .ok();
    let streams_ok = streams.is_some();
    let videos_res = session
        .call_with_refresh(|helix, auth| {
            let uid = user_id.clone();
            async move { helix.get_archive_videos(&auth, &uid, 20).await }
        })
        .await;
    let videos_ok = videos_res.is_ok();
    let videos = videos_res.unwrap_or_default();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let ch_key_db = channel_key.clone();
    let (touched_count, channel) = run_db(db, move |db| {
        struct OwnedVod {
            video_id: String,
            channel_id: String,
            channel_title: String,
            title: String,
            thumbnail_url: Option<String>,
            published_at: Option<String>,
        }
        struct OwnedLive {
            video_id: String,
            channel_id: String,
            channel_title: String,
            title: String,
            thumbnail_url: Option<String>,
            published_at: Option<String>,
            broadcast_start_ms: Option<i64>,
        }
        let owned_vods: Vec<OwnedVod> = videos
            .into_iter()
            .map(|v| {
                let video_id = v.media_id().to_string();
                let channel_id = v.channel_key().to_string();
                let channel_title = if v.user_name.is_empty() {
                    user.display_name.clone()
                } else {
                    v.user_name
                };
                let title = if v.title.is_empty() { v.id } else { v.title };
                let published_at = v.published_at.or(v.created_at);
                OwnedVod {
                    video_id,
                    channel_id,
                    channel_title,
                    title,
                    thumbnail_url: v.thumbnail_url,
                    published_at,
                }
            })
            .collect();
        let vod_entries: Vec<NewVideo<'_>> = owned_vods
            .iter()
            .map(|v| NewVideo {
                video_id: &v.video_id,
                channel_id: &v.channel_id,
                channel_title: &v.channel_title,
                title: &v.title,
                thumbnail_url: v.thumbnail_url.as_deref(),
                published_at: v.published_at.as_deref(),
                kind: "video",
            })
            .collect();
        let out = db.feed_subscribe_with_handle(
            &SubscribeArgs {
                channel_id: &ch_key_db,
                title: &user.display_name,
                thumbnail_url: user.profile_image_url.as_deref(),
                category_id,
                entries: &vod_entries,
                etag: None,
                last_modified: None,
            },
            Some(&user.login),
        )?;
        let sync_inserted = if let Some(streams) = streams {
            let owned_live: Vec<OwnedLive> = streams
                .into_iter()
                .filter(|s| s.is_live())
                .map(|s| {
                    let video_id = s.media_id().to_string();
                    let channel_id = s.channel_key().to_string();
                    let title = if s.title.is_empty() {
                        user.display_name.clone()
                    } else {
                        s.title
                    };
                    OwnedLive {
                        video_id,
                        channel_id,
                        channel_title: s.user_name,
                        title,
                        thumbnail_url: s.thumbnail_url,
                        published_at: s.started_at,
                        broadcast_start_ms: s.started_at_ms,
                    }
                })
                .collect();
            let live_entries: Vec<crate::db::TwitchLiveEntry<'_>> = owned_live
                .iter()
                .map(|e| crate::db::TwitchLiveEntry {
                    video_id: &e.video_id,
                    channel_id: &e.channel_id,
                    channel_title: &e.channel_title,
                    title: &e.title,
                    thumbnail_url: e.thumbnail_url.as_deref(),
                    published_at: e.published_at.as_deref(),
                    broadcast_start_ms: e.broadcast_start_ms,
                })
                .collect();
            let sync_out =
                db.twitch_sync_streams(std::slice::from_ref(&ch_key_db), &live_entries, now_ms)?;
            sync_out.inserted + sync_out.state_changed
        } else {
            0
        };
        let channel = db
            .channel_get(&ch_key_db)?
            .ok_or_else(|| WorkflowError::internal("購読登録直後の Twitch チャンネル取得に失敗"))?;
        Ok((out.inserted + out.unread_changed + sync_inserted, channel))
    })
    .await?;

    if videos_ok {
        poller.mark_twitch_vod_polled(&channel_key);
    }
    if !streams_ok || !videos_ok {
        poller.wake_twitch_now();
    }
    Ok(SubscribeResult {
        channel,
        touched_count,
    })
}

/// 再生中動画のチャンネル解決（FR-12、仕様決定 U・DY）。
pub async fn playing_channel(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
) -> Result<PlayingChannel, WorkflowError> {
    let id = parse_video_id(video_id)?;
    let id_lookup = id.clone();
    let (mut input, mut title, history_exists) = run_db(db, move |db| {
        let (mut input, raw_title) = db.video_channel(&id_lookup)?;
        let mut title = raw_title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut history_exists = false;
        if input.is_none() {
            if let Some(h) = db.history_get(&id_lookup)? {
                history_exists = true;
                input = h
                    .channel_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if title.is_none() {
                    title = h
                        .channel_title
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                }
            }
        }
        Ok((input, title, history_exists))
    })
    .await?;

    let is_youtube = service_kind_for_media_id(&id) == Some(ServiceKind::YouTube);
    if input.is_none() && is_youtube {
        let resolved = resolve_video_channel(&id, db, ytapi, innertube, resolver).await;
        input = resolved.input;
        if title.is_none() {
            title = resolved.channel_title.clone();
        }
        if resolved.channel_id.is_some() || resolved.channel_title.is_some() {
            let id_update = id.clone();
            let cid = resolved.channel_id;
            let ctitle = resolved.channel_title;
            let vtitle = resolved.title;
            run_db(db, move |db| {
                if history_exists || db.history_get(&id_update)?.is_some() {
                    let _ = db.history_set_channel(
                        &id_update,
                        cid.as_deref(),
                        ctitle.as_deref(),
                        vtitle.as_deref(),
                    );
                }
                Ok(())
            })
            .await?;
        }
    }

    if !is_youtube {
        return Ok(PlayingChannel {
            input: None,
            title,
            subscribed: false,
        });
    }

    let cid_opt = input
        .as_deref()
        .and_then(parse_channel_ref)
        .and_then(|r| match r {
            ChannelRef::Id(cid) => Some(cid),
            _ => None,
        });
    let subscribed = match cid_opt {
        Some(cid) => {
            run_db(db, move |db| {
                Ok(db.channel_get(&cid).map(|c| c.is_some()).unwrap_or(false))
            })
            .await?
        }
        None => false,
    };
    Ok(PlayingChannel {
        input,
        title,
        subscribed,
    })
}

/// 再生開始フック（`mpv::VideoStartHook`）用の履歴チャンネル自動補完処理（仕様決定 DY）。
/// `is_history_suppressed` を尊重し、履歴に `channel_id` が未設定のときのみ外部解決して書き戻す。
pub async fn backfill_history_channel_if_missing(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
) {
    if service_kind_for_media_id(video_id) != Some(ServiceKind::YouTube) {
        return;
    }
    let vid = video_id.to_string();
    let check_vid = vid.clone();
    let should_skip = match run_db(db, move |db| {
        if db.is_history_suppressed(&check_vid) {
            return Ok(true);
        }
        let has_channel = db
            .history_get(&check_vid)?
            .and_then(|h| h.channel_id)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        Ok(has_channel)
    })
    .await
    {
        Ok(skip) => skip,
        Err(e) => {
            tracing::warn!(video_id = %vid, error = %e, "履歴チャンネル確認に失敗");
            return;
        }
    };
    if should_skip {
        return;
    }
    let resolved = resolve_video_channel(&vid, db, ytapi, innertube, resolver).await;
    if resolved.channel_id.is_some() || resolved.channel_title.is_some() {
        let write_vid = vid.clone();
        let cid = resolved.channel_id;
        let ctitle = resolved.channel_title;
        let vtitle = resolved.title;
        if let Err(e) = run_db(db, move |db| {
            db.history_set_channel(
                &write_vid,
                cid.as_deref(),
                ctitle.as_deref(),
                vtitle.as_deref(),
            )?;
            Ok(())
        })
        .await
        {
            tracing::warn!(video_id = %vid, error = %e, "履歴チャンネルの書き戻しに失敗");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn twitch_media_skips_youtube_channel_resolution_and_backfill() {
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
        let ytapi = YtApi::with_test_base_url(
            Some("dummy-api-key-for-unit-test".to_string()),
            format!("http://{addr}"),
        );
        assert!(ytapi.can_use(QuotaBucket::Shared));
        let tube = InnerTube::with_test_urls(
            format!("http://{addr}/watch"),
            format!("http://{addr}/api"),
            Duration::from_secs(2),
        );
        let resolver = YtDlpResolver::new(None);

        for tw_id in ["tw:live:shroud", "tw:vod:123456789", "tw:clip:FunSlug-1"] {
            db.history_upsert(tw_id).unwrap();

            let resolved = resolve_video_channel_with_timeout(
                tw_id,
                &db,
                &ytapi,
                &tube,
                &resolver,
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(resolved, ResolvedVideoChannel::default());

            let ch = playing_channel(tw_id, &db, &ytapi, &tube, &resolver)
                .await
                .unwrap();
            assert_eq!(ch.input, None);
            assert_eq!(ch.title, None);
            assert!(!ch.subscribed);

            backfill_history_channel_if_missing(tw_id, &db, &ytapi, &tube, &resolver).await;
        }

        // DB に Twitch チャンネル情報が既にあっても購読ボタン用 input は返さない。
        db.history_set_channel(
            "tw:vod:123456789",
            Some("tw:u:37402112"),
            Some("shroud"),
            None,
        )
        .unwrap();
        let ch = playing_channel("tw:vod:123456789", &db, &ytapi, &tube, &resolver)
            .await
            .unwrap();
        assert_eq!(ch.input, None);
        assert_eq!(ch.title.as_deref(), Some("shroud"));
        assert!(!ch.subscribed);

        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    /// WFCH-01: Twitch 購読は未接続時に OAuth 案内エラーを返し、認証済み時は
    /// `/users`・`/streams`・`/videos` を登録して直後の `/videos` 重複取得を抑止し、再ライブ遷移も件数へ含める。
    #[tokio::test]
    async fn wfch_01_subscribe_twitch_channel_requires_auth_and_registers_channel_and_vods() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let db = Db::connect_in_memory().unwrap();
        let poller = FeedPoller::new_test(db.clone());
        let ytapi = YtApi::with_test_base_url(None, "http://127.0.0.1:1".to_string());
        let resolver = YtDlpResolver::new(None);

        // 1. セッション未注入はエラー
        let err_none = subscribe_channel_with_twitch(
            "https://www.twitch.tv/shroud",
            None,
            &db,
            &poller,
            &ytapi,
            &resolver,
            None,
        )
        .await
        .err()
        .expect("must reject unauthenticated");
        assert!(err_none.to_string().contains("Twitch"));
        assert!(db.channel_list().unwrap().is_empty());

        // 2. モック Helix + 認証済みセッション
        let vod_hits = Arc::new(AtomicUsize::new(0));
        let vod_hits_bg = Arc::clone(&vod_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let vh = Arc::clone(&vod_hits_bg);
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
                    let body = if path.starts_with("/users") {
                        serde_json::json!({
                            "data": [{
                                "id": "37402112",
                                "login": "shroud",
                                "display_name": "Shroud",
                                "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/shroud.png"
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/streams") {
                        serde_json::json!({
                            "data": [{
                                "id": "9001",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "type": "live",
                                "title": "On Air",
                                "started_at": "2026-12-27T01:00:00Z",
                                "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-{width}x{height}.jpg"
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/videos") {
                        vh.fetch_add(1, Ordering::SeqCst);
                        serde_json::json!({
                            "data": [{
                                "id": "888001",
                                "user_id": "37402112",
                                "user_login": "shroud",
                                "user_name": "Shroud",
                                "title": "Yesterday VOD",
                                "published_at": "2026-12-26T20:00:00Z",
                                "type": "archive",
                                "thumbnail_url": "https://static-cdn.jtvnw.net/cf_vods/a-%{width}x%{height}.jpg"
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
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let auth_client = crate::twitch::auth::TwitchAuthClient::with_endpoints(
            client.clone(),
            crate::twitch::auth::TwitchEndpoints {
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
        let helix_client = crate::twitch::helix::TwitchHelixClient::with_base_url_and_config(
            client,
            base,
            Duration::from_secs(3),
            3,
            Duration::from_secs(30),
        );
        let session = TwitchHelixSession::new(
            db.clone(),
            auth_client,
            helix_client,
            Arc::new(crate::ports::NoopEventSink),
        );
        poller.set_twitch_session(Arc::clone(&session));

        // セッション注入済みでも DB 未接続なら NotConnected エラー
        let err_unauth = subscribe_channel_with_twitch(
            "tw:l:shroud",
            None,
            &db,
            &poller,
            &ytapi,
            &resolver,
            Some(session.as_ref()),
        )
        .await
        .err()
        .expect("must reject NotConnected");
        assert!(matches!(
            err_unauth,
            WorkflowError::TwitchSession(crate::twitch_session::TwitchSessionError::NotConnected)
        ));

        let cid = format!("{}{}", "cid_", "wfch01");
        let tok = format!("{}{}", "at_", "wfch01");
        let rt = format!("{}{}", "rt_", "wfch01");
        let exp = (crate::twitch::auth::now_utc_epoch_sec() + 3600).to_string();
        db.settings_set_batch(&[
            (crate::twitch::auth::SETTING_TWITCH_CLIENT_ID, &cid),
            (crate::twitch::auth::SETTING_TWITCH_ACCESS_TOKEN, &tok),
            (crate::twitch::auth::SETTING_TWITCH_REFRESH_TOKEN, &rt),
            (crate::twitch::auth::SETTING_TWITCH_TOKEN_EXPIRES_AT, &exp),
            (crate::twitch::auth::SETTING_TWITCH_USER_ID, "100"),
            (crate::twitch::auth::SETTING_TWITCH_USER_LOGIN, "viewer"),
        ])
        .unwrap();

        let sub = subscribe_channel_with_twitch(
            "https://www.twitch.tv/Shroud",
            None,
            &db,
            &poller,
            &ytapi,
            &resolver,
            Some(session.as_ref()),
        )
        .await
        .expect("subscribe succeeds");
        assert_eq!(sub.channel.channel_id, "tw:u:37402112");
        assert_eq!(sub.channel.service, "twitch");
        assert_eq!(sub.channel.handle.as_deref(), Some("shroud"));
        assert_eq!(sub.touched_count, 2); // VOD 1 + live 1
        assert_eq!(vod_hits.load(Ordering::SeqCst), 1);

        // 直後のポーリングでは /videos を重複取得しない
        poller.poll_twitch_due().await;
        assert_eq!(vod_hits.load(Ordering::SeqCst), 1);

        // ended -> 再購読で live に戻る場合は state_changed も touched_count へ計上する
        db.twitch_sync_streams(&["tw:u:37402112".to_string()], &[], 1_766_797_999_000)
            .unwrap();
        let resub = subscribe_channel_with_twitch(
            "tw:u:37402112",
            None,
            &db,
            &poller,
            &ytapi,
            &resolver,
            Some(session.as_ref()),
        )
        .await
        .expect("resubscribe succeeds");
        assert!(
            resub.touched_count >= 1,
            "expected state_changed counted in touched_count"
        );
        srv.abort();
    }

    /// WFCH-02: 非 YouTube / 不正 ID では `SETTING_YTDLP_PATH` に設定したダミースクリプトが
    /// 起動しないことをマーカーファイル非生成で実証する（YouTube ID 側では同スクリプトが起動することも確認）。
    #[tokio::test]
    async fn wfch_02_resolve_video_channel_does_not_spawn_ytdlp_for_non_youtube() {
        struct TempFile(std::path::PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let marker_path = std::env::temp_dir().join(format!("ytb_wfch02_marker_{pid}_{nonce}.txt"));
        let _ = std::fs::remove_file(&marker_path);
        let _marker_guard = TempFile(marker_path.clone());

        #[cfg(windows)]
        let script_path = std::env::temp_dir().join(format!("ytb_wfch02_ytdlp_{pid}_{nonce}.cmd"));
        #[cfg(not(windows))]
        let script_path = std::env::temp_dir().join(format!("ytb_wfch02_ytdlp_{pid}_{nonce}.sh"));

        #[cfg(windows)]
        {
            let body = format!(
                "@echo off\r\necho ran>\"{}\"\r\nexit /b 1\r\n",
                marker_path.display()
            );
            std::fs::write(&script_path, body).unwrap();
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let body = format!(
                "#!/bin/sh\necho ran > \"{}\"\nexit 1\n",
                marker_path.display()
            );
            std::fs::write(&script_path, body).unwrap();
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _script_guard = TempFile(script_path.clone());

        let db = Db::connect_in_memory().unwrap();
        db.setting_set(crate::yt::SETTING_YTDLP_PATH, script_path.to_str().unwrap())
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        });
        let ytapi = YtApi::with_test_base_url(None, format!("http://{addr}"));
        let tube = InnerTube::with_test_urls(
            format!("http://{addr}/watch"),
            format!("http://{addr}/api"),
            Duration::from_secs(2),
        );
        let resolver = YtDlpResolver::new(None);

        for id in [
            "tw:live:shroud",
            "tw:vod:123456789",
            "tw:clip:FunSlug-1",
            "invalid",
        ] {
            let resolved = resolve_video_channel_with_timeout(
                id,
                &db,
                &ytapi,
                &tube,
                &resolver,
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(resolved, ResolvedVideoChannel::default(), "{id}");
            assert!(
                !marker_path.exists(),
                "yt-dlp must not be spawned for non-YouTube id: {id}"
            );
        }

        // 対照確認: YouTube ID では InnerTube 失敗時に同スクリプトが実際に起動すること
        let _ = resolve_video_channel_with_timeout(
            "dQw4w9WgXcQ",
            &db,
            &ytapi,
            &tube,
            &resolver,
            Duration::from_secs(2),
        )
        .await;
        assert!(
            marker_path.exists(),
            "control check: fake yt-dlp script should have been spawned for YouTube ID"
        );
        srv.abort();
    }
}
