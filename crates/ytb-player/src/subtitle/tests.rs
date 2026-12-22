use fontdue::Font;

use crate::model::RgbaFrame;

use super::fetch::fetch_subtitle_text;
use super::render::{
    canonical_font_size_bits, shared_glyph_cache, wrap_lines, FontPrewarmState, GlyphLruCache,
    SHARED_GLYPH_CACHE_CAPACITY,
};
use super::webvtt::{decode_entities, parse_timestamp};
use super::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

const TEST_VTT: &[u8] = b"WEBVTT\n\n00:00.000 --> 00:01.000\nhello\n";

fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_nonblocking(false)
        .expect("accepted test stream must be blocking");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("test stream read timeout must be configurable");
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(error) => panic!("test HTTP request read failed: {error}"),
        }
    }
    request
}

fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if stream.write_all(body).is_err() {
        return;
    }
    let _ = stream.flush();
}

fn start_test_server(handler: impl Fn(&[u8], &mut TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let request = read_http_request(&mut stream);
            handler(&request, &mut stream);
        }
    });
    format!("http://{address}/sub.vtt")
}

fn subtitle_stream(url: String, headers: BTreeMap<String, String>) -> SubtitleStream {
    SubtitleStream {
        url,
        language: "en".to_string(),
        extension: "vtt".to_string(),
        automatic: false,
        headers,
    }
}

#[test]
fn p5_vtt_001_webvtt_cues_parse_timestamps_text_and_entities() {
    let input = "WEBVTT\n\n1\n00:00:01.250 --> 00:00:03.500 lineend=90%\n<b>Hello</b> &amp; world\nsecond line\n\n00:04.000 --> 00:05.000\nlater\n";
    let cues = parse_webvtt(input).unwrap();
    assert_eq!(cues.len(), 2);
    assert!((cues[0].start_seconds - 1.25).abs() < 1e-9);
    assert!((cues[0].end_seconds - 3.5).abs() < 1e-9);
    assert_eq!(cues[0].lines, vec!["Hello & world", "second line"]);
    assert!((cues[1].start_seconds - 4.0).abs() < 1e-9);
}

#[test]
fn p5_vtt_002_invalid_or_empty_webvtt_is_rejected() {
    assert!(parse_webvtt("not vtt").is_err());
    assert!(parse_webvtt("WEBVTT\n\nNOTE ignored\n").is_err());
    assert!(
        parse_webvtt("WEBVTT\n\n00:NaN:00.000 --> 00:00:05.000\nbad\n")
            .unwrap_err()
            .to_string()
            .contains("表示可能")
    );
    assert!(
        parse_webvtt("WEBVTT\n\n00:60:00.000 --> 00:61:00.000\nbad\n")
            .unwrap_err()
            .to_string()
            .contains("表示可能")
    );
}

#[test]
fn p5_vtt_003_entities_decode_once_and_overlapping_cues_are_combined() {
    assert_eq!(
        decode_entities("&amp;lt; &lt; &apos; &#x27; &#160;"),
        "&lt; < ' ' \u{a0}"
    );
    let cues = parse_webvtt(
        "WEBVTT\n\n00:00.000 --> 00:02.000\nfirst\n\n00:01.000 --> 00:03.000\nsecond\n",
    )
    .unwrap();
    let track = SubtitleTrack {
        id: 1,
        language: "en".to_string(),
        automatic: false,
        source: SubtitleStream {
            url: "https://example.invalid/a.vtt".to_string(),
            language: "en".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers: Default::default(),
        },
        state: Arc::new((Mutex::new(SubtitleTrackState::Loaded(cues)), Condvar::new())),
    };
    assert_eq!(track.lines_at(1.5), vec!["first", "second"]);
}

#[test]
fn p9a_avio_001_fetches_webvtt_and_sends_custom_header() {
    let (request_sender, request_receiver) = mpsc::channel();
    let url = start_test_server(move |request, stream| {
        request_sender
            .send(String::from_utf8_lossy(request).into_owned())
            .unwrap();
        write_http_response(stream, 200, "OK", TEST_VTT);
    });
    let mut headers = BTreeMap::new();
    headers.insert("X-Test-Header".to_string(), "yes".to_string());
    let track = SubtitleTrack::new(1, subtitle_stream(url, headers));

    assert!(track.ensure_loaded());
    assert_eq!(track.lines_at(0.5), vec!["hello"]);
    let request = request_receiver
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(request.contains("X-Test-Header: yes"), "{request}");
}

#[test]
fn p9a_avio_002_http_404_and_500_are_failures() {
    for (status, reason) in [(404, "Not Found"), (500, "Internal Server Error")] {
        let url = start_test_server(move |_, stream| {
            write_http_response(stream, status, reason, TEST_VTT);
        });
        let source = subtitle_stream(url, BTreeMap::new());
        let error = fetch_subtitle_text(&source, None).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&status.to_string())
                || message.contains(&format!("{}XX", status / 100)),
            "{error}"
        );
    }
}

#[test]
fn p9a_avio_003_response_over_size_limit_is_rejected() {
    let mut body = TEST_VTT.to_vec();
    body.resize(MAX_SUBTITLE_BYTES as usize + 1, b'a');
    let url = start_test_server(move |_, stream| {
        write_http_response(stream, 200, "OK", &body);
    });
    let source = subtitle_stream(url, BTreeMap::new());
    let error = fetch_subtitle_text(&source, None).unwrap_err();
    assert!(error.to_string().contains("サイズ上限"), "{error}");
}

#[test]
fn p9a_avio_004_cancel_interrupts_delayed_response() {
    let (seen_sender, seen_receiver) = mpsc::channel();
    let url = start_test_server(move |_, stream| {
        seen_sender.send(()).unwrap();
        thread::sleep(Duration::from_secs(5));
        write_http_response(stream, 200, "OK", TEST_VTT);
    });
    let source = subtitle_stream(url, BTreeMap::new());
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&cancel);
    let started = Instant::now();
    let handle = thread::spawn(move || fetch_subtitle_text(&source, Some(&thread_cancel)));

    seen_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("test server did not receive the subtitle request");
    cancel.store(true, Ordering::Release);
    let error = handle.join().unwrap().unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(error.to_string().contains("キャンセル"), "{error}");
}

#[test]
fn p9a_avio_005_parallel_ensure_waits_for_loading_track() {
    let (seen_sender, seen_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let request_count = Arc::new(AtomicUsize::new(0));
    let server_request_count = Arc::clone(&request_count);
    let url = start_test_server(move |_, stream| {
        server_request_count.fetch_add(1, Ordering::AcqRel);
        seen_sender.send(()).unwrap();
        release_receiver.recv().unwrap();
        write_http_response(stream, 200, "OK", TEST_VTT);
    });
    let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

    let first_track = track.clone();
    let first = thread::spawn(move || first_track.ensure_loaded_with_cancel(None));
    seen_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("first subtitle load did not reach the test server");

    let second_track = track.clone();
    let (second_done_sender, second_done_receiver) = mpsc::channel();
    let second = thread::spawn(move || {
        let loaded = second_track.ensure_loaded_with_cancel(None);
        second_done_sender.send(()).unwrap();
        loaded
    });
    assert!(matches!(
        second_done_receiver.recv_timeout(Duration::from_millis(40)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release_sender.send(()).unwrap();

    assert!(first.join().unwrap());
    assert!(second.join().unwrap());
    assert!(track.ensure_loaded());
    assert_eq!(request_count.load(Ordering::Acquire), 1);
}

#[test]
fn p9a_avio_006_waiting_cancel_leaves_loading_track_intact() {
    let (seen_sender, seen_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let url = start_test_server(move |_, stream| {
        seen_sender.send(()).unwrap();
        release_receiver.recv().unwrap();
        write_http_response(stream, 200, "OK", TEST_VTT);
    });
    let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

    let loader_track = track.clone();
    let loader = thread::spawn(move || loader_track.ensure_loaded_with_cancel(None));
    seen_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("first subtitle load did not reach the test server");

    let waiter_track = track.clone();
    let waiter_cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&waiter_cancel);
    let (waiter_done_sender, waiter_done_receiver) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let loaded = waiter_track.ensure_loaded_with_cancel(Some(&thread_cancel));
        waiter_done_sender.send(()).unwrap();
        loaded
    });
    assert!(matches!(
        waiter_done_receiver.recv_timeout(Duration::from_millis(40)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    waiter_cancel.store(true, Ordering::Release);
    assert!(!waiter.join().unwrap());

    release_sender.send(()).unwrap();
    assert!(loader.join().unwrap());
    assert!(track.ensure_loaded());
}

#[test]
fn p9a_avio_007_control_header_is_rejected() {
    let mut headers = BTreeMap::new();
    headers.insert("X-Test".to_string(), "bad\nvalue".to_string());
    let source = subtitle_stream("http://127.0.0.1/sub.vtt".to_string(), headers);
    let error = fetch_subtitle_text(&source, None).unwrap_err();
    assert!(error.to_string().contains("ヘッダ"), "{error}");
}

#[test]
fn p9a_font_001_system_default_reuses_parsed_font() {
    let first = SubtitleRenderer::system_default().unwrap();
    let second = SubtitleRenderer::system_default().unwrap();
    assert!(Arc::ptr_eq(&first.font, &second.font));
}

#[test]
fn p5_png_001_subtitle_renderer_draws_visible_glyph_pixels() {
    let mut frame = RgbaFrame {
        width: 320,
        height: 180,
        pixels: vec![0; 320 * 180 * 4],
    };
    let renderer = SubtitleRenderer::system_default().unwrap();
    renderer.render(&mut frame, &["TEST".to_string()]).unwrap();
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] > 200),
        "白い字幕グリフが描画されていません"
    );
}

#[test]
fn issue_439_subtitle_tracks_normalize_sort_dedup_header_fallback_and_cap() {
    let mut bad_headers = BTreeMap::new();
    bad_headers.insert("Bad Header".to_string(), "ok".to_string());
    let mut bad_val_headers = BTreeMap::new();
    bad_val_headers.insert("X-Test".to_string(), "bad\r\nvalue".to_string());
    let mut good_headers = BTreeMap::new();
    good_headers.insert("User-Agent".to_string(), "yt-browser-test".to_string());

    let make_stream = |language: &str,
                       url: &str,
                       extension: &str,
                       automatic: bool,
                       headers: BTreeMap<String, String>| SubtitleStream {
        url: url.to_string(),
        language: language.to_string(),
        extension: extension.to_string(),
        automatic,
        headers,
    };

    let streams = vec![
        // 境界外: 空/空白/制御文字言語、空 URL、非 VTT、不正ヘッダのみ
        make_stream(
            "",
            "https://example.test/empty.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "   ",
            "https://example.test/ws.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "ja\n",
            "https://example.test/ctrl.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream("es", "", "vtt", false, BTreeMap::new()),
        make_stream("es", "file:///es.vtt", "vtt", false, BTreeMap::new()),
        make_stream("es", "https:///broken.vtt", "vtt", false, BTreeMap::new()),
        make_stream(
            "pt",
            "https://example.test/pt.srv3",
            "srv3",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "it",
            "https://example.test/it.vtt",
            "vtt",
            false,
            bad_headers.clone(),
        ),
        // 自動字幕（手動より後になること）
        make_stream(
            "en",
            "https://example.test/en-auto.vtt",
            "vtt",
            true,
            BTreeMap::new(),
        ),
        make_stream(
            "ja",
            "https://example.test/ja-auto.vtt",
            "vtt",
            true,
            BTreeMap::new(),
        ),
        make_stream(
            "de",
            "https://example.test/de-auto.vtt",
            "vtt",
            true,
            BTreeMap::new(),
        ),
        // 手動字幕: 非 HTTP / 空ホスト / 不正ヘッダ候補をスキップして次候補へフォールバック
        make_stream("en", "file:///en-local.vtt", "vtt", false, BTreeMap::new()),
        make_stream(
            "en",
            "https:///en-nohost.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "en",
            "https://example.test/en-bad.vtt",
            "vtt",
            false,
            bad_val_headers,
        ),
        make_stream(
            "en",
            "https://example.test/en-good.vtt",
            "vtt",
            false,
            good_headers.clone(),
        ),
        // 大文字小文字違い重複は先勝ち 1 件採用
        make_stream(
            "EN",
            "https://example.test/en-dup.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        // 大文字 .VTT URL でも拡張子空で受理されること
        make_stream(
            "fr",
            "https://example.test/FR.VTT?foo=1#top",
            "",
            false,
            BTreeMap::new(),
        ),
        // 優先度: ja / ja-JP / ja_JP < en / en-US / en_GB < その他辞書順
        make_stream(
            "en_GB",
            "https://example.test/en-gb.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "ja_JP",
            "https://example.test/ja-jp-u.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "ja-JP",
            "https://example.test/ja-jp.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
        make_stream(
            "ja",
            "https://example.test/ja.vtt",
            "vtt",
            false,
            BTreeMap::new(),
        ),
    ];

    let tracks = subtitle_tracks_from_streams(&streams);
    let summary: Vec<(u64, &str, bool, &str)> = tracks
        .iter()
        .map(|t| {
            (
                t.id,
                t.language.as_str(),
                t.automatic,
                t.source.url.as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, "ja", false, "https://example.test/ja.vtt"),
            (2, "ja-JP", false, "https://example.test/ja-jp.vtt"),
            (3, "ja_JP", false, "https://example.test/ja-jp-u.vtt"),
            (4, "en", false, "https://example.test/en-good.vtt"),
            (5, "en_GB", false, "https://example.test/en-gb.vtt"),
            (6, "fr", false, "https://example.test/FR.VTT?foo=1#top"),
            (7, "ja", true, "https://example.test/ja-auto.vtt"),
            (8, "en", true, "https://example.test/en-auto.vtt"),
            (9, "de", true, "https://example.test/de-auto.vtt"),
        ]
    );

    // 上限 MAX_SUBTITLE_TRACKS (128) で truncate 後に 1..=128 が採番されること
    let many: Vec<SubtitleStream> = (0..(MAX_SUBTITLE_TRACKS + 10))
        .map(|idx| {
            make_stream(
                &format!("lang-{idx:03}"),
                &format!("https://example.test/{idx}.vtt"),
                "vtt",
                false,
                BTreeMap::new(),
            )
        })
        .collect();
    let capped = subtitle_tracks_from_streams(&many);
    assert_eq!(capped.len(), MAX_SUBTITLE_TRACKS);
    assert_eq!(capped.first().unwrap().id, 1);
    assert_eq!(capped.first().unwrap().language, "lang-000");
    assert_eq!(capped.last().unwrap().id, MAX_SUBTITLE_TRACKS as u64);
    assert_eq!(
        capped.last().unwrap().language,
        format!("lang-{:03}", MAX_SUBTITLE_TRACKS - 1)
    );
}

fn wrap_lines_naive_ref(
    font: &Font,
    lines: &[String],
    font_size: f32,
    max_width: f32,
) -> Vec<String> {
    let mut output = Vec::new();
    for line in lines {
        let mut current = String::new();
        for character in line.chars() {
            let mut candidate = current.clone();
            candidate.push(character);
            let candidate_width: f32 = candidate
                .chars()
                .map(|ch| font.metrics(ch, font_size).advance_width)
                .sum();
            if !current.is_empty() && candidate_width > max_width {
                output.push(std::mem::take(&mut current));
            }
            current.push(character);
        }
        if !current.is_empty() {
            output.push(current);
        }
    }
    output
}

#[test]
fn w2a7_wrap_lines_matches_naive_reference_on_ascii_cjk_and_long_lines() {
    let font = shared_system_font().expect("システムフォントが必要です");
    let long_mixed: String = "日本語とEnglish1234567890!@# ".repeat(40);
    let cases: Vec<Vec<String>> = vec![
        vec![],
        vec!["".to_string()],
        vec!["Hello, world! This is a subtitle wrapping test.".to_string()],
        vec![
            "日本語の長い字幕テキストを正確に折り返して従来の参照実装と完全一致することを確認します。"
                .to_string(),
            "".to_string(),
            "Mixed 01:23:45 / 02:34:56 ASCII & 日本語 line!".to_string(),
        ],
        vec!["WWWWWWWWWWWW".to_string()],
        vec![long_mixed],
    ];
    for font_size in [14.0_f32, 21.5, 42.0] {
        for max_width in [1.0_f32, 24.0, 96.0, 240.0, 800.0] {
            for lines in &cases {
                let expected = wrap_lines_naive_ref(&font, lines, font_size, max_width);
                let actual = wrap_lines(&font, lines, font_size, max_width);
                assert_eq!(
                    actual,
                    expected,
                    "wrap_lines 不一致: font_size={font_size}, max_width={max_width}, lines_len={}",
                    lines.len()
                );
            }
        }
    }
}

#[test]
fn w2a7_glyph_lru_cache_enforces_bound_eviction_and_shared_font_hit() {
    let font = shared_system_font().expect("システムフォントが必要です");

    // 1) LRU 単体: 容量上限と最近利用エントリ保護
    let mut lru = GlyphLruCache::with_capacity(3);
    let make_glyph = |ch: char| {
        let (metrics, bitmap) = font.rasterize(ch, 16.0);
        Arc::new(CachedGlyph {
            metrics,
            bitmap: Arc::from(bitmap),
        })
    };
    let k_a = ('A', canonical_font_size_bits(16.0));
    let k_b = ('B', canonical_font_size_bits(16.0));
    let k_c = ('C', canonical_font_size_bits(16.0));
    let k_d = ('D', canonical_font_size_bits(16.0));
    lru.insert(k_a, make_glyph('A'));
    lru.insert(k_b, make_glyph('B'));
    lru.insert(k_c, make_glyph('C'));
    assert_eq!(lru.len(), 3);
    // 'A' を参照して先頭へ昇格 -> 次の挿入では最古の 'B' が追い出される
    assert!(lru.get(k_a).is_some());
    lru.insert(k_d, make_glyph('D'));
    assert_eq!(lru.len(), 3);
    assert!(lru.get(k_a).is_some(), "直近参照された 'A' は残ること");
    assert!(lru.get(k_b).is_none(), "最古の 'B' が追い出されること");
    assert!(lru.get(k_c).is_some());
    assert!(lru.get(k_d).is_some());

    // 2) 共有キャッシュ: 一致性とヒット再利用、上限 1024 以下維持
    assert!(is_shared_system_font(&font));
    let (ref_metrics, ref_bitmap) = font.rasterize('8', 23.0);
    let first = rasterize_shared_glyph(&font, '8', 23.0);
    let second = rasterize_shared_glyph(&font, '8', 23.0);
    assert_eq!(first.metrics, ref_metrics);
    assert_eq!(&*first.bitmap, ref_bitmap.as_slice());
    assert!(
        Arc::ptr_eq(&first, &second),
        "共有システムフォントの同一 (char, size) はキャッシュヒットすること"
    );

    // 上限超過投入しても SHARED_GLYPH_CACHE_CAPACITY を超えないこと
    for i in 0..(SHARED_GLYPH_CACHE_CAPACITY + 128) {
        let ch = char::from_u32(('!' as u32) + (i % 90) as u32).unwrap();
        let size = 10.0 + (i / 90) as f32;
        let _ = rasterize_shared_glyph(&font, ch, size);
    }
    let cache_len = shared_glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len();
    assert!(
        cache_len <= SHARED_GLYPH_CACHE_CAPACITY,
        "有界 LRU キャッシュは上限 {SHARED_GLYPH_CACHE_CAPACITY} を超えないこと: actual={cache_len}"
    );
}

#[test]
fn w2a7_font_prewarm_state_non_blocking_fallback_and_single_wake() {
    let shared_font = shared_system_font().expect("システムフォントが必要です");
    let state = FontPrewarmState::new();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let loader_called = Arc::new(AtomicUsize::new(0));

    let wake_clone = Arc::clone(&wake_count);
    assert!(
        state.begin_prewarm(Box::new(move || {
            wake_clone.fetch_add(1, Ordering::SeqCst);
        })),
        "初回 begin_prewarm は背景ロード起動権を得ること"
    );
    // 二重起動時は背景スレッドを増やさない
    assert!(!state.begin_prewarm(Box::new(|| {})));

    // 未完了時はブロックせず loader も呼ばず None を返す
    let lc = Arc::clone(&loader_called);
    let font_for_loader = Arc::clone(&shared_font);
    let during_prewarm = state.get_for_overlay(move || {
        lc.fetch_add(1, Ordering::SeqCst);
        Ok(font_for_loader)
    });
    assert!(during_prewarm.is_none());
    assert_eq!(loader_called.load(Ordering::SeqCst), 0);
    assert_eq!(wake_count.load(Ordering::SeqCst), 0);

    // ロード完了で wake がちょうど 1 回だけ発火する
    let _ = state.cell.get_or_init(|| Ok(Arc::clone(&shared_font)));
    state.finish_load();
    assert_eq!(wake_count.load(Ordering::SeqCst), 1);

    // 完了後は即座にフォントを返し、再プリウォームでも wake は増えない
    let after_prewarm = state.get_for_overlay(|| Err("unused".to_string()));
    assert!(after_prewarm.is_some());
    let wake_clone2 = Arc::clone(&wake_count);
    assert!(!state.begin_prewarm(Box::new(move || {
        wake_clone2.fetch_add(1, Ordering::SeqCst);
    })));
    assert_eq!(wake_count.load(Ordering::SeqCst), 1);
}

#[test]
fn pm02_parse_timestamp_returns_none_on_hours_overflow() {
    assert_eq!(parse_timestamp(&format!("{}:00:00.000", u64::MAX)), None);
    let boundary_hours = u64::MAX / 3600;
    assert_eq!(
        parse_timestamp(&format!("{boundary_hours}:59:59.000")),
        None
    );
    assert!(parse_timestamp(&format!("{boundary_hours}:00:00.000")).is_some());
    assert_eq!(parse_timestamp("01:02:03.456"), Some(3723.456));
}
