//! カスタムスキーム `yt-browser://<action>?url=<encoded>` の受け取り
//! （FR-17・FR-29、仕様決定 AC・AX）。アクション（`open` / `queue`）の
//! 解釈はフロント側で行い、ここではスキーム URL をそのまま転送する。
//!
//! deep link での起動・URL 転送は 2 経路ある:
//!
//! - 未起動での起動（cold start）: OS が新しいプロセスを立て、argv に
//!   URL が入る。`deep_link().get_current()` で拾う
//! - 起動中での転送（warm start）: 2 つ目のプロセスが argv に URL を
//!   持って起動するが single-instance プラグインが抑制し、コールバックの
//!   argv 経由で既存プロセスへ届く
//!
//! 配送は `app://open_url` イベントで行い、リスナー未登録の間に届いた分は
//! `PendingOpenUrls` に保留して `take_open_urls` の初期ドレインで回収する。
//! 「保留に積むか emit だけにするか」の判定とドレインは同じ Mutex 内で行い、
//! ready 切替と挿入の間に URL が消える競合を避ける。
//! 各配送には `seq` を振り、保留分とイベントで同一配送が二度届く場合に
//! フロントが seq で重複除去できるようにする（URL ではなく配送単位で
//! 識別するので、同じリンクを後で再度開く操作は常に処理される）。

use std::collections::{HashSet, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};

use url::Url;

pub use crate::model::OpenUrlItem;
use crate::model::{is_video_id, parse_time_value};
use crate::ports::{emit_event, AppEvent, EventSink};
use crate::util::lock;

/// `yt-browser:` スキーム URL から解決した実行対象。
#[derive(Clone, Debug, PartialEq)]
pub enum OpenTarget {
    Video {
        video_id: String,
        start_sec: Option<f64>,
    },
    Playlist {
        url: String,
    },
    Queue {
        video_id: String,
    },
    PlaylistAdd {
        video_id: String,
        playlist_id: i64,
    },
}

/// `SeqDeduper` が保持する最大 `seq` 件数（Tauri 版 `deeplink.svelte.ts` の 200 件と揃える）。
const SEQ_DEDUPER_CAPACITY: usize = 200;

/// `PendingOpenUrls::drain()` と `app://open_url` イベント購読の両経路で同一 `seq` を二重処理しないための有界集合。
#[derive(Clone, Debug)]
pub struct SeqDeduper {
    seen: HashSet<u64>,
    order: VecDeque<u64>,
    capacity: usize,
}

impl Default for SeqDeduper {
    fn default() -> Self {
        Self::new()
    }
}

impl SeqDeduper {
    pub fn new() -> Self {
        Self::with_capacity(SEQ_DEDUPER_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            seen: HashSet::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
            capacity: cap,
        }
    }

    /// 初見の `seq` なら記録して `true`、処理済みなら `false` を返す。
    /// 上限を超えた最古の `seq` から順に追い出す。
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.seen.insert(seq) {
            return false;
        }
        self.order.push_back(seq);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

/// `yt-browser:` スキーム URL を解析して `OpenTarget` へ変換する。対象外なら `None`。
pub fn parse_open_url(raw: &str) -> Option<OpenTarget> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "yt-browser" {
        return None;
    }
    let host = parsed.host_str().unwrap_or("");
    let path_trimmed = parsed.path().trim_start_matches('/');
    let action = if host.is_empty() {
        path_trimmed.split('/').next().unwrap_or("")
    } else {
        host
    };
    if !matches!(action, "open" | "queue" | "playlist_add") {
        return None;
    }
    let target = parsed
        .query_pairs()
        .find(|(k, _)| k == "url")
        .map(|(_, v)| v.into_owned())?;
    if target.is_empty() {
        return None;
    }
    let classified = classify_target(&target)?;
    match action {
        "queue" => match classified {
            OpenTarget::Video { video_id, .. } => Some(OpenTarget::Queue { video_id }),
            _ => None,
        },
        "playlist_add" => {
            let pid_str = parsed
                .query_pairs()
                .find(|(k, _)| k == "playlist_id")
                .map(|(_, v)| v.into_owned())?;
            let playlist_id: i64 = pid_str.parse().ok()?;
            if playlist_id <= 0 {
                return None;
            }
            match classified {
                OpenTarget::Video { video_id, .. } => Some(OpenTarget::PlaylistAdd {
                    video_id,
                    playlist_id,
                }),
                _ => None,
            }
        }
        _ => Some(classified),
    }
}

/// YouTube / Twitch URL を動画またはプレイリストへ分類する。
/// `watch` + `list` 複合 URL は動画として扱う（仕様決定 AC）。
pub fn classify_target(raw_url: &str) -> Option<OpenTarget> {
    let trimmed = raw_url.trim();
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    if let Some(media_id) = crate::model::parse_twitch_url(trimmed) {
        let start_sec = if matches!(media_id, crate::model::MediaId::TwitchVod(_)) {
            crate::model::parse_twitch_start_seconds(trimmed)
        } else {
            None
        };
        return Some(OpenTarget::Video {
            video_id: media_id.to_string(),
            start_sec,
        });
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let raw_host = parsed.host_str()?;
    let host = raw_host.strip_prefix("www.").unwrap_or(raw_host);
    let start_sec = parse_time_param(&parsed);

    if host == "youtu.be" {
        let id = parsed.path().trim_start_matches('/').split('/').next()?;
        return is_video_id(id).then(|| OpenTarget::Video {
            video_id: id.to_string(),
            start_sec,
        });
    }

    let is_youtube = matches!(host, "youtube.com" | "music.youtube.com" | "m.youtube.com");
    if !is_youtube {
        return None;
    }

    let path = parsed.path();
    let list = parsed
        .query_pairs()
        .find(|(k, _)| k == "list")
        .map(|(_, v)| v.into_owned())
        .filter(|s| !s.is_empty());

    if path == "/playlist" && list.is_some() {
        return Some(OpenTarget::Playlist {
            url: parsed.to_string(),
        });
    }

    if path == "/watch" {
        let v = parsed
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        return is_video_id(&v).then_some(OpenTarget::Video {
            video_id: v,
            start_sec,
        });
    }

    let mut segs = path.trim_start_matches('/').split('/');
    let prefix = segs.next()?;
    if matches!(prefix, "shorts" | "live") {
        let id = segs.next()?;
        if is_video_id(id) {
            return Some(OpenTarget::Video {
                video_id: id.to_string(),
                start_sec,
            });
        }
    }

    None
}

/// URL の `t=` / `start=` パラメータを秒へ変換する。`t=` が解釈不能でも `start=` を試す。
pub fn parse_time_param(parsed: &Url) -> Option<f64> {
    for key in ["t", "start"] {
        for (k, raw) in parsed.query_pairs() {
            if k != key {
                continue;
            }
            if let Some(sec) = parse_time_value(&raw) {
                return Some(sec);
            }
        }
    }
    None
}

/// 文字列 URL から `t=` / `start=` 秒数をパースするヘルパ。
pub fn parse_time_param_from_str(raw_url: &str) -> Option<f64> {
    let trimmed = raw_url.trim();
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    parse_time_param(&parsed)
}

/// 受け取ったがまだフロントへ渡していない open URL。
/// `ready` が立つまでは emit だけでは届かない可能性がある（リスナー未登録）
/// のでバッファへも積む。`take_open_urls` の初回ドレインで `ready` が立ち、
/// 以後は emit 経路だけを使う。判定とドレインは同じロック内で行うため、
/// ready 切替中に届いた URL が置き去りにならない。
pub struct PendingOpenUrls {
    inner: Mutex<PendingInner>,
    next_seq: AtomicU64,
}

struct PendingInner {
    items: Vec<OpenUrlItem>,
    ready: bool,
}

impl Default for PendingOpenUrls {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingOpenUrls {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PendingInner {
                items: Vec::new(),
                ready: false,
            }),
            next_seq: AtomicU64::new(1),
        }
    }

    /// フロント側のドレインを行う。呼び出しで `ready` が立ち、
    /// 以後の URL はバッファへ積まず emit だけで届ける。
    /// ロック内で ready 切替と drain を一括で行う。
    pub fn drain(&self) -> Vec<OpenUrlItem> {
        let mut inner = lock(&self.inner);
        inner.ready = true;
        std::mem::take(&mut inner.items)
    }
}

/// URL がこのアプリのスキームか。`yt-browser:` 始まりだけを受理する
/// （single-instance の argv には実行パス等の他引数も混ざるため）。
pub fn is_app_url(arg: &str) -> bool {
    arg.starts_with("yt-browser:")
}

/// URL をイベントでフロントへ転送する。リスナー登録前（`ready` 未設定）の
/// 受信は保留バッファへも積み、初期ドレインで回収する。emit 自体の失敗は
/// ドレインで回収するためエラーにはしない。
pub fn handle_open_url(pending: &PendingOpenUrls, events: &dyn EventSink, url: &str) {
    if !is_app_url(url) {
        return;
    }
    let item = OpenUrlItem {
        seq: pending.next_seq.fetch_add(1, Ordering::Relaxed),
        url: url.to_string(),
    };
    {
        let mut inner = lock(&pending.inner);
        if !inner.ready {
            inner.items.push(item.clone());
        }
    }
    // ホストの復帰を行ってから型付きイベントを送出する（Phase 3C / Issue #243、CORE-OPT-10）
    events.wake_host();
    emit_event(events, AppEvent::OpenUrl(item));
}

/// argv 内のスキーム URL をすべて処理する（single-instance コールバック用）。
pub fn handle_argv(pending: &PendingOpenUrls, events: &dyn EventSink, argv: &[String]) {
    for arg in argv {
        handle_open_url(pending, events, arg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn drain_marks_ready_and_empties_buffer() {
        let pending = PendingOpenUrls::new();
        {
            let mut inner = lock(&pending.inner);
            inner.items.push(OpenUrlItem {
                seq: 1,
                url: "yt-browser://open?url=a".to_string(),
            });
        }
        let first = pending.drain();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);
        assert!(lock(&pending.inner).ready);
        assert!(pending.drain().is_empty());
    }

    #[test]
    fn drain_recovers_from_poisoned_mutex() {
        let pending = Arc::new(PendingOpenUrls::new());
        {
            let mut inner = lock(&pending.inner);
            inner.items.push(OpenUrlItem {
                seq: 7,
                url: "yt-browser://open?url=b".to_string(),
            });
        }
        let cloned = Arc::clone(&pending);
        let _ = std::thread::spawn(move || {
            let _guard = cloned.inner.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        let items = pending.drain();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].seq, 7);
    }

    /// A-4: 制御文字を含む URL を拒否し、プレイリスト URL は正規化済み文字列を返す。
    #[test]
    fn reject_control_chars_and_return_normalized_playlist_url() {
        for bad in [
            "https://www.youtube.com/playlist?\nlist=PL1234567890",
            "https://www.youtube.com/watch?\rv=dQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=PL1234567890\t&x=1",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ\0",
        ] {
            assert_eq!(classify_target(bad), None, "{bad:?}");
        }
        for bad_scheme in [
            "yt-browser://open?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ\n&x=1",
            "yt-browser://open\r?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ",
        ] {
            assert_eq!(parse_open_url(bad_scheme), None, "{bad_scheme:?}");
        }

        assert_eq!(
            classify_target("  HTTPS://WWW.YOUTUBE.COM/playlist?list=PL1234567890  "),
            Some(OpenTarget::Playlist {
                url: "https://www.youtube.com/playlist?list=PL1234567890".to_string(),
            })
        );
    }

    /// A-6: `parse_time_param` が負数で `start=` へフォールバックし、非有限値や重複 `s` を拒否する。
    #[test]
    fn parse_time_param_rejects_negative_non_finite_and_duplicate_seconds() {
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=-10&start=25"),
            Some(25.0)
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=-10"),
            None
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=inf"),
            None
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10s20s"),
            None
        );
    }

    #[test]
    fn classify_target_and_open_url_support_twitch_live_vod_and_clips() {
        assert_eq!(
            classify_target("https://www.twitch.tv/Shroud"),
            Some(OpenTarget::Video {
                video_id: "tw:live:shroud".to_string(),
                start_sec: None,
            })
        );
        assert_eq!(
            classify_target("https://www.twitch.tv/videos/123456789?t=1h2m3s"),
            Some(OpenTarget::Video {
                video_id: "tw:vod:123456789".to_string(),
                start_sec: Some(3723.0),
            })
        );
        assert_eq!(
            classify_target("https://clips.twitch.tv/FunSlug-abc123_XYZ"),
            Some(OpenTarget::Video {
                video_id: "tw:clip:FunSlug-abc123_XYZ".to_string(),
                start_sec: None,
            })
        );
        assert_eq!(
            parse_open_url("yt-browser://queue?url=https%3A%2F%2Fwww.twitch.tv%2Fshroud"),
            Some(OpenTarget::Queue {
                video_id: "tw:live:shroud".to_string(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://playlist_add?url=https%3A%2F%2Fclips.twitch.tv%2FFunSlug-1&playlist_id=5"
            ),
            Some(OpenTarget::PlaylistAdd {
                video_id: "tw:clip:FunSlug-1".to_string(),
                playlist_id: 5,
            })
        );
        assert_eq!(classify_target("https://www.twitch.tv/settings"), None);
        assert_eq!(classify_target("https://clips.twitch.tv/embed"), None);
    }
}
