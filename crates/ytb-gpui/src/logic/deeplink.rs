//! カスタムスキーム `yt-browser://open?url=<encoded>` の解析・分類・`seq` 重複排除。
//!
//! コア実装は `ytb_core::deep_link` に置き、ここでは再エクスポートと単体テストを提供する。

pub use ytb_core::deep_link::{
    classify_target, parse_open_url, parse_time_param_from_str, OpenTarget, SeqDeduper,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// DL-01: 動画 URL・プレイリスト URL・watch+list 複合（動画優先）の分類。
    #[test]
    fn dl_01_classify_video_playlist_and_watch_with_list() {
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DjNQXAC9IVRw%26list%3DPL123%26t%3D1m30s"
            ),
            Some(OpenTarget::Video {
                video_id: "jNQXAC9IVRw".into(),
                start_sec: Some(90.0),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser:open?url=https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLabcdef"
            ),
            Some(OpenTarget::Playlist {
                url: "https://www.youtube.com/playlist?list=PLabcdef".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser:///open?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw%3Fstart%3D42"
            ),
            Some(OpenTarget::Video {
                video_id: "jNQXAC9IVRw".into(),
                start_sec: Some(42.0),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fexample.com%2Fwatch%3Fv%3DjNQXAC9IVRw"
            ),
            None
        );
    }

    /// DL-02: t=/start= パース（不正な t= から有効な start= へフォールバック）。
    #[test]
    fn dl_02_parse_time_param_fallback() {
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=abc&start=15"),
            Some(15.0)
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=1h2m3s"),
            Some(3723.0)
        );
        assert_eq!(
            parse_time_param_from_str("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=3m1h"),
            None
        );
    }

    /// DL-03: queue / playlist_add と seq 重複排除。
    #[test]
    fn dl_03_queue_playlist_add_and_seq_dedup() {
        assert_eq!(
            parse_open_url("yt-browser://queue?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw"),
            Some(OpenTarget::Queue {
                video_id: "jNQXAC9IVRw".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://playlist_add?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw&playlist_id=7"
            ),
            Some(OpenTarget::PlaylistAdd {
                video_id: "jNQXAC9IVRw".into(),
                playlist_id: 7,
            })
        );
        let mut dedup = SeqDeduper::with_capacity(2);
        assert!(dedup.accept(1));
        assert!(!dedup.accept(1));
        assert!(dedup.accept(2));
        // 上限 2 件を超えると最古の 1 が追い出される
        assert!(dedup.accept(3));
        assert!(!dedup.accept(2));
        assert!(dedup.accept(1));
    }

    /// DL-04: m.youtube.com プレイリスト受理と多重 www. 拒否。
    #[test]
    fn dl_04_mobile_playlist_and_double_www_rejection() {
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fm.youtube.com%2Fplaylist%3Flist%3DPLmobile123"
            ),
            Some(OpenTarget::Playlist {
                url: "https://m.youtube.com/playlist?list=PLmobile123".into(),
            })
        );
        assert_eq!(
            parse_open_url(
                "yt-browser://open?url=https%3A%2F%2Fwww.www.youtube.com%2Fwatch%3Fv%3DjNQXAC9IVRw"
            ),
            None
        );
    }
}
