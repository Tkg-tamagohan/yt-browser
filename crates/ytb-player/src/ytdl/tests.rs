use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::subtitle::MAX_SUBTITLE_TRACKS;

use super::manifest::validate_resolved_manifest_urls;
#[cfg(windows)]
use super::process::CREATE_NO_WINDOW;
#[cfg(unix)]
use super::process::{configure_child_command, ChildProcessTreeGuard};
use super::process::{
    extract_ytdl_diagnostics, wait_for_child_exit, YtdlExecLimits, DEFAULT_MAX_YTDL_STDERR_BYTES,
    DEFAULT_MAX_YTDL_STDOUT_BYTES, DEFAULT_YTDL_TIMEOUT,
};
use super::{
    expand_ytdl_raw_options, parse_stream_manifest, redact_ytdl_sensitive_text, CancelToken,
    StreamResolver, YtdlOptions, YtdlResolver,
};

#[test]
fn p3_ytdl_001_raw_options_expand_extractor_args_and_verbose() {
    assert_eq!(
        expand_ytdl_raw_options("extractor-args=youtube:po_token=TOKEN_VALUE"),
        vec![
            "--extractor-args".to_string(),
            "youtube:po_token=TOKEN_VALUE".to_string()
        ]
    );
    assert_eq!(expand_ytdl_raw_options("verbose="), vec!["--verbose"]);
    assert_eq!(
        expand_ytdl_raw_options("cookies=C:\\\\tmp\\\\cookies.txt,extractor-args=youtube:x=1"),
        vec![
            "--cookies",
            "C:\\tmp\\cookies.txt",
            "--extractor-args",
            "youtube:x=1"
        ]
    );
}

#[test]
fn p3_ytdl_002_requested_formats_become_separated_manifest() {
    let json = serde_json::json!({
        "title": "video title",
        "duration": 12.5,
        "format_id": "137+140",
        "http_headers": {"User-Agent": "UA"},
        "requested_formats": [
            {
                "url": "https://video.example/expire=10?x=1",
                "format_id": "137",
                "protocol": "https",
                "ext": "mp4",
                "vcodec": "avc1",
                "acodec": "none",
                "width": 1920,
                "height": 1080,
                "fps": 30.0,
                "http_headers": {"User-Agent": "UA", "X-Test": "video"}
            },
            {
                "url": "https://audio.example/?expire=9",
                "format_id": "140",
                "protocol": "https",
                "ext": "m4a",
                "vcodec": "none",
                "acodec": "mp4a.40.2",
                "http_headers": {"User-Agent": "UA", "X-Test": "audio"}
            }
        ],
        "subtitles": {"en": [{"url": "https://caption.example/en.vtt", "ext": "vtt"}]},
        "automatic_captions": {"ja": [{"url": "https://caption.example/ja.vtt", "ext": "vtt"}]}
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&json).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=test",
        "bestvideo+bestaudio",
        vec!["--safe".to_string()],
    )
    .unwrap();
    assert_eq!(manifest.title, "video title");
    assert_eq!(manifest.selected_format_id, "137+140");
    assert_eq!(manifest.video.unwrap().height, Some(1080));
    assert_eq!(manifest.audio.unwrap().format_id, "140");
    assert_eq!(manifest.expires_at_unix, Some(9));
    assert_eq!(manifest.subtitles.len(), 2);
    assert!(manifest.subtitles.iter().any(|track| track.automatic));
}
#[test]
fn p3_sec_001_resolution_args_end_options_before_url() {
    let resolver = YtdlResolver::new(YtdlOptions::default());
    let args = resolver.resolution_args("https://youtu.be/-abc", "best");
    let separator = args.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(args[separator + 1], "https://youtu.be/-abc");
}

/// ytb-core が組み立てる `js-runtimes="deno:<path>"` 要素が、空白・カンマ・バックスラッシュ・
/// コロンを含む Windows パス（UNC 含む）でも 1 引数のまま `--js-runtimes` へ往復展開されること（Issue #513）。
#[test]
fn issue_513_raw_options_round_trip_js_runtimes_windows_paths() {
    let raw = r#"extractor-args=youtube:po_token=web.gvs+TOKEN,js-runtimes="deno:C:\Program Files\a,b\deno dir\deno.exe""#;
    assert_eq!(
        expand_ytdl_raw_options(raw),
        vec![
            "--extractor-args",
            "youtube:po_token=web.gvs+TOKEN",
            "--js-runtimes",
            r"deno:C:\Program Files\a,b\deno dir\deno.exe",
        ]
    );
    assert_eq!(
        expand_ytdl_raw_options(r#"js-runtimes="deno:\\server\share\x\,y\deno.exe""#),
        vec!["--js-runtimes", r"deno:\\server\share\x\,y\deno.exe"]
    );
    assert_eq!(
        expand_ytdl_raw_options(r#"js-runtimes="deno:/opt/deno dir/a,b:c/deno""#),
        vec!["--js-runtimes", "deno:/opt/deno dir/a,b:c/deno"]
    );

    // resolution_args でも 1 引数のまま URL 区切り `--` より前へ並ぶ
    let resolver = YtdlResolver::new(YtdlOptions {
        raw_options: vec![raw.to_string()],
        ..YtdlOptions::default()
    });
    let args = resolver.resolution_args("https://youtu.be/abc", "best");
    let pos = args.iter().position(|a| a == "--js-runtimes").unwrap();
    assert_eq!(
        args[pos + 1],
        r"deno:C:\Program Files\a,b\deno dir\deno.exe"
    );
    let separator = args.iter().position(|arg| arg == "--").unwrap();
    assert!(pos < separator);
}

#[test]
fn p3_sec_002_non_http_stream_manifest_is_rejected() {
    let json = serde_json::json!({
        "title": "bad", "duration": 1.0, "url": "file:///etc/passwd",
        "vcodec": "none", "acodec": "mp4a"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&json).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=test",
        "best",
        vec![],
    )
    .unwrap();
    assert!(validate_resolved_manifest_urls(&manifest).is_err());
}

#[test]
fn p9_ytdl_001_error_and_warning_lines_become_diagnostics() {
    let diagnostics = extract_ytdl_diagnostics(
        b"WARNING: unable to download\nERROR: [youtube] abc: Private video\nINFO: ignored\n",
    );
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].level, "warn");
    assert_eq!(diagnostics[0].text, "WARNING: unable to download\n");
    assert_eq!(diagnostics[1].level, "error");
    assert_eq!(diagnostics[1].text, "ERROR: [youtube] abc: Private video\n");
}

#[test]
fn p9_sec_ytdl_001_sensitive_query_and_header_values_are_redacted() {
    let redacted = redact_ytdl_sensitive_text(
        "ERROR: https://x.test/v?po_token=SECRET_TOKEN&id=1 Cookie: SESSION=SECRET authorization: Bearer SECRET",
    );
    assert!(!redacted.contains("SECRET_TOKEN"));
    assert!(!redacted.contains("SESSION=SECRET"));
    assert!(!redacted.contains("Bearer SECRET"));
    assert!(redacted.contains("po_token=<redacted>"));
}

#[test]
fn p9_sec_ytdl_002_quoted_dictionary_bearer_and_userinfo_values_are_redacted() {
    let quoted = redact_ytdl_sensitive_text("ERROR: po_token=\"SECRET\" id=1");
    assert_eq!(quoted, "ERROR: po_token=\"<redacted>\" id=1");

    let dictionary =
        redact_ytdl_sensitive_text("WARNING: {'Cookie': 'SID=SECRET; __Secure-1PSID=SECRET'}");
    assert_eq!(dictionary, "WARNING: {'Cookie': '<redacted>'}");

    let authorization =
        redact_ytdl_sensitive_text("ERROR: {\"Authorization\": \"Bearer ya29.SECRET\"}");
    assert_eq!(authorization, "ERROR: {\"Authorization\": \"<redacted>\"}");

    let userinfo =
        redact_ytdl_sensitive_text("ERROR: https://user:SECRET@proxy.example.com:8080/path");
    assert_eq!(
        userinfo,
        "ERROR: https://user:<redacted>@proxy.example.com:8080/path"
    );
}

#[test]
fn p9_sec_ytdl_003_diagnostic_reason_text_is_not_over_redacted() {
    let unauthorized = redact_ytdl_sensitive_text(
        "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video",
    );
    assert_eq!(
        unauthorized,
        "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video"
    );
    let po_token_notice =
        redact_ytdl_sensitive_text("WARNING: [youtube] abc123: GVS PO Token: fallback");
    assert_eq!(
        po_token_notice,
        "WARNING: [youtube] abc123: GVS PO Token: fallback"
    );
}

#[test]
fn p9_ytdl_002_auto_translated_captions_with_tlang_are_filtered_out() {
    let json = serde_json::json!({
        "title": "video",
        "duration": 10.0,
        "url": "https://video.example/v.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a",
        "subtitles": {
            "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
            "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
        },
        "automatic_captions": {
            "en-orig": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
            "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
            "ab": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=ab&fmt=vtt", "ext": "vtt"}],
            "zu": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=zu&fmt=vtt", "ext": "vtt"}]
        }
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&json).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=abc",
        "best",
        vec![],
    )
    .unwrap();
    let langs: Vec<(&str, bool)> = manifest
        .subtitles
        .iter()
        .map(|s| (s.language.as_str(), s.automatic))
        .collect();
    assert_eq!(
        langs,
        vec![
            ("ja", false),
            ("en", false),
            ("en", true),
            ("en-orig", true)
        ]
    );
}

#[test]
fn issue_439_parse_subtitles_matches_prefetch_order_and_filtering() {
    let json = serde_json::json!({
        "title": "video",
        "duration": 10.0,
        "url": "https://video.example/v.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a",
        "subtitles": {
            "": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=empty&fmt=vtt", "ext": "vtt"}],
            "es\n": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=es&fmt=vtt", "ext": "vtt"}],
            "de": [{"url": "", "ext": "vtt"}],
            "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=fr&fmt=vtt", "ext": "vtt"}],
            "en-US": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en-US&fmt=vtt", "ext": "vtt"}],
            "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
            "ja-JP": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja-JP&fmt=vtt", "ext": "vtt"}],
            "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
        },
        "automatic_captions": {
            "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=fr&fmt=vtt", "ext": "vtt"}],
            "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
            "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=ja&fmt=vtt", "ext": "vtt"}],
            "ko": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=&fmt=vtt", "ext": "vtt"}],
            "zh": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&TLANG=zh&fmt=vtt", "ext": "vtt"}],
            "ru": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang#frag", "ext": "vtt"}]
        }
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&json).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=abc",
        "best",
        vec![],
    )
    .unwrap();
    let langs: Vec<(&str, bool)> = manifest
        .subtitles
        .iter()
        .map(|s| (s.language.as_str(), s.automatic))
        .collect();
    assert_eq!(
        langs,
        vec![
            ("ja", false),
            ("ja-JP", false),
            ("en", false),
            ("en-US", false),
            ("fr", false),
            ("ja", true),
            ("en", true),
            ("fr", true),
        ]
    );
    let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
    let track_summary: Vec<(u64, &str, bool)> = tracks
        .iter()
        .map(|t| (t.id, t.language.as_str(), t.automatic))
        .collect();
    assert_eq!(
        track_summary,
        vec![
            (1, "ja", false),
            (2, "ja-JP", false),
            (3, "en", false),
            (4, "en-US", false),
            (5, "fr", false),
            (6, "ja", true),
            (7, "en", true),
            (8, "fr", true),
        ]
    );
}

#[test]
fn issue_439_parse_validate_and_tracks_fallback_and_ascii_key_order() {
    // 生の JSON 文字列で "en" を "EN" より先、さらに非 WebVTT の非 HTTP URL・不正ヘッダ・空ホストを混在させる
    let raw_json = r#"{
        "title": "video",
        "duration": 10.0,
        "url": "https://video.example/v.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a",
        "subtitles": {
            "live_chat": [
                {"url": "file:///unused-live-chat.json3", "ext": "json3", "http_headers": {"Bad Header": "x"}}
            ],
            "ja": [
                {"url": "file:///ja.srv3", "ext": "srv3"},
                {"url": "https://caption.example/ja-bad-hdr.vtt", "ext": "vtt", "http_headers": {"Bad Header": "x"}},
                {"url": "https://caption.example/ja-crlf.vtt", "ext": "vtt", "http_headers": {"X-Test": "bad\r\nval"}},
                {"url": "https://caption.example/ja-ok.vtt", "ext": "vtt", "http_headers": {"User-Agent": "ytb-test"}}
            ],
            "en": [
                {"url": "https://caption.example/en-lower.vtt", "ext": "vtt"}
            ],
            "EN": [
                {"url": "https://caption.example/EN-upper.vtt", "ext": "vtt"}
            ],
            "FR": [
                {"url": "https:///broken-upper.vtt", "ext": "vtt"}
            ],
            "fr": [
                {"url": "https://caption.example/fr-fallback.vtt", "ext": "vtt"}
            ],
            "de": [
                {"url": "https:///broken.vtt", "ext": "vtt"},
                {"url": "file:///de-local.vtt", "ext": "vtt"}
            ]
        }
    }"#;
    let manifest = parse_stream_manifest(
        raw_json.as_bytes(),
        "https://www.youtube.com/watch?v=abc",
        "best",
        vec![],
    )
    .unwrap();
    // parse_subtitles 段階で不正候補が個別除外済みのため loadfile 全体検証が成功する
    validate_resolved_manifest_urls(&manifest)
        .expect("正常な第 2 候補へのフォールバック後に検証通過すること");

    let manifest_summary: Vec<(&str, &str)> = manifest
        .subtitles
        .iter()
        .map(|s| (s.language.as_str(), s.url.as_str()))
        .collect();
    assert_eq!(
        manifest_summary,
        vec![
            ("ja", "https://caption.example/ja-ok.vtt"),
            // ASCII 辞書順（BTreeMap 相当）により "EN" が "en" より先勝ち採用されること
            ("EN", "https://caption.example/EN-upper.vtt"),
            // "FR" が空ホスト URL で全候補失敗した場合は "fr" へフォールバックすること（"de" 除外で ID ずれなし）
            ("fr", "https://caption.example/fr-fallback.vtt"),
        ]
    );

    let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
    let summary: Vec<(u64, &str)> = tracks.iter().map(|t| (t.id, t.language.as_str())).collect();
    assert_eq!(summary, vec![(1, "ja"), (2, "EN"), (3, "fr")]);

    // 空ホスト URL の動画本体は validate_resolved_manifest_urls で拒否されること
    let bad_host_video = serde_json::json!({
        "title": "bad",
        "duration": 1.0,
        "url": "https:///broken.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a"
    });
    let bad_manifest = parse_stream_manifest(
        serde_json::to_vec(&bad_host_video).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=bad",
        "best",
        vec![],
    )
    .unwrap();
    assert!(validate_resolved_manifest_urls(&bad_manifest).is_err());

    // 128 件を超える字幕言語が JSON に含まれても MAX_SUBTITLE_TRACKS で切り詰められること
    let mut many_subs = serde_json::Map::new();
    for idx in 0..(MAX_SUBTITLE_TRACKS + 10) {
        many_subs.insert(
            format!("lang-{idx:03}"),
            serde_json::json!([{
                "url": format!("https://caption.example/{idx}.vtt"),
                "ext": "vtt"
            }]),
        );
    }
    let many_json = serde_json::json!({
        "title": "many",
        "duration": 10.0,
        "url": "https://video.example/v.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a",
        "subtitles": many_subs
    });
    let many_manifest = parse_stream_manifest(
        serde_json::to_vec(&many_json).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=many",
        "best",
        vec![],
    )
    .unwrap();
    assert_eq!(many_manifest.subtitles.len(), MAX_SUBTITLE_TRACKS);
    assert_eq!(
        many_manifest.subtitles.first().unwrap().language,
        "lang-000"
    );
    assert_eq!(
        many_manifest.subtitles.last().unwrap().language,
        format!("lang-{:03}", MAX_SUBTITLE_TRACKS - 1)
    );
}

#[test]
fn live_01_stream_manifest_derives_is_live_from_ytdlp_metadata() {
    // 1. DVR 窓尺（duration > 0）があっても is_live == true ならライブ扱い
    let dvr_live = serde_json::json!({
        "title": "DVR Live",
        "duration": 7200.0,
        "is_live": true,
        "url": "https://manifest.example/live.m3u8",
        "vcodec": "avc1",
        "acodec": "mp4a"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&dvr_live).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=live1",
        "best",
        vec![],
    )
    .unwrap();
    assert!(manifest.is_live);

    // 2. is_live フィールドがなくても live_status == "is_live" ならライブ扱い
    let status_live = serde_json::json!({
        "title": "Status Live",
        "duration": 3600.0,
        "live_status": "is_live",
        "url": "https://manifest.example/live2.m3u8",
        "vcodec": "avc1",
        "acodec": "mp4a"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&status_live).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=live2",
        "best",
        vec![],
    )
    .unwrap();
    assert!(manifest.is_live);

    // 3. 明示的に was_live / is_live=false なら duration=0 でも非ライブ
    let was_live = serde_json::json!({
        "title": "Archive",
        "duration": 0.0,
        "is_live": false,
        "live_status": "was_live",
        "url": "https://video.example/vod.mp4",
        "vcodec": "avc1",
        "acodec": "mp4a"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&was_live).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=vod1",
        "best",
        vec![],
    )
    .unwrap();
    assert!(!manifest.is_live);

    // 4. 両者未指定時は duration_seconds <= 0.0 へフォールバック
    let fallback_live = serde_json::json!({
        "title": "Unknown Duration",
        "url": "https://manifest.example/live3.m3u8",
        "vcodec": "avc1",
        "acodec": "mp4a"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&fallback_live).unwrap().as_slice(),
        "https://www.youtube.com/watch?v=live3",
        "best",
        vec![],
    )
    .unwrap();
    assert!(manifest.is_live);
}

#[test]
fn twitch_manifest_01_accepts_codeless_single_url_and_rejects_explicit_none() {
    let url = "https://production.assets.clips.twitchcdn.net/sample-clip.mp4";

    // 1. vcodec / acodec 双方がキー欠落の単一 URL（Twitch クリップ形式）は muxed 受理
    let both_missing = serde_json::json!({
        "title": "Clip Missing Codecs",
        "duration": 30.0,
        "url": url,
        "ext": "mp4"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&both_missing).unwrap().as_slice(),
        "https://clips.twitch.tv/SampleSlug",
        "best",
        vec![],
    )
    .expect("both missing codecs accepted");
    assert!(!manifest.is_live);
    assert_eq!(manifest.video.as_ref().map(|s| s.url.as_str()), Some(url));
    assert_eq!(manifest.audio.as_ref().map(|s| s.url.as_str()), Some(url));

    // 2. vcodec / acodec 双方が null も muxed 受理
    let both_null = serde_json::json!({
        "title": "Clip Null Codecs",
        "duration": 15.0,
        "url": url,
        "vcodec": null,
        "acodec": null
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&both_null).unwrap().as_slice(),
        "https://www.twitch.tv/streamer/clip/SampleSlug",
        "best",
        vec![],
    )
    .expect("both null codecs accepted");
    assert_eq!(manifest.video.as_ref().map(|s| s.url.as_str()), Some(url));
    assert_eq!(manifest.audio.as_ref().map(|s| s.url.as_str()), Some(url));

    // 3. 片方欠落・片方 null も muxed 受理
    let mixed_missing_null = serde_json::json!({
        "title": "Clip Mixed Missing And Null",
        "duration": 12.0,
        "url": url,
        "acodec": null
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&mixed_missing_null).unwrap().as_slice(),
        "https://clips.twitch.tv/SampleSlug",
        "best",
        vec![],
    )
    .expect("mixed missing and null accepted");
    assert!(manifest.video.is_some() && manifest.audio.is_some());

    // 4. Twitch VOD ストーリーボード（vcodec="none", acodec="none"）や片側 "none"/空文字は拒否
    for rejected in [
        serde_json::json!({
            "title": "Storyboard sb0",
            "format_id": "sb0",
            "duration": 3600.0,
            "url": "https://vod-storyboards.twitch.tv/sample.mhtml",
            "vcodec": "none",
            "acodec": "none"
        }),
        serde_json::json!({
            "title": "Video none and audio null",
            "duration": 10.0,
            "url": url,
            "vcodec": "none",
            "acodec": null
        }),
        serde_json::json!({
            "title": "Video missing and audio none",
            "duration": 10.0,
            "url": url,
            "acodec": "none"
        }),
        serde_json::json!({
            "title": "Empty string codecs",
            "duration": 10.0,
            "url": url,
            "vcodec": "",
            "acodec": ""
        }),
        serde_json::json!({
            "title": "requested_formats without codecs must not be inferred as muxed",
            "duration": 10.0,
            "requested_formats": [
                { "url": url, "vcodec": null, "acodec": null }
            ]
        }),
    ] {
        assert!(
            parse_stream_manifest(
                serde_json::to_vec(&rejected).unwrap().as_slice(),
                "https://www.twitch.tv/videos/123456",
                "best",
                vec![],
            )
            .is_err(),
            "拒否されるべき JSON が受理されました: {rejected}"
        );
    }

    // 5. Audio_Only（vcodec="none", acodec="mp4a.40.2"）は音声のみとして維持
    let audio_only = serde_json::json!({
        "title": "Twitch Audio Only",
        "format_id": "Audio_Only",
        "duration": 0.0,
        "is_live": true,
        "url": "https://video-weaver.example/audio.m3u8",
        "vcodec": "none",
        "acodec": "mp4a.40.2"
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&audio_only).unwrap().as_slice(),
        "https://www.twitch.tv/streamer",
        "Audio_Only",
        vec![],
    )
    .expect("audio only accepted");
    assert!(manifest.video.is_none());
    assert!(manifest.audio.is_some());
    assert!(manifest.is_live);

    // 6. 映像のみ（vcodec 有効・acodec=null）は video のみとして維持
    let video_only = serde_json::json!({
        "title": "Video Only",
        "duration": 60.0,
        "url": url,
        "vcodec": "avc1.640028",
        "acodec": null
    });
    let manifest = parse_stream_manifest(
        serde_json::to_vec(&video_only).unwrap().as_slice(),
        "https://www.twitch.tv/videos/123456",
        "bestvideo",
        vec![],
    )
    .expect("video only accepted");
    assert!(manifest.video.is_some());
    assert!(manifest.audio.is_none());
}

#[test]
fn cancel_token_wakes_waiters_immediately_and_supports_external_atomic() {
    let token = CancelToken::new();
    assert!(!token.is_cancelled());
    assert!(!token.wait_timeout(Duration::from_millis(15)));

    let trigger = token.clone();
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        trigger.cancel();
    });
    assert!(token.wait_timeout(Duration::from_secs(2)));
    assert!(token.is_cancelled());
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "CancelToken::cancel() で Condvar 待機が即起床すること"
    );
    handle.join().unwrap();

    // 既にキャンセル済みなら wait_cancelled は即座に戻る
    token.wait_cancelled();

    // 外部 Arc<AtomicBool> ラップ時も cancel 反映を検知して起床できる
    let external = Arc::new(AtomicBool::new(false));
    let wrapped = CancelToken::from_atomic(Arc::clone(&external));
    let ext_trigger = Arc::clone(&external);
    let ext_handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        ext_trigger.store(true, Ordering::Release);
    });
    assert!(wrapped.wait_timeout(Duration::from_secs(2)));
    assert!(wrapped.is_cancelled());
    assert!(Arc::ptr_eq(&wrapped.as_atomic(), &external));
    ext_handle.join().unwrap();
}

#[test]
fn ytdl_resolver_pre_cancelled_token_returns_before_spawning() {
    let token = CancelToken::new();
    token.cancel();
    let resolver = YtdlResolver::with_cancel_token(
        YtdlOptions {
            enabled: true,
            executable: "nonexistent-yt-dlp-binary-for-cancel-test".to_string(),
            ..YtdlOptions::default()
        },
        token,
    );
    let err = resolver
        .resolve("https://www.youtube.com/watch?v=test", "best")
        .unwrap_err();
    assert!(
        err.to_string().contains("キャンセル"),
        "事前キャンセル時はプロセス起動せずキャンセルエラーになること: {err}"
    );
}

#[test]
fn wait_for_child_exit_completes_with_wait_and_cancels_promptly() {
    // 1. キャンセルなし経路（child.wait() 直接待機）
    #[cfg(windows)]
    let mut quick_child = Command::new("cmd")
        .args(["/C", "exit", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("quick child spawn");
    #[cfg(not(windows))]
    let mut quick_child = Command::new("true")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("quick child spawn");
    let open_pipes = AtomicUsize::new(0);
    let status = wait_for_child_exit(&mut quick_child, &open_pipes, None).expect("child wait");
    assert!(status.success());

    // 2. CancelToken 経路での即座のキャンセル・プロセス終了
    #[cfg(windows)]
    let mut slow_child = Command::new("ping")
        .args(["-n", "10", "127.0.0.1"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("slow child spawn");
    #[cfg(not(windows))]
    let mut slow_child = Command::new("sleep")
        .arg("10")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("slow child spawn");
    let token = CancelToken::new();
    let cancel_trigger = token.clone();
    let cancel_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        cancel_trigger.cancel();
    });
    let started = Instant::now();
    let slow_open_pipes = AtomicUsize::new(2);
    let err = wait_for_child_exit(&mut slow_child, &slow_open_pipes, Some(&token)).unwrap_err();
    cancel_thread.join().unwrap();
    assert!(err.to_string().contains("キャンセル"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "CancelToken で長時間プロセスが即座に打ち切られること"
    );
}

#[cfg(windows)]
fn write_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    std::fs::write(&path, format!("@echo off\r\n{body}\r\n")).expect("write cmd script");
    path
}

#[cfg(unix)]
fn write_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("{name}.sh"));
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write sh script");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod");
    path
}

#[test]
fn pm06_resolve_times_out_and_terminates_hanging_child() {
    assert_eq!(DEFAULT_YTDL_TIMEOUT, Duration::from_secs(30));
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(windows)]
    let script = write_test_script(dir.path(), "hang", "ping -n 30 127.0.0.1 >nul");
    #[cfg(unix)]
    let script = write_test_script(dir.path(), "hang", "sleep 30");

    let resolver = YtdlResolver::with_limits_for_test(
        YtdlOptions {
            enabled: true,
            executable: script.to_string_lossy().into_owned(),
            ..YtdlOptions::default()
        },
        YtdlExecLimits {
            timeout: Duration::from_millis(300),
            ..YtdlExecLimits::default()
        },
    );
    let started = Instant::now();
    let err = resolver
        .resolve("https://www.youtube.com/watch?v=timeout", "best")
        .unwrap_err();
    assert!(
        err.to_string().contains("タイムアウト"),
        "タイムアウト時は専用エラーを返すこと: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "タイムアウト後に長時間プロセスを終了させること: {:?}",
        started.elapsed()
    );
}

#[test]
fn pm06_resolve_rejects_oversized_stdout_without_unbounded_alloc() {
    assert_eq!(DEFAULT_MAX_YTDL_STDOUT_BYTES, 16 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_YTDL_STDERR_BYTES, 1024 * 1024);
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(windows)]
    let script = write_test_script(
        dir.path(),
        "oversize",
        "for /L %%i in (1,1,2000) do echo 0123456789012345678901234567890123456789012345678901234567890123456789",
    );
    #[cfg(unix)]
    let script = write_test_script(
        dir.path(),
        "oversize",
        "i=0; while [ $i -lt 2000 ]; do echo 0123456789012345678901234567890123456789012345678901234567890123456789; i=$((i+1)); done",
    );

    let resolver = YtdlResolver::with_limits_for_test(
        YtdlOptions {
            enabled: true,
            executable: script.to_string_lossy().into_owned(),
            ..YtdlOptions::default()
        },
        YtdlExecLimits {
            timeout: Duration::from_secs(10),
            max_stdout_bytes: 32 * 1024,
            ..YtdlExecLimits::default()
        },
    );
    let err = resolver
        .resolve("https://www.youtube.com/watch?v=oversize", "best")
        .unwrap_err();
    assert!(
        err.to_string().contains("上限サイズ"),
        "stdout 上限超過時は上限エラーで拒否すること: {err}"
    );
}

#[cfg(windows)]
fn is_windows_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: 対象 PID の終了確認のみを最小権限で問い合わせる。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: 直前の Win32 API エラーコード取得のみで副作用はない。
        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return false;
        }
        panic!("OpenProcess(pid={pid}) が想定外エラーで失敗しました: win32_error={err}");
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` は有効なプロセスハンドル、`&mut exit_code` は有効な書き込み先。
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    // SAFETY: `handle` は直前の `OpenProcess` で取得したローカル所有ハンドルで 1 回だけ閉じる。
    unsafe {
        CloseHandle(handle);
    }
    ok != 0 && exit_code == STILL_ACTIVE as u32
}

#[cfg(windows)]
struct WindowsKillProcessOnDrop(u32);

#[cfg(windows)]
impl Drop for WindowsKillProcessOnDrop {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };

        if !is_windows_pid_alive(self.0) {
            return;
        }
        // SAFETY: テスト失敗時に残留したテスト用孫プロセスのみを終了させる後片付け。
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, self.0) };
        if !handle.is_null() {
            // SAFETY: `handle` は直前の `OpenProcess` で取得した有効なローカル所有ハンドル。
            unsafe {
                let _ = TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
        }
    }
}

#[cfg(unix)]
struct UnixKillGroupOnDrop(u32);

#[cfg(unix)]
impl Drop for UnixKillGroupOnDrop {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn is_unix_pid_alive(pid: u32) -> bool {
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !alive {
        return false;
    }
    // Linux/macOS で回収待ちゾンビ（Z）を生存と誤判定しないように状態を確認する。
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stat = String::from_utf8_lossy(&out.stdout);
            let trimmed = stat.trim();
            !trimmed.is_empty() && !trimmed.starts_with('Z')
        }
        _ => true,
    }
}

#[test]
fn pm06_resolve_does_not_hang_when_grandchild_holds_stdout_pipe() {
    #[cfg(windows)]
    if let Some(pid_file) = std::env::var_os("YTB_PM06_GRANDCHILD_PID_FILE") {
        // 親側 Job Object による孫プロセス終了を検証するため、ここでは意図的に wait せず
        // stdout パイプを保持させたまま即座に終了する。
        #[allow(clippy::zombie_processes)]
        let grandchild = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn grandchild ping");
        let pid_path = std::path::PathBuf::from(pid_file);
        let tmp_path = pid_path.with_extension("pid.tmp");
        std::fs::write(&tmp_path, grandchild.id().to_string()).expect("write tmp pid");
        std::fs::rename(&tmp_path, &pid_path).expect("rename pid");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(windows)]
    let pid_path = dir.path().join("grandchild.pid");
    #[cfg(windows)]
    let script = {
        let exe = std::env::current_exe().expect("current_exe");
        // PowerShell 起動遅延や CI 負荷でタイムアウト判定がぶれないよう、テスト実行体経由で
        // stdout パイプを継承した孫プロセスを起動し、PID 書き出し完了後に親を終了させる。
        let exe_cmd = exe.to_string_lossy().replace('%', "%%");
        let pid_cmd = pid_path.to_string_lossy().replace('%', "%%");
        write_test_script(
            dir.path(),
            "grandchild",
            &format!(
                "set \"YTB_PM06_GRANDCHILD_PID_FILE={pid_cmd}\"\r\n\
                 \"{exe_cmd}\" --exact ytdl::tests::pm06_resolve_does_not_hang_when_grandchild_holds_stdout_pipe --nocapture\r\n\
                 exit /b 0"
            ),
        )
    };
    #[cfg(unix)]
    let script = write_test_script(dir.path(), "grandchild", "sleep 30 &\nexit 0");

    let resolver = YtdlResolver::with_limits_for_test(
        YtdlOptions {
            enabled: true,
            executable: script.to_string_lossy().into_owned(),
            ..YtdlOptions::default()
        },
        YtdlExecLimits {
            timeout: Duration::from_secs(10),
            pipe_join_timeout: Duration::from_millis(300),
            ..YtdlExecLimits::default()
        },
    );
    let started = Instant::now();
    let err = resolver
        .resolve("https://www.youtube.com/watch?v=grandchild", "best")
        .unwrap_err();
    assert!(
        err.to_string().contains("タイムアウト"),
        "孫プロセスが stdout を保持しても有界タイムアウトで打ち切ること: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "孫プロセスによるハングを起こさないこと: {:?}",
        started.elapsed()
    );
    #[cfg(windows)]
    {
        let grandchild_pid: u32 = std::fs::read_to_string(&pid_path)
            .expect("孫プロセス PID ファイルが作成されていること")
            .trim()
            .parse()
            .expect("孫プロセス PID を数値解析できること");
        let _cleanup = WindowsKillProcessOnDrop(grandchild_pid);
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while is_windows_pid_alive(grandchild_pid) {
            assert!(
                Instant::now() < exit_deadline,
                "タイムアウト終了後に孫プロセスが生存したままです: pid={grandchild_pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
#[test]
fn pm06_unix_terminate_kills_process_group_and_keeps_caller_alive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_path = dir.path().join("grandchild.pid");
    let script = write_test_script(
        dir.path(),
        "pg_grandchild",
        "sleep 30 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > \"$1.tmp\"\nmv \"$1.tmp\" \"$1\"\nsleep 30",
    );

    let mut command = Command::new(&script);
    command
        .arg(&pid_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_child_command(&mut command);

    let mut tree_guard = ChildProcessTreeGuard::prepare();
    let mut child = command.spawn().expect("spawn pg_grandchild");
    let _cleanup = UnixKillGroupOnDrop(child.id());
    tree_guard.attach(&child);

    let read_deadline = Instant::now() + Duration::from_secs(5);
    let grandchild_pid: u32 = loop {
        if let Ok(content) = std::fs::read_to_string(&pid_path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                break trimmed.parse().expect("parse grandchild pid");
            }
        }
        if let Some(status) = child.try_wait().expect("try_wait child") {
            panic!("子プロセスが孫 PID 書き出し前に終了しました: {status}");
        }
        assert!(
            Instant::now() < read_deadline,
            "孫プロセスの PID ファイルが 5 秒以内に作成されませんでした"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        is_unix_pid_alive(grandchild_pid),
        "terminate 前に孫プロセスが生存していること: pid={grandchild_pid}"
    );

    // `kill -KILL -- -<pgid>` により対象プロセスグループのみ終了し、呼び出し元プロセスは生存すること。
    tree_guard.terminate(&mut child);

    let exit_status = child
        .try_wait()
        .expect("try_wait after terminate")
        .expect("terminate 後に子プロセスが回収済みであること");
    assert!(
        !exit_status.success(),
        "SIGKILL で終了した子プロセスが成功扱いにならないこと: {exit_status}"
    );

    let kill_deadline = Instant::now() + Duration::from_secs(5);
    while is_unix_pid_alive(grandchild_pid) {
        assert!(
            Instant::now() < kill_deadline,
            "terminate 後に孫プロセスが生存したままです: pid={grandchild_pid}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 呼び出し元（本テストプロセス）が生存してここまで到達していることを確認する。
    assert!(
        is_unix_pid_alive(std::process::id()),
        "呼び出し元プロセスが生存していること"
    );
}
