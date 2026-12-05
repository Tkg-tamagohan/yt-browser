//! チャンネル購読・フィード系コマンド（設計書 §3.1）。

use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use tauri::{AppHandle, Emitter, State};

use crate::error::UiError;
use ytb_core::db::Db;
use ytb_core::feed::FeedPoller;
use ytb_core::innertube::InnerTube;
use ytb_core::model::{
    BackfillOutcome, Category, Channel, FeedFilter, FeedItem, FeedNewItems, PlayingChannel,
};
use ytb_core::workflow;
use ytb_core::yt::{self, YtDlpResolver};
use ytb_core::ytapi::YtApi;

#[cfg(test)]
use ytb_core::workflow::channel::ResolvedVideoChannel;

/// 動画のチャンネル情報を `ytb_core::workflow::channel` へ委譲するラッパ。
#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn resolve_video_channel(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
) -> ResolvedVideoChannel {
    workflow::channel::resolve_video_channel(video_id, db, ytapi, innertube, resolver).await
}

#[cfg(test)]
async fn resolve_video_channel_with_timeout(
    video_id: &str,
    db: &Db,
    ytapi: &YtApi,
    innertube: &InnerTube,
    resolver: &YtDlpResolver,
    fallback_timeout: Duration,
) -> ResolvedVideoChannel {
    workflow::channel::resolve_video_channel_with_timeout(
        video_id,
        db,
        ytapi,
        innertube,
        resolver,
        fallback_timeout,
    )
    .await
}

#[cfg(test)]
async fn resolve_channel_ref(
    r: ytb_core::model::ChannelRef,
    db: &Db,
    ytapi: &YtApi,
    resolver: &YtDlpResolver,
) -> Result<String, UiError> {
    workflow::channel::resolve_channel_ref(r, db, ytapi, resolver)
        .await
        .map_err(UiError::from)
}

/// `subscribe_channel`（設計書 §3.1）。UC ID・channel URL・@handle を受け取り、
/// RSS を 1 回取得して存在確認と初期一覧の投入を行う。取得したエントリは未読で積む
/// （登録直後に新着が一覧に現れるのが受け入れ条件）。
#[tauri::command]
pub async fn subscribe_channel(
    input: String,
    category_id: Option<i64>,
    db: State<'_, Db>,
    poller: State<'_, Arc<FeedPoller>>,
    ytapi: State<'_, Arc<YtApi>>,
    resolver: State<'_, YtDlpResolver>,
    app: AppHandle,
) -> Result<Channel, UiError> {
    let res = workflow::channel::subscribe_channel(
        &input,
        category_id,
        db.inner(),
        poller.inner(),
        ytapi.inner(),
        resolver.inner(),
    )
    .await?;
    if res.touched_count > 0
        && !crate::util::webview_suspend::suppress_emit_if_suspended(
            &app,
            crate::util::webview_suspend::DirtyDomain::Feed,
        )
    {
        let _ = app.emit(
            "feed://new_items",
            FeedNewItems {
                count: res.touched_count,
            },
        );
    }
    Ok(res.channel)
}

/// 再生中動画のチャンネル解決（FR-12、仕様決定 U・DY）。
#[tauri::command]
pub async fn playing_channel(
    video_id: String,
    db: State<'_, Db>,
    ytapi: State<'_, Arc<YtApi>>,
    innertube: State<'_, Arc<InnerTube>>,
    resolver: State<'_, YtDlpResolver>,
) -> Result<PlayingChannel, UiError> {
    workflow::channel::playing_channel(
        &video_id,
        db.inner(),
        ytapi.inner(),
        innertube.inner(),
        resolver.inner(),
    )
    .await
    .map_err(UiError::from)
}

/// `unsubscribe_channel`。購読解除し、そのチャンネルの未読を既読化する。
#[tauri::command]
pub async fn unsubscribe_channel(channel_id: String, db: State<'_, Db>) -> Result<(), UiError> {
    super::run_db(db.inner(), move |db| {
        db.channel_delete(&channel_id)?;
        Ok(())
    })
    .await
}

/// 購読チャンネル一覧。
#[tauri::command]
pub async fn list_channels(db: State<'_, Db>) -> Result<Vec<Channel>, UiError> {
    super::run_db(db.inner(), |db| Ok(db.channel_list()?)).await
}

/// チャンネルのカテゴリ割り当て（null で未分類に戻す）。
#[tauri::command]
pub async fn set_channel_category(
    channel_id: String,
    category_id: Option<i64>,
    db: State<'_, Db>,
) -> Result<(), UiError> {
    super::run_db(db.inner(), move |db| {
        db.channel_set_category(&channel_id, category_id)?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn list_categories(db: State<'_, Db>) -> Result<Vec<Category>, UiError> {
    super::run_db(db.inner(), |db| Ok(db.category_list()?)).await
}

#[tauri::command]
pub async fn create_category(name: String, db: State<'_, Db>) -> Result<Category, UiError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(UiError::invalid_input("カテゴリ名が空です"));
    }
    super::run_db(db.inner(), move |db| Ok(db.category_create(&name)?)).await
}

/// `category_reorder`（FR-63、仕様決定 CN）。カテゴリの並べ替え。
/// `category_ids` が現在のカテゴリ全件と同一集合でなければ変更しない
/// （`playlist_reorder_lists` と同じ検証規則）。
#[tauri::command]
pub async fn category_reorder(category_ids: Vec<i64>, db: State<'_, Db>) -> Result<(), UiError> {
    super::run_db(db.inner(), move |db| {
        db.category_reorder(&category_ids)?;
        Ok(())
    })
    .await
}

/// `list_feed`（設計書 §3.1）。NG フィルタの動画系 target もここで適用する（FR-9）。
#[tauri::command]
pub async fn list_feed(
    filter: FeedFilter,
    db: State<'_, Db>,
    ng: State<'_, Arc<ytb_core::filter::NgMatcher>>,
) -> Result<Vec<FeedItem>, UiError> {
    let db = db.inner().clone();
    let matcher = ng.get();
    // 最大 FEED_LIST_LIMIT 件の走査と NG 評価をメインスレッド外へ逃がす
    tokio::task::spawn_blocking(move || -> Result<Vec<FeedItem>, UiError> {
        // feed.show_shorts が off のとき「すべて」「video」選択は short を除く
        // （FR-23、仕様決定 AP）。kind で short を明示した選択は設定に関わらず表示する
        let show_shorts = ytb_core::feed::feed_show_shorts_enabled(
            db.setting_get(ytb_core::feed::SETTING_FEED_SHOW_SHORTS)?,
        ) || filter.kind.as_deref() == Some("short");
        // 述語適合が FEED_LIST_LIMIT 件に達するまで走査するため、
        // 先頭が NG で抜けても後続の適合行を拾える。
        // 説明文は遅延解決済みの行だけが持つ（FR-85、仕様決定 DJ）。
        // 未解決（NULL）の行は video_desc の評価対象にしない暫定解釈。
        Ok(
            db.feed_list_filtered(&filter, show_shorts, ytb_core::db::FEED_LIST_LIMIT, |i| {
                !matcher.is_video_ng(
                    &i.title,
                    i.channel_title.as_deref(),
                    Some(&i.channel_id),
                    i.description.as_deref(),
                )
            })?,
        )
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `mark_read`（設計書 §3.1）。`all: true` で一括既読、それ以外は `video_ids` を個別既読。
#[tauri::command]
pub async fn mark_read(
    video_ids: Option<Vec<String>>,
    all: Option<bool>,
    db: State<'_, Db>,
) -> Result<u64, UiError> {
    let db = db.inner().clone();
    // `all: true` の一括既読は複数行の書き込みになるためブロッキング側へ逃がす
    tokio::task::spawn_blocking(move || -> Result<u64, UiError> {
        if all == Some(true) {
            return Ok(db.videos_mark_all_read()?);
        }
        let ids = video_ids.unwrap_or_default();
        db.videos_mark_read(&ids)?;
        Ok(ids.len() as u64)
    })
    .await
    .map_err(|e| UiError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// 手動の即時更新。全チャンネル（または指定チャンネル）の次回予定を現在に戻し、
/// メタ遅延解決・ライブ状態再確認ワーカーも手動トリガーで起床させる（FR-96）。
#[tauri::command]
pub fn feed_refresh(
    channel_id: Option<String>,
    poller: State<'_, Arc<FeedPoller>>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<(), UiError> {
    poller.force_refresh(channel_id.as_deref());
    meta_resolver.wake_manual();
    Ok(())
}

/// バックフィルの 1 回あたりのタブ別取得件数（仕様決定 AN の暫定値）。
const BACKFILL_BATCH: u32 = 100;

/// バックフィルの取り込み対象タブ `(タブ名, videos.kind)` の一覧
/// （FR-21、仕様決定 AN。`/shorts` は FR-55・仕様決定 CF で追加）。
/// 並びは `channel_backfill_positions` の戻り値 `(videos, streams, shorts)`
/// と同じ順で、位置の更新はインデックスで対応付ける。
const BACKFILL_TABS: &[(&str, &str)] = &[
    ("videos", "video"),
    ("streams", "live"),
    ("shorts", "short"),
];

/// `feed_backfill`（FR-21・FR-55、仕様決定 AN・CF）。購読チャンネルの
/// `/videos`・`/streams`・`/shorts` タブを yt-dlp flat-playlist で遡り、
/// 各タブ 100 件ずつ既読・投入済みで積む。
/// 取得済み位置は `channels` のタブ別カラムに保持し、再呼び出しで続きを遡る。
/// 一部のタブの取得失敗は `errors` に乗せて他タブの結果を維持する。
#[tauri::command]
pub async fn feed_backfill(
    channel_id: String,
    db: State<'_, Db>,
    resolver: State<'_, YtDlpResolver>,
    poller: State<'_, Arc<FeedPoller>>,
    meta_resolver: State<'_, Arc<ytb_core::metaresolve::MetaResolver>>,
) -> Result<BackfillOutcome, UiError> {
    let channel_id = channel_id.trim().to_string();
    let cid_init = channel_id.clone();
    let (ch, (videos_pos, streams_pos, shorts_pos)) = super::run_db(db.inner(), move |db| {
        let ch = db
            .channel_get(&cid_init)?
            .ok_or_else(|| UiError::invalid_input("購読していないチャンネルです"))?;
        let positions = db.channel_backfill_positions(&cid_init)?;
        Ok((ch, positions))
    })
    .await?;
    let path = resolver.resolve(&db).await.ok_or(yt::YtError::NotFound)?;
    let mut positions = [videos_pos, streams_pos, shorts_pos];
    // 取得中と失敗は feed://status で通知する（仕様決定 AN。
    // トーストはフロント側の feed://status 購読と BackfillOutcome 応答が担う）
    poller.emit_status(
        Some(&channel_id),
        "info",
        format!("{} の過去動画を取得しています", ch.title),
    );
    let mut inserted = 0usize;
    let mut errors = Vec::new();
    for (i, (tab, kind)) in BACKFILL_TABS.iter().enumerate() {
        let pos = positions[i];
        // 位置は DB の i64。実際に u32 を超える蓄積はないが丸めで安全側に倒す
        let start = (pos + 1).min(u32::MAX as i64) as u32;
        let end = (pos + BACKFILL_BATCH as i64).min(u32::MAX as i64) as u32;
        let po_token = super::run_db(db.inner(), |db| Ok(yt::po_token_setting(db))).await?;
        match yt::channel_tab_entries(&path, &channel_id, tab, start, end, po_token.as_deref())
            .await
        {
            Ok(entries) => {
                let fetched = entries.len() as i64;
                let cid_tab = channel_id.clone();
                let ch_title = ch.title.clone();
                let kind_str = *kind;
                let ingested = super::run_db(db.inner(), move |db| {
                    let items: Vec<ytb_core::db::NewVideo> = entries
                        .iter()
                        .map(|(id, title, thumb)| ytb_core::db::NewVideo {
                            video_id: id,
                            channel_id: &cid_tab,
                            channel_title: &ch_title,
                            title,
                            thumbnail_url: thumb.as_deref(),
                            published_at: None,
                            kind: kind_str,
                        })
                        .collect();
                    Ok(db.feed_backfill_ingest(&cid_tab, &items)?)
                })
                .await?;
                if let Some(n) = ingested {
                    inserted += n;
                }
                positions[i] = pos + fetched;
            }
            Err(e) => {
                let msg = format!("{tab} タブ: {e}");
                poller.emit_status(Some(&channel_id), "warn", msg.clone());
                errors.push(msg);
            }
        }
    }
    let cid_pos = channel_id.clone();
    super::run_db(db.inner(), move |db| {
        db.channel_set_backfill_positions(&cid_pos, positions[0], positions[1], positions[2])?;
        Ok(())
    })
    .await?;
    if inserted > 0 {
        meta_resolver.wake_now();
    }
    Ok(BackfillOutcome {
        inserted,
        videos_pos: positions[0],
        streams_pos: positions[1],
        shorts_pos: positions[2],
        errors,
    })
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
