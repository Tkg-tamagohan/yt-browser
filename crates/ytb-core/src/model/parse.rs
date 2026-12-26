//! ID 検証、URL 解析、入力長上限、および放送メタ分類。

/// チャンネル ID（`UC` プレフィックス + 22 文字）の形式チェック。
pub fn is_channel_id(s: &str) -> bool {
    s.len() == 24
        && s.starts_with("UC")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 購読入力（UC ID、channel URL、@handle）を正規化する。
/// 戻り値は `(channel_id または @handle, channel_id 確定か)`。
/// UC 形式に解決できる入力は `Ok(ChannelRef::Id(_))`、@handle は
/// `Ok(ChannelRef::Handle(_))`（要 yt-dlp 解決）。解釈不能は Err 相当の None。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelRef {
    /// 確定済みのチャンネル ID（UC...）。
    Id(String),
    /// ハンドル（@xxx）。チャンネル ID への変換が必要。
    Handle(String),
}

/// `subscribe_channel` の入力を正規化する。
/// 受理形式: `UC...`、youtube.com/channel/UC...、`@handle`、youtube.com/@handle。
pub fn parse_channel_ref(input: &str) -> Option<ChannelRef> {
    let input = input.trim();
    if is_channel_id(input) {
        return Some(ChannelRef::Id(input.to_string()));
    }
    if let Some(h) = input.strip_prefix('@') {
        return is_handle(h).then(|| ChannelRef::Handle(h.to_string()));
    }
    let url = url::Url::parse(input).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !(host == "youtube.com" || host.ends_with(".youtube.com")) {
        return None;
    }
    let mut segs = url.path_segments()?;
    match segs.next()? {
        "channel" => segs
            .next()
            .and_then(|s| is_channel_id(s).then(|| ChannelRef::Id(s.to_string()))),
        seg => {
            // path_segments はパーセントエンコードのまま返るため、先にデコードする
            // （非 ASCII ハンドルはエンコードされて届く。生の @ ・ %40 両対応）
            let seg = percent_encoding::percent_decode_str(seg)
                .decode_utf8()
                .ok()?;
            seg.strip_prefix('@')
                .filter(|h| is_handle(h))
                .map(|h| ChannelRef::Handle(h.to_string()))
        }
    }
}

/// @handle の形式チェック（文字・数字・`-`・`_`・`.` の 3〜30 文字）。
/// YouTube のハンドルは非ラテン文字（日本語等）を許容するため、
/// 文字判定は Unicode の alphanumeric とし、長さは文字数で数える。
fn is_handle(s: &str) -> bool {
    (3..=30).contains(&s.chars().count())
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// YouTube の動画入力（URL 各形式または 11 文字の動画 ID）を動画 ID へ正規化する。
/// 受理する形式: 裸の ID、`watch?v=`、`youtu.be/`、`/shorts/`、`/live/`、`/embed/`。
/// 戻り値は 11 文字の動画 ID。解釈できない入力は None。
pub fn normalize_video_id(input: &str) -> Option<String> {
    let input = input.trim();
    if input.chars().any(|c| c.is_control()) {
        return None;
    }
    if is_video_id(input) {
        return Some(input.to_string());
    }
    let url = url::Url::parse(input).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let seg = url.path_segments()?.next()?;
        return is_video_id(seg).then(|| seg.to_string());
    }
    if !(host == "youtube.com" || host.ends_with(".youtube.com")) {
        return None;
    }
    if let Some(v) = url.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v) {
        if is_video_id(&v) {
            return Some(v.into_owned());
        }
    }
    // /shorts/<id> / /live/<id> / /embed/<id>
    let mut segs = url.path_segments()?;
    if matches!(segs.next(), Some("shorts" | "live" | "embed")) {
        if let Some(seg) = segs.next() {
            if is_video_id(seg) {
                return Some(seg.to_string());
            }
        }
    }
    None
}

/// YouTube URL の開始位置指定（`t=` / `start=` パラメータ）を秒へ変換する。
/// 受理する形式: `2630`、`2630s`、`1h2m3s`、`2m5s`、`90m` のような h/m/s 接尾辞付き
/// または素の秒数。非 YouTube URL やパラメータ無しの入力は None。
pub(super) fn parse_youtube_start_seconds(input: &str) -> Option<f64> {
    let input = input.trim();
    if input.chars().any(|c| c.is_control()) {
        return None;
    }
    let url = url::Url::parse(input).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "youtu.be" && host != "youtube.com" && !host.ends_with(".youtube.com") {
        return None;
    }
    // 優先順は t= の全値 → start= の全値（フロント側の同一 parser と揃える）。
    // t= が解釈不能でも start= に有効な値があれば拾う
    for key in ["t", "start"] {
        let found = url
            .query_pairs()
            .filter(|(k, _)| k == key)
            .find_map(|(_, v)| parse_time_value(&v));
        if found.is_some() {
            return found;
        }
    }
    None
}

/// `1h2m3s` 形式または素の秒数を秒へ変換する。単位は h→m→s の順だけを受理する
/// （フロント側の同一形式 parser と揃える）。負数・非有限値は `None`。
pub fn parse_time_value(v: &str) -> Option<f64> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    // 素の秒数（小数可、負数・非有限値は拒否）
    if let Ok(secs) = v.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then_some(secs);
    }
    // h/m/s 接尾辞形式（YouTube の表記どおり h→m→s の順だけを受理）
    let mut total = 0.0_f64;
    let mut digits = String::new();
    // 次に現れてよい単位を追跡する（0=h可, 1=m可, 2=s可, 3=終了）
    let mut next_unit = 0;
    let mut saw_unit = false;
    for ch in v.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            digits.push(ch);
        } else {
            let n: f64 = digits.parse().ok()?;
            if !n.is_finite() || n < 0.0 {
                return None;
            }
            digits.clear();
            match ch {
                'h' if next_unit == 0 => {
                    total += n * 3600.0;
                    next_unit = 1;
                }
                'm' if next_unit <= 1 => {
                    total += n * 60.0;
                    next_unit = 2;
                }
                's' if next_unit <= 2 => {
                    total += n;
                    next_unit = 3;
                }
                _ => return None,
            }
            saw_unit = true;
        }
    }
    if !saw_unit || !digits.is_empty() {
        return None;
    }
    (total.is_finite() && total >= 0.0).then_some(total)
}

/// 設定キーの最大長（バイト）。`settings_set` と `validate_dump` で共有する。
pub const MAX_SETTING_KEY_LEN: usize = 128;
/// 設定値の最大長（バイト）。`settings_set` と `validate_dump` で共有する。
pub const MAX_SETTING_VALUE_LEN: usize = 16 * 1024;
/// プレイリスト名の最大長（Unicode スカラ値単位、YouTube 本家上限と同じ 150 文字、仕様決定 DZ）。
pub const MAX_PLAYLIST_NAME_LEN: usize = 150;

/// YouTube 動画 ID の形式チェック（英数字・`-`・`_` の 11 文字）。
pub fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// プレイリスト同期元 ID（`source_list_id`）の形式チェック（FR-101、仕様決定 EG）。
/// 空でない 128 バイト以下の ASCII 英数字・`_`・`-` のみを許可する。
pub fn is_playlist_source_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 放送状態（FR-44・FR-97、仕様決定 BT・EC）。InnerTube `player` と
/// YouTube Data API v3 `videos.list` の双方がここへマッピングする。
#[derive(Debug, Clone, Copy, Default)]
pub struct BroadcastStatus {
    /// 現在放送中か（`isLiveNow` または Data API `liveBroadcastContent == "live"`）。
    pub is_live_now: Option<bool>,
    /// 実配信開始時刻（epoch ms）。
    pub start_ms: Option<i64>,
    /// 実配信終了時刻（epoch ms）。
    pub end_ms: Option<i64>,
    /// 予定開始時刻（epoch ms）。
    pub scheduled_start_ms: Option<i64>,
    /// 放送詳細オブジェクト（`liveBroadcastDetails` / `liveStreamingDetails`）の有無。
    pub has_details: bool,
    /// 公開予定のロビー動画か（`isUpcoming` / `liveBroadcastContent == "upcoming"`）。
    pub is_upcoming: bool,
}

/// 遅延解決用の動画メタ一式（FR-53・FR-56・FR-85・FR-97、仕様決定 CD・CG・DJ・EC）。
/// InnerTube `player` と YouTube Data API v3 `videos.list` が共用する。
#[derive(Debug, Clone, Default)]
pub struct MetaSnapshot {
    /// 投稿日時（UTC へ正規化した `"YYYY-MM-DDTHH:MM:SS+00:00"`）。
    pub published_at: Option<String>,
    /// 放送状態。
    pub broadcast: BroadcastStatus,
    /// 実放送系かどうかの補助材料（プレミア公開は false、ライブは true、終了後は None 許容）。
    pub is_live_content: Option<bool>,
    /// `playabilityStatus.status`（"OK" / "LIVE_STREAM_OFFLINE" / "UNPLAYABLE" 等）。
    pub playability: Option<String>,
    /// 動画説明文（欠落時は空文字列）。
    pub description: String,
}

/// メタ応答から放送系 kind を分類する（FR-56、仕様決定 CG）。
/// 戻り値は `kind` の確定値。放送系の手掛かりが無いときは `None`
/// （呼び出し側は `kind='video'` の行だけ shorts 判定へ回す）。
pub fn classify_kind(s: &MetaSnapshot) -> Option<&'static str> {
    let b = &s.broadcast;
    if b.is_live_now == Some(true) {
        return Some(if s.is_live_content == Some(false) {
            "premiere"
        } else {
            "live"
        });
    }
    if b.has_details || b.is_upcoming {
        if b.end_ms.is_some() {
            return Some(if s.is_live_content == Some(true) {
                "live"
            } else {
                "premiere"
            });
        }
        return Some("upcoming");
    }
    if s.is_live_content == Some(true) {
        return Some("live");
    }
    if s.playability.as_deref() == Some("LIVE_STREAM_OFFLINE") {
        return Some("upcoming");
    }
    None
}

/// メタ応答からフィード表示用の動的放送状態と開始時刻（epoch ms）を
/// 抽出する（FR-96、仕様決定 EB）。
/// 戻り値は `(broadcast_state, broadcast_start_ms)` で、`<= 0` の不正タイムスタンプは
/// `None` へ正規化する。プレミア公開も公開中は `"live"`、予定は `"upcoming"`、
/// 終了後は `"ended"` として統一的に分類する。
pub fn classify_broadcast_meta(s: &MetaSnapshot) -> (Option<&'static str>, Option<i64>) {
    let b = &s.broadcast;
    let start = b.start_ms.filter(|&ms| ms > 0);
    let sched = b.scheduled_start_ms.filter(|&ms| ms > 0);
    if b.is_live_now == Some(true) {
        return (Some("live"), start);
    }
    if b.has_details || b.is_upcoming {
        if b.end_ms.is_some() {
            return (Some("ended"), start.or(sched));
        }
        return (Some("upcoming"), sched.or(start));
    }
    if s.is_live_content == Some(true) {
        return (Some("ended"), start);
    }
    if s.playability.as_deref() == Some("LIVE_STREAM_OFFLINE") {
        return (Some("upcoming"), sched.or(start));
    }
    (None, None)
}
