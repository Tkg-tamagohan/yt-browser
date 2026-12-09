use super::*;

#[test]
fn normalize_accepts_bare_id() {
    assert_eq!(
        normalize_video_id("dQw4w9WgXcQ"),
        Some("dQw4w9WgXcQ".to_string())
    );
    assert_eq!(
        normalize_video_id("  dQw4w9WgXcQ  "),
        Some("dQw4w9WgXcQ".into())
    );
}

#[test]
fn normalize_accepts_watch_url() {
    assert_eq!(
        normalize_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
        Some("dQw4w9WgXcQ".into())
    );
    assert_eq!(
        normalize_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s"),
        Some("dQw4w9WgXcQ".into())
    );
}

#[test]
fn normalize_accepts_short_and_alt_forms() {
    for url in [
        "https://youtu.be/dQw4w9WgXcQ",
        "https://youtu.be/dQw4w9WgXcQ?si=abc",
        "https://www.youtube.com/shorts/dQw4w9WgXcQ",
        "https://www.youtube.com/live/dQw4w9WgXcQ",
        "https://www.youtube.com/embed/dQw4w9WgXcQ",
    ] {
        assert_eq!(normalize_video_id(url), Some("dQw4w9WgXcQ".into()), "{url}");
    }
}

/// R-3: ハンドルは Unicode 文字を許容する（YouTube の実仕様に揃える）。
#[test]
fn channel_ref_accepts_unicode_handle() {
    assert_eq!(
        parse_channel_ref("@ヒカキン"),
        Some(ChannelRef::Handle("ヒカキン".into()))
    );
    assert_eq!(
        parse_channel_ref("https://www.youtube.com/@ヒカキン"),
        Some(ChannelRef::Handle("ヒカキン".into()))
    );
    assert_eq!(
        parse_channel_ref("@Hikakin.TV"),
        Some(ChannelRef::Handle("Hikakin.TV".into()))
    );
}

#[test]
fn channel_ref_rejects_bad_handle() {
    for bad in ["@ab", "@a b", "@handle/with/slash", "@"] {
        assert_eq!(parse_channel_ref(bad), None, "{bad}");
    }
    let long = format!("@{}", "a".repeat(31));
    assert_eq!(parse_channel_ref(&long), None);
}

#[test]
fn start_seconds_parses_t_param() {
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=2630s"),
        Some(2630.0)
    );
    assert_eq!(
        parse_start_seconds("https://youtu.be/dQw4w9WgXcQ?t=1h2m3s"),
        Some(3723.0)
    );
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&start=90"),
        Some(90.0)
    );
    // t= が解釈不能でも start= が拾える
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=abc&start=90"),
        Some(90.0)
    );
    // start= が先に出ても t= が優先される（フロントの parseTimeParam と同じ順）
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&start=90&t=30"),
        Some(30.0)
    );
}

#[test]
fn start_seconds_rejects_other_input() {
    for bad in [
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "dQw4w9WgXcQ",
        "https://example.com/watch?v=dQw4w9WgXcQ&t=30",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=abc",
        // 単位の逆順（2m1h）は受理しない
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=2m1h",
        // 重複 's' や負数・非有限値は受理しない
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10s20s",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=-10",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=inf",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=NaN",
        // 内部制御文字を含む URL は deep_link 側と同様に拒否する
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&\tt=30",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=30\r\n&x=1",
    ] {
        assert_eq!(parse_start_seconds(bad), None, "{bad}");
    }
    // 前後空白・末尾改行のみはトリムされて受理される
    assert_eq!(
        parse_start_seconds("  https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=30\n"),
        Some(30.0)
    );
    // t= が負数・非有限値でも start= が有効ならフォールバックする
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=-10&start=45"),
        Some(45.0)
    );
    assert_eq!(
        parse_start_seconds("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=inf&start=45"),
        Some(45.0)
    );
    assert_eq!(parse_time_value(&format!("{}h", "9".repeat(400))), None);
    assert_eq!(parse_time_value("10s20s"), None);
    assert_eq!(parse_time_value("-5"), None);
    assert_eq!(parse_time_value("inf"), None);
}

#[test]
fn normalize_rejects_invalid() {
    for bad in [
        "",
        "too-short",
        "dQw4w9WgXcQ extra",
        "https://example.com/watch?v=dQw4w9WgXcQ",
        "https://www.youtube.com/watch?v=short",
        "not a url",
        // 内部制御文字を含む URL は拒否する
        "https://www.youtube.com/watch?\tv=dQw4w9WgXcQ",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ\r\n&x=1",
    ] {
        assert_eq!(normalize_video_id(bad), None, "{bad}");
    }
    // 前後空白・末尾改行のみはトリムされて受理される
    assert_eq!(
        normalize_video_id("  https://www.youtube.com/watch?v=dQw4w9WgXcQ\n"),
        Some("dQw4w9WgXcQ".into())
    );
}
