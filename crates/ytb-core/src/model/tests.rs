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

#[test]
fn service_capabilities_and_media_channel_keys_roundtrip() {
    let yt_caps = ServiceKind::YouTube.capabilities();
    assert!(yt_caps.supports_po_token);
    assert!(yt_caps.supports_sponsorblock);
    assert!(yt_caps.supports_shorts);
    assert!(yt_caps.supports_innertube_related);
    assert!(yt_caps.supports_video_desc_resolve);
    assert!(yt_caps.supports_live_prefetch);
    assert_eq!(ServiceKind::YouTube.as_str(), "youtube");
    assert_eq!(ServiceKind::YouTube.display_name(), "YouTube");

    let tw_caps = ServiceKind::Twitch.capabilities();
    assert!(!tw_caps.supports_po_token);
    assert!(!tw_caps.supports_sponsorblock);
    assert!(!tw_caps.supports_shorts);
    assert!(!tw_caps.supports_innertube_related);
    assert!(!tw_caps.supports_video_desc_resolve);
    assert!(!tw_caps.supports_live_prefetch);
    assert_eq!(ServiceKind::Twitch.as_str(), "twitch");
    assert_eq!(ServiceKind::Twitch.display_name(), "Twitch");

    let yt = MediaId::parse("dQw4w9WgXcQ").unwrap();
    assert_eq!(yt.service(), ServiceKind::YouTube);
    assert!(!yt.is_live_id());
    assert_eq!(
        yt.watch_url(),
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
    );
    assert_eq!(yt.to_string(), "dQw4w9WgXcQ");

    let live = MediaId::parse("tw:live:shroud").unwrap();
    assert_eq!(live.service(), ServiceKind::Twitch);
    assert!(live.is_live_id());
    assert_eq!(live.watch_url(), "https://www.twitch.tv/shroud");
    assert_eq!(live.to_string(), "tw:live:shroud");

    let vod = MediaId::parse("tw:vod:123456789").unwrap();
    assert_eq!(vod.service(), ServiceKind::Twitch);
    assert!(!vod.is_live_id());
    assert_eq!(vod.watch_url(), "https://www.twitch.tv/videos/123456789");
    assert_eq!(vod.to_string(), "tw:vod:123456789");

    let clip = MediaId::parse("tw:clip:FunSlug-abc123_XYZ").unwrap();
    assert_eq!(clip.service(), ServiceKind::Twitch);
    assert!(!clip.is_live_id());
    assert_eq!(
        clip.watch_url(),
        "https://clips.twitch.tv/FunSlug-abc123_XYZ"
    );
    assert_eq!(clip.to_string(), "tw:clip:FunSlug-abc123_XYZ");

    for bad_media in [
        "",
        "tw:live:",
        "tw:live:Shroud",
        "tw:live:settings",
        "tw:live:bad-char",
        "tw:vod:",
        "tw:vod:abc",
        "tw:clip:",
        "tw:clip:bad/slug",
        "tw:unknown:123",
    ] {
        assert!(!is_valid_media_id(bad_media), "should reject {bad_media}");
    }

    assert_eq!(
        ChannelKey::parse("UCuAXFkgsw1L7xaCfnd5JJOw")
            .unwrap()
            .service(),
        ServiceKind::YouTube
    );
    assert_eq!(
        ChannelKey::parse("tw:u:37402112").unwrap().service(),
        ServiceKind::Twitch
    );
    assert_eq!(
        ChannelKey::parse("tw:l:shroud").unwrap().service(),
        ServiceKind::Twitch
    );
    for bad_ch in [
        "tw:u:",
        "tw:u:notdigits",
        "tw:l:",
        "tw:l:Shroud",
        "tw:l:SETTINGS",
        "tw:l:foo-bar",
    ] {
        assert!(!is_valid_channel_key(bad_ch), "should reject {bad_ch}");
    }
}

#[test]
fn parse_twitch_url_matches_ytb_player_rules_and_start_time() {
    for (url, expected) in [
        ("https://twitch.tv/shroud", "tw:live:shroud"),
        ("https://www.twitch.tv/Shroud", "tw:live:shroud"),
        ("https://m.twitch.tv/shroud/", "tw:live:shroud"),
        (
            "https://www.twitch.tv/foo_bar123?referrer=raid",
            "tw:live:foo_bar123",
        ),
        ("https://twitch.tv/videos/123456789", "tw:vod:123456789"),
        (
            "https://www.twitch.tv/videos/123456789/",
            "tw:vod:123456789",
        ),
        (
            "https://m.twitch.tv/videos/987654321?t=0h10m0s",
            "tw:vod:987654321",
        ),
        (
            "https://www.twitch.tv/shroud/clip/FunSlug-abc123_XYZ",
            "tw:clip:FunSlug-abc123_XYZ",
        ),
        (
            "https://m.twitch.tv/shroud/clip/FunSlug-abc123_XYZ/",
            "tw:clip:FunSlug-abc123_XYZ",
        ),
        (
            "https://clips.twitch.tv/FunSlug-abc123_XYZ",
            "tw:clip:FunSlug-abc123_XYZ",
        ),
        (
            "https://clips.twitch.tv/FunSlug-abc123_XYZ/?range=7d",
            "tw:clip:FunSlug-abc123_XYZ",
        ),
        ("https://www.twitch.tv:443/shroud", "tw:live:shroud"),
        ("http://www.twitch.tv/shroud", "tw:live:shroud"),
    ] {
        let got = parse_twitch_url(url).unwrap_or_else(|| panic!("expected valid: {url}"));
        assert_eq!(got.to_string(), expected, "url={url}");
        assert_eq!(MediaId::parse_url(url).unwrap(), got, "url={url}");
    }

    for rejected in [
        "https://www.twitch.tv/",
        "https://www.twitch.tv",
        "https://www.twitch.tv/directory",
        "https://www.twitch.tv/directory/",
        "https://www.twitch.tv/directory/following",
        "https://www.twitch.tv/downloads",
        "https://www.twitch.tv/settings",
        "https://www.twitch.tv/search",
        "https://www.twitch.tv/subscriptions",
        "https://www.twitch.tv/inventory",
        "https://www.twitch.tv/wallet",
        "https://www.twitch.tv/drops",
        "https://www.twitch.tv/drops/campaigns",
        "https://www.twitch.tv/p/about",
        "https://www.twitch.tv/u/someone/profile",
        "https://www.twitch.tv/popout/shroud/chat",
        "https://www.twitch.tv/videos",
        "https://www.twitch.tv/videos/",
        "https://www.twitch.tv/videos/notdigits",
        "https://www.twitch.tv/shroud/clip",
        "https://www.twitch.tv/shroud/clip/",
        "https://www.twitch.tv/shroud/clip/slug/extra",
        "https://www.twitch.tv/shroud/videos",
        "https://www.twitch.tv/shroud/about",
        "https://www.twitch.tv/p/clip/slug",
        "https://www.twitch.tv/SETTINGS",
        "https://clips.twitch.tv/",
        "https://clips.twitch.tv/embed",
        "https://clips.twitch.tv/Embed?clip=abc",
        "https://clips.twitch.tv/create",
        "https://clips.twitch.tv/slug/extra",
        "https://www.twitch.tv/shroud//",
        "https://www.twitch.tv//shroud",
        "https://evil-twitch.tv/shroud",
        "https://twitch.tv.evil/shroud",
        "https://clips.twitch.tv.evil/slug",
        "https://dashboard.twitch.tv/u/foo",
        "ftp://www.twitch.tv/shroud",
        "https://evil.example\\.twitch.tv/shroud",
        "https://www.twitch.tv/shroud\n",
        "https://www.twitch.tv/shroud\r\n",
        "https://www.twitch.tv/shroud\0",
        "https://www.twitch.tv/shroud?a=1\tb=2",
        "https://user@www.twitch.tv/shroud",
        "https://user:pass@clips.twitch.tv/slug",
        "https://www.twitch.tv:/shroud",
        "https://www.twitch.tv:abc/shroud",
        "https://www.twitch.tv:0/shroud",
        "https://www.twitch.tv:65536/shroud",
        "https://www.twitch.tv:99999/shroud",
    ] {
        assert_eq!(
            parse_twitch_url(rejected),
            None,
            "expected rejected: {rejected}"
        );
    }

    assert_eq!(
        parse_twitch_start_seconds("https://www.twitch.tv/videos/123456?t=1h2m3s"),
        Some(3723.0)
    );
    assert_eq!(
        parse_twitch_start_seconds("  https://www.twitch.tv/videos/123456?t=1h2m3s  "),
        Some(3723.0)
    );
    assert_eq!(
        parse_start_seconds("https://www.twitch.tv/videos/123456?t=1h2m3s"),
        Some(3723.0)
    );
    assert_eq!(
        parse_twitch_start_seconds("https://www.twitch.tv/videos/123456?t=bad"),
        None
    );
    assert_eq!(
        parse_twitch_start_seconds("https://www.twitch.tv/shroud?t=30s"),
        None
    );
    assert_eq!(
        parse_twitch_start_seconds("https://www.twitch.tv/videos/123456?t=10s\n"),
        None
    );
}

#[test]
fn thumbnail_allowlist_accepts_twitch_cdns_and_blocks_spoofs() {
    for ok in [
        "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-320x180.jpg",
        "https://clips-media-assets2.twitch.tv/12345-preview-480x272.jpg",
        "https://vod-secure.twitch.tv/thumb/thumb0-320x180.jpg",
    ] {
        assert!(is_allowed_thumbnail_url(ok), "should allow: {ok}");
    }
    for bad in [
        "http://static-cdn.jtvnw.net/a.jpg",
        "https://user:pass@static-cdn.jtvnw.net/a.jpg",
        "https://:@static-cdn.jtvnw.net/a.jpg",
        "https://static-cdn.jtvnw.net:8443/a.jpg",
        "https://clips-media-assets2.twitch.tv:80/a.jpg",
        "https://vod-secure.twitch.tv.evil.example/a.jpg",
        "https://sub.static-cdn.jtvnw.net/a.jpg",
        "https://twitch.tv/avatar.jpg",
        "https://static-cdn.jtvnw.net/a.jpg\n",
    ] {
        assert!(!is_allowed_thumbnail_url(bad), "should reject: {bad}");
    }
}

#[test]
fn twitch_id_length_limits_and_fallback_title_helpers() {
    let login_ok = "a".repeat(MAX_TWITCH_LOGIN_LEN);
    let login_ng = "a".repeat(MAX_TWITCH_LOGIN_LEN + 1);
    assert!(is_valid_media_id(&format!("tw:live:{login_ok}")));
    assert!(!is_valid_media_id(&format!("tw:live:{login_ng}")));
    assert!(is_valid_channel_key(&format!("tw:l:{login_ok}")));
    assert!(!is_valid_channel_key(&format!("tw:l:{login_ng}")));
    assert!(parse_twitch_url(&format!("https://www.twitch.tv/{login_ok}")).is_some());
    assert!(parse_twitch_url(&format!("https://www.twitch.tv/{login_ng}")).is_none());

    let num_ok = "1".repeat(MAX_TWITCH_NUMERIC_ID_LEN);
    let num_ng = "1".repeat(MAX_TWITCH_NUMERIC_ID_LEN + 1);
    assert!(is_valid_media_id(&format!("tw:vod:{num_ok}")));
    assert!(!is_valid_media_id(&format!("tw:vod:{num_ng}")));
    assert!(is_valid_channel_key(&format!("tw:u:{num_ok}")));
    assert!(!is_valid_channel_key(&format!("tw:u:{num_ng}")));

    let clip_ok = "c".repeat(MAX_TWITCH_CLIP_SLUG_LEN);
    let clip_ng = "c".repeat(MAX_TWITCH_CLIP_SLUG_LEN + 1);
    assert!(is_valid_media_id(&format!("tw:clip:{clip_ok}")));
    assert!(!is_valid_media_id(&format!("tw:clip:{clip_ng}")));
    assert!(parse_twitch_url(&format!("https://clips.twitch.tv/{clip_ok}")).is_some());
    assert!(parse_twitch_url(&format!("https://clips.twitch.tv/{clip_ng}")).is_none());

    assert!(is_twitch_fallback_title("tw:live:shroud", "shroud"));
    assert!(is_twitch_fallback_title("tw:live:shroud", "Shroud"));
    assert_eq!(
        sanitize_media_title_for_video("tw:live:shroud", "shroud"),
        ""
    );
    assert_eq!(
        sanitize_media_title_for_video("tw:vod:123456789", "123456789"),
        ""
    );
    assert_eq!(
        sanitize_media_title_for_video("tw:clip:FunSlug-1", "FunSlug-1"),
        ""
    );
    assert_eq!(
        sanitize_media_title_for_video("tw:vod:123456789", "Real VOD Title"),
        "Real VOD Title"
    );
    assert_eq!(
        sanitize_media_title_for_video("jNQXAC9IVRw", "watch?v=jNQXAC9IVRw"),
        ""
    );
    assert_eq!(
        sanitize_media_title_for_video("jNQXAC9IVRw", "Me at the zoo"),
        "Me at the zoo"
    );
}

#[test]
fn parse_twitch_channel_ref_accepts_about_and_videos_only_for_channel_ref() {
    assert_eq!(
        parse_twitch_channel_ref("https://www.twitch.tv/Shroud/about"),
        Some(TwitchChannelRef::Login("shroud".to_string()))
    );
    assert_eq!(
        parse_twitch_channel_ref("https://twitch.tv/shroud/videos/"),
        Some(TwitchChannelRef::Login("shroud".to_string()))
    );
    assert_eq!(
        parse_twitch_channel_ref("https://m.twitch.tv/shroud/about?referrer=x"),
        Some(TwitchChannelRef::Login("shroud".to_string()))
    );
    assert_eq!(
        parse_twitch_channel_ref("https://www.twitch.tv/shroud/about/extra"),
        None
    );
    assert_eq!(
        parse_twitch_channel_ref("https://www.twitch.tv/directory/about"),
        None
    );
    assert_eq!(
        parse_twitch_channel_ref("https://www.twitch.tv/videos/123456789"),
        None
    );
    // 再生対象パーサ parse_twitch_url には /about・/videos を混入させない
    assert!(parse_twitch_url("https://www.twitch.tv/shroud/about").is_none());
    assert!(parse_twitch_url("https://www.twitch.tv/shroud/videos").is_none());
}

/// P1-MODEL-01: PlayerBackend の kebab-case serde 往復と PlayerState.backend 既定値互換性。
#[test]
fn p1_model_01_player_backend_serde_and_state_default() {
    assert_eq!(
        serde_json::to_string(&PlayerBackend::Mpv).unwrap(),
        r#""mpv""#
    );
    assert_eq!(
        serde_json::to_string(&PlayerBackend::YtbPlayer).unwrap(),
        r#""ytb-player""#
    );
    assert_eq!(
        serde_json::from_str::<PlayerBackend>(r#""mpv""#).unwrap(),
        PlayerBackend::Mpv
    );
    assert_eq!(
        serde_json::from_str::<PlayerBackend>(r#""ytb-player""#).unwrap(),
        PlayerBackend::YtbPlayer
    );
    assert_eq!(PlayerBackend::Mpv.log_prefix(), "mpv-");
    assert_eq!(PlayerBackend::YtbPlayer.log_prefix(), "ytb-player-");

    let legacy_json = serde_json::json!({
        "instanceId": 1,
        "videoId": "dQw4w9WgXcQ",
        "pause": false,
        "position": 10.0,
        "duration": 120.0,
        "fps": 30.0,
        "state": "playing",
        "volume": 80.0,
        "speed": 1.0,
        "mediaTitle": "test",
        "format": "best",
        "audioDevice": "auto",
        "subTracks": [],
        "sid": "no"
    });
    let st: PlayerState = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(st.backend, PlayerBackend::YtbPlayer);
}
