//! YouTube Data API v3 応答 JSON の寛容型付きパース・エラー整形・LA 日付境界計算。

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::{YtApiError, YtPlaylistItem, YtVideoItem};
use crate::model::{is_channel_id, is_video_id, BroadcastStatus, MetaSnapshot, VideoRef};
use crate::util::{iso8601_ms, iso_utc, parse_iso8601_duration};

/// ルート JSON がオブジェクト以外（`null`・配列・スカラー等）でも構文が正しければ
/// `T::default()` へ倒す寛容ラッパ。JSON 構文エラー自体は通常どおり失敗させる。
pub(super) struct LossyRoot<T>(pub(super) T);

impl<'de, T> Deserialize<'de> for LossyRoot<T>
where
    T: Deserialize<'de> + Default,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = de_opt_object::<D, T>(deserializer)?;
        Ok(Self(opt.unwrap_or_default()))
    }
}

/// 文字列以外の JSON 型を `None` へ倒す寛容デシリアライザ。
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptStringVisitor;
    impl<'de> Visitor<'de> for OptStringVisitor {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional string (other JSON types ignored)")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptStringVisitor)
}

/// 整数または整数文字列を受け入れ、その他の JSON 型を `None` へ倒す寛容デシリアライザ。
fn de_opt_i64_str_or_num<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptI64Visitor;
    impl<'de> Visitor<'de> for OptI64Visitor {
        type Value = Option<i64>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional integer or numeric string (other JSON types ignored)")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.trim().parse::<i64>().ok())
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(i64::try_from(v).ok())
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptI64Visitor)
}

struct LossyObjectVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for LossyObjectVisitor<T> {
    type Value = Option<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an optional object (other JSON types ignored)")
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// JSON オブジェクト以外を `None` へ倒す寛容デシリアライザ。
/// 空オブジェクト `{}` は `Some(T::default())` として保持し、`liveStreamingDetails` 存在判定を守る。
fn de_opt_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_any(LossyObjectVisitor(PhantomData))
}

struct LossyObjectSeed<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for LossyObjectSeed<T> {
    type Value = Option<T>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        de_opt_object(deserializer)
    }
}

/// オブジェクト配列以外を空 `Vec` へ倒し、配列内の非オブジェクト要素もスキップする寛容デシリアライザ。
/// 単一要素の型揺れで 50 件バッチ全体が失敗することを防ぐ。
fn de_lossy_object_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct LossyVecVisitor<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for LossyVecVisitor<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence of objects (non-sequences and non-objects ignored)")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element_seed(LossyObjectSeed::<T>(PhantomData))? {
                if let Some(v) = item {
                    out.push(v);
                }
            }
            Ok(out)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(LossyVecVisitor(PhantomData))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawVideosResponse {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    pub(super) items: Vec<RawVideoItem>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct RawVideoItem {
    #[serde(deserialize_with = "de_opt_string")]
    id: Option<String>,
    #[serde(deserialize_with = "de_opt_object")]
    snippet: Option<RawVideoSnippet>,
    #[serde(deserialize_with = "de_opt_object")]
    content_details: Option<RawVideoContentDetails>,
    #[serde(deserialize_with = "de_opt_object")]
    live_streaming_details: Option<RawLiveStreamingDetails>,
    #[serde(deserialize_with = "de_opt_object")]
    statistics: Option<RawVideoStatistics>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawVideoSnippet {
    #[serde(deserialize_with = "de_opt_string")]
    title: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    channel_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    channel_title: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    description: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    published_at: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    live_broadcast_content: Option<String>,
    #[serde(deserialize_with = "de_opt_object")]
    thumbnails: Option<RawThumbnails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawThumbnails {
    #[serde(deserialize_with = "de_opt_object")]
    maxres: Option<RawThumbnail>,
    #[serde(deserialize_with = "de_opt_object")]
    standard: Option<RawThumbnail>,
    #[serde(deserialize_with = "de_opt_object")]
    high: Option<RawThumbnail>,
    #[serde(deserialize_with = "de_opt_object")]
    medium: Option<RawThumbnail>,
    #[serde(deserialize_with = "de_opt_object")]
    default: Option<RawThumbnail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawThumbnail {
    #[serde(deserialize_with = "de_opt_string")]
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawVideoContentDetails {
    #[serde(deserialize_with = "de_opt_string")]
    duration: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawLiveStreamingDetails {
    #[serde(deserialize_with = "de_opt_string")]
    actual_start_time: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    actual_end_time: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    scheduled_start_time: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawVideoStatistics {
    #[serde(deserialize_with = "de_opt_i64_str_or_num")]
    view_count: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawChannelsResponse {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    pub(super) items: Vec<RawChannelItem>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawChannelItem {
    #[serde(deserialize_with = "de_opt_string")]
    pub(super) id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawPlaylistsResponse {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    pub(super) items: Vec<RawPlaylistEntry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawPlaylistEntry {
    #[serde(deserialize_with = "de_opt_object")]
    pub(super) snippet: Option<RawPlaylistEntrySnippet>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawPlaylistEntrySnippet {
    #[serde(deserialize_with = "de_opt_string")]
    pub(super) title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct RawPlaylistItemsResponse {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    pub(super) items: Vec<RawPlaylistItem>,
    #[serde(deserialize_with = "de_opt_string")]
    pub(super) next_page_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct RawPlaylistItem {
    #[serde(deserialize_with = "de_opt_object")]
    status: Option<RawPlaylistItemStatus>,
    #[serde(deserialize_with = "de_opt_object")]
    snippet: Option<RawPlaylistItemSnippet>,
    #[serde(deserialize_with = "de_opt_object")]
    content_details: Option<RawPlaylistItemContentDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawPlaylistItemStatus {
    #[serde(deserialize_with = "de_opt_string")]
    privacy_status: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawPlaylistItemSnippet {
    #[serde(deserialize_with = "de_opt_object")]
    resource_id: Option<RawResourceId>,
    #[serde(deserialize_with = "de_opt_string")]
    video_owner_channel_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    video_owner_channel_title: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    title: Option<String>,
    #[serde(deserialize_with = "de_opt_object")]
    thumbnails: Option<RawThumbnails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawResourceId {
    #[serde(deserialize_with = "de_opt_string")]
    video_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawPlaylistItemContentDetails {
    #[serde(deserialize_with = "de_opt_string")]
    video_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    video_published_at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct RawSearchResponse {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    pub(super) items: Vec<RawSearchItem>,
    #[serde(deserialize_with = "de_opt_string")]
    pub(super) next_page_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RawSearchItem {
    #[serde(deserialize_with = "de_opt_object")]
    pub(super) id: Option<RawSearchId>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct RawSearchId {
    #[serde(deserialize_with = "de_opt_string")]
    pub(super) video_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawErrorResponse {
    #[serde(deserialize_with = "de_opt_object")]
    error: Option<RawErrorBody>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawErrorBody {
    #[serde(deserialize_with = "de_lossy_object_vec")]
    errors: Vec<RawErrorReason>,
    #[serde(deserialize_with = "de_lossy_object_vec")]
    details: Vec<RawErrorReason>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawErrorReason {
    #[serde(deserialize_with = "de_opt_string")]
    reason: Option<String>,
}

pub(super) fn parse_video_item(item: &RawVideoItem) -> Option<YtVideoItem> {
    let video_id = item
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let snippet = item.snippet.as_ref();
    let title = snippet
        .and_then(|s| s.title.as_deref())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let channel_id = snippet
        .and_then(|s| s.channel_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let channel_title = snippet
        .and_then(|s| s.channel_title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let description = snippet
        .and_then(|s| s.description.as_deref())
        .unwrap_or_default()
        .to_string();
    let published_at = snippet
        .and_then(|s| s.published_at.as_deref())
        .and_then(iso8601_ms)
        .map(iso_utc);
    let thumbnail_url =
        extract_thumbnail_url(snippet.and_then(|s| s.thumbnails.as_ref()), &video_id);

    let duration_sec = item
        .content_details
        .as_ref()
        .and_then(|c| c.duration.as_deref())
        .and_then(parse_iso8601_duration);
    let view_count = item
        .statistics
        .as_ref()
        .and_then(|s| s.view_count)
        .filter(|&c| c >= 0);

    let live_broadcast_content = snippet
        .and_then(|s| s.live_broadcast_content.as_deref())
        .map(str::trim);
    let details = item.live_streaming_details.as_ref();
    let has_details = details.is_some();
    let start_ms = details
        .and_then(|d| d.actual_start_time.as_deref())
        .and_then(iso8601_ms);
    let end_ms = details
        .and_then(|d| d.actual_end_time.as_deref())
        .and_then(iso8601_ms);
    let scheduled_start_ms = details
        .and_then(|d| d.scheduled_start_time.as_deref())
        .and_then(iso8601_ms);
    let is_upcoming = live_broadcast_content == Some("upcoming");
    let is_live_now = if live_broadcast_content == Some("live") {
        Some(true)
    } else if has_details || is_upcoming {
        Some(false)
    } else {
        None
    };

    let broadcast = BroadcastStatus {
        is_live_now,
        start_ms,
        end_ms,
        scheduled_start_ms,
        has_details,
        is_upcoming,
    };

    let is_broadcast = is_live_now == Some(true) || has_details || is_upcoming;
    let is_live_content = if !is_broadcast {
        Some(false)
    } else if end_ms.is_some() && is_live_now != Some(true) {
        // ガード 4: 終了後はライブアーカイブと公開済みプレミアの判別情報が公式 API に無い。
        None
    } else {
        // 配信前・配信中は尺 0 秒（P0D / PT0S）がライブ、>0 秒がプレミア。
        // 尺が欠落したライブ中応答は None とし、classify_kind 側で live と扱う。
        duration_sec.map(|d| d == 0)
    };

    Some(YtVideoItem {
        video_id: video_id.clone(),
        video_ref: VideoRef {
            video_id,
            title,
            channel_id,
            channel_title,
            thumbnail_url,
        },
        meta: MetaSnapshot {
            published_at,
            broadcast,
            is_live_content,
            playability: Some("OK".to_string()),
            description,
        },
        duration_sec,
        view_count,
    })
}

fn extract_thumbnail_url(thumbnails: Option<&RawThumbnails>, video_id: &str) -> Option<String> {
    thumbnails
        .and_then(|t| {
            [&t.maxres, &t.standard, &t.high, &t.medium, &t.default]
                .into_iter()
                .find_map(|entry| {
                    entry
                        .as_ref()
                        .and_then(|e| e.url.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        })
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")))
}

pub(super) fn parse_playlist_item(item: &RawPlaylistItem) -> Option<YtPlaylistItem> {
    let privacy = item
        .status
        .as_ref()
        .and_then(|s| s.privacy_status.as_deref())
        .map(str::trim);
    if !matches!(privacy, Some("public") | Some("unlisted")) {
        return None;
    }

    let snippet = item.snippet.as_ref();
    let content_details = item.content_details.as_ref();
    let video_id = snippet
        .and_then(|s| s.resource_id.as_ref())
        .and_then(|r| r.video_id.as_deref())
        .map(str::trim)
        .filter(|s| is_video_id(s))
        .or_else(|| {
            content_details
                .and_then(|c| c.video_id.as_deref())
                .map(str::trim)
                .filter(|s| is_video_id(s))
        })?
        .to_string();

    // snippet.channelId はプレイリスト所有者のため絶対に使わず、videoOwnerChannelId のみを採用する
    let channel_id = snippet
        .and_then(|s| s.video_owner_channel_id.as_deref())
        .map(str::trim)
        .filter(|s| is_channel_id(s))
        .map(str::to_string);
    let channel_title = snippet
        .and_then(|s| s.video_owner_channel_title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = snippet
        .and_then(|s| s.title.as_deref())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let thumbnail_url =
        extract_thumbnail_url(snippet.and_then(|s| s.thumbnails.as_ref()), &video_id);
    let published_at = content_details
        .and_then(|c| c.video_published_at.as_deref())
        .and_then(iso8601_ms)
        .map(iso_utc);

    Some(YtPlaylistItem {
        video_ref: VideoRef {
            video_id,
            title,
            channel_id,
            channel_title,
            thumbnail_url,
        },
        published_at,
    })
}

pub(super) fn describe_test_error(err: &YtApiError) -> String {
    match err {
        YtApiError::Unset => "API キーが設定されていません".to_string(),
        YtApiError::MalformedKey => "API キーの形式が不正です".to_string(),
        YtApiError::KeyInvalid => {
            "API キーが無効、または API の有効化・制限設定と一致しません".to_string()
        }
        YtApiError::QuotaExhausted(_) => {
            "YouTube Data API の日次クォータ上限に達しています".to_string()
        }
        YtApiError::NotFound => "テスト対象動画が見つかりませんでした (HTTP 404)".to_string(),
        YtApiError::Status(code) => {
            format!("YouTube Data API がエラー応答を返しました (HTTP {code})")
        }
        YtApiError::Http(e) => {
            if e.is_timeout() {
                "YouTube Data API への接続がタイムアウトしました".to_string()
            } else {
                "YouTube Data API への接続に失敗しました".to_string()
            }
        }
        YtApiError::ResponseTooLarge { .. } => {
            "YouTube Data API の応答サイズが上限を超えました".to_string()
        }
        YtApiError::Json(_) => "YouTube Data API の応答を解析できませんでした".to_string(),
        YtApiError::Cooldown => "一時的なエラー後にクールダウン中です".to_string(),
    }
}

pub(super) fn parse_error_reasons(body: &str) -> Vec<String> {
    let Ok(LossyRoot(val)) = serde_json::from_str::<LossyRoot<RawErrorResponse>>(body) else {
        return Vec::new();
    };
    let Some(err) = val.error else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in err.errors {
        if let Some(r) = item.reason {
            out.push(r);
        }
    }
    for item in err.details {
        if let Some(r) = item.reason {
            out.push(r);
        }
    }
    out
}

/// Howard Hinnant `days_from_civil`: 1970-01-01 = 0。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Howard Hinnant `civil_from_days`: 1970-01-01 = 0 -> `(y, m, d)`。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    (y, mo, d)
}

/// 月初の曜日（0 = 日, 1 = 月, ..., 6 = 土）から第 1 日曜の日付（1..=7）を返す。
fn first_sunday(y: i64, m: i64) -> i64 {
    let w1 = (days_from_civil(y, m, 1) + 4).rem_euclid(7);
    1 + (7 - w1) % 7
}

/// 指定年の米国夏時間開始時刻（3 月第 2 日曜 02:00 PST = 10:00 UTC）の epoch 秒。
fn us_dst_start_utc_sec(y: i64) -> i64 {
    let mar_2nd_sun = first_sunday(y, 3) + 7;
    days_from_civil(y, 3, mar_2nd_sun) * 86_400 + 10 * 3_600
}

/// 指定年の米国夏時間終了時刻（11 月第 1 日曜 02:00 PDT = 09:00 UTC）の epoch 秒。
fn us_dst_end_utc_sec(y: i64) -> i64 {
    let nov_1st_sun = first_sunday(y, 11);
    days_from_civil(y, 11, nov_1st_sun) * 86_400 + 9 * 3_600
}

/// 現在 UTC epoch 秒から見て次に来る `00:00 America/Los_Angeles (+60s)` の UTC epoch 秒。
/// 米国夏時間（3 月第 2 日曜 02:00 PST 開始、11 月第 1 日曜 02:00 PDT 終了）を厳密に考慮する。
pub(crate) fn next_la_midnight_plus_60s(now_utc_sec: i64) -> i64 {
    let (utc_y, _, _) = civil_from_days(now_utc_sec.div_euclid(86_400));
    let is_pdt =
        now_utc_sec >= us_dst_start_utc_sec(utc_y) && now_utc_sec < us_dst_end_utc_sec(utc_y);
    let offset_sec = if is_pdt { -7 * 3_600 } else { -8 * 3_600 };

    let (ly, lm, ld) = civil_from_days((now_utc_sec + offset_sec).div_euclid(86_400));
    let next_la_day = days_from_civil(ly, lm, ld) + 1;
    let (ny, _, _) = civil_from_days(next_la_day);

    // 米国 DST の遷移は 02:00 のため、00:00 の時点が DST 中かどうかは
    // 08:00 UTC（PST 00:00）と [dst_start, dst_end) の比較で曖昧さなく決まる。
    let pst_midnight_utc = next_la_day * 86_400 + 8 * 3_600;
    let next_is_pdt =
        pst_midnight_utc >= us_dst_start_utc_sec(ny) && pst_midnight_utc < us_dst_end_utc_sec(ny);
    let midnight_utc = if next_is_pdt {
        pst_midnight_utc - 3_600
    } else {
        pst_midnight_utc
    };
    midnight_utc + 60
}
